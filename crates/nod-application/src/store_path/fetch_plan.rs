//! Pure delta planning, source ordering/quarantine and chunk batching
//! primitives for store-path pulls.

use std::collections::{BTreeMap, BTreeSet};

use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::{CacheAvailabilityRecord, CacheTier};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::node_config::HttpCacheConfig;
use nod_domain::ports::cache::CachePeerCandidate;
use nod_domain::store_path::{
    path_hash_key, StorePathError, StorePathSource, StorePathStageChunkNeed,
};
use nod_domain::time::Timestamp;

/// Extra reserve added to staging overhead in disk preflight (64 MiB).
pub const STAGING_OVERHEAD_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// Orders trusted, non-quarantined sources deterministically, keeping the
/// preferred source first when present.
pub fn ordered_sources(
    sources: &[StorePathSource],
    trusted_nodes: &[nod_domain::identity::NodeId],
    quarantined: &BTreeMap<nod_domain::identity::NodeId, (nod_domain::time::Timestamp, String)>,
    now: nod_domain::time::Timestamp,
    preferred: Option<nod_domain::identity::NodeId>,
) -> Result<Vec<StorePathSource>, StorePathError> {
    let mut trusted = 0usize;
    let mut available = Vec::new();
    for source in sources {
        if !trusted_nodes.contains(&source.node_id) {
            continue;
        }
        trusted += 1;
        if quarantined
            .get(&source.node_id)
            .is_some_and(|(until, _)| *until > now)
        {
            continue;
        }
        available.push(source.clone());
    }
    if available.is_empty() {
        if trusted == 0 {
            return Err(StorePathError::TrustNode(
                "no source node is listed in store trust trusted_nodes".into(),
            ));
        }
        return Err(StorePathError::Unavailable(
            "all configured store sources are quarantined".into(),
        ));
    }
    if let Some(preferred) = preferred {
        if let Some(index) = available
            .iter()
            .position(|source| source.node_id == preferred)
        {
            let preferred_source = available.remove(index);
            available.insert(0, preferred_source);
        }
    }
    Ok(available)
}

/// Whether a source-attributable failure should quarantine the source.
pub fn should_quarantine(error: &StorePathError) -> bool {
    matches!(
        error,
        StorePathError::Unavailable(_)
            | StorePathError::UnavailableFeature(_)
            | StorePathError::Timeout(_)
            | StorePathError::Protocol(_)
            | StorePathError::Invalid(_)
            | StorePathError::Chunk(_)
            | StorePathError::HashMismatch { .. }
            | StorePathError::ManifestStale(_)
            | StorePathError::ManifestMismatch(_)
            | StorePathError::Closure(_)
            | StorePathError::ClosureMismatch(_)
            | StorePathError::ClosureStale(_)
            | StorePathError::TrustSignature(_)
            | StorePathError::TrustNix(_)
            | StorePathError::TrustNixRevoked(_)
            | StorePathError::NotFound(_)
            | StorePathError::Denied(_)
            | StorePathError::RateLimited(_)
    )
}

/// Computes conservative staging overhead for missing paths:
/// sum of the largest `min(max_parallel_paths, missing_count)` missing NARs
/// plus 64 MiB, using saturating 64-bit arithmetic.
pub fn staging_overhead(missing_nar_sizes: &[u64], max_parallel_paths: usize) -> u64 {
    let mut sorted = missing_nar_sizes.to_vec();
    sorted.sort_unstable_by(|left, right| right.cmp(left));
    let take = max_parallel_paths.max(1).min(sorted.len());
    let parallel_sum = sorted
        .into_iter()
        .take(take)
        .fold(0u64, u64::saturating_add);
    parallel_sum.saturating_add(STAGING_OVERHEAD_RESERVE_BYTES)
}

/// Sums missing NAR sizes with overflow detection.
pub fn sum_missing_bytes(
    entries: &[nod_domain::store_path::StoreClosureEntry],
) -> Result<u64, StorePathError> {
    let mut total = 0u64;
    for entry in entries {
        total = total
            .checked_add(entry.nar_size)
            .ok_or_else(|| StorePathError::Limit("missing NAR bytes overflow u64".into()))?;
    }
    Ok(total)
}

/// Builds bounded ordered chunk request batches from remaining chunks
/// (descriptor index -> content hash), sorted by index.
pub fn chunk_batches(
    remaining: &BTreeMap<u32, ArtifactHash>,
    max_entries: usize,
) -> Vec<Vec<(u32, ArtifactHash)>> {
    let max_entries = max_entries.max(1);
    let mut batches = Vec::new();
    let mut current = Vec::with_capacity(max_entries);
    for (index, hash) in remaining {
        current.push((*index, *hash));
        if current.len() == max_entries {
            batches.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Builds staged chunk needs from manifest chunk descriptors in deterministic
/// order.
pub fn staged_chunk_needs(
    chunks: &[nod_domain::store_path::NarChunk],
) -> Vec<StorePathStageChunkNeed> {
    let mut seen = BTreeSet::new();
    let mut needs = Vec::new();
    for chunk in chunks {
        if seen.insert(chunk.content_hash) {
            needs.push(StorePathStageChunkNeed {
                content_hash: chunk.content_hash,
                raw_len: chunk.raw_len,
            });
        }
    }
    needs
}

/// Advisory path hash label for progress/audit (bounded token).
pub fn safe_path_hash(path: &str) -> Option<String> {
    path_hash_key(path).ok()
}

/// One selectable fetch source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchSource {
    /// Explicit trusted peer candidate.
    Peer(CachePeerCandidate),
    /// Explicit upstream HTTP cache base URL.
    Upstream(HttpCacheConfig),
}

impl FetchSource {
    /// Deterministic source key for quarantine/accounting.
    pub fn key(&self) -> String {
        match self {
            FetchSource::Peer(candidate) => {
                format!("peer:{}:{}", candidate.node_id, candidate.tier.as_str())
            }
            FetchSource::Upstream(config) => format!("upstream:{}", config.base_url),
        }
    }

    /// Source tier.
    pub fn tier(&self) -> CacheTier {
        match self {
            FetchSource::Peer(candidate) => candidate.tier,
            FetchSource::Upstream(_) => CacheTier::Upstream,
        }
    }

    /// Peer node id when the source is a peer.
    pub fn node_id(&self) -> Option<NodeId> {
        match self {
            FetchSource::Peer(candidate) => Some(candidate.node_id),
            FetchSource::Upstream(_) => None,
        }
    }
}

/// Pure rollout/load policy for source selection and chunk assignment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchSourcePolicy {
    /// Prefer authorized Tier 0 peers from earlier activated waves.
    pub wave_preference: bool,
    /// Local node rollout wave (when known).
    pub local_wave: Option<u32>,
    /// Rollback window: prefer retained previous-generation Tier 0 hints.
    pub rollback: bool,
    /// Maximum chunks assigned to one peer per fetch round (0 = no cap).
    pub max_chunks_per_peer: u32,
    /// Maximum concurrent chunk streams per peer.
    pub max_parallel_chunks_per_peer: u32,
}

impl Default for FetchSourcePolicy {
    fn default() -> Self {
        Self {
            wave_preference: false,
            local_wave: None,
            rollback: false,
            max_chunks_per_peer: 0,
            max_parallel_chunks_per_peer: 4,
        }
    }
}

/// Pure source selector over explicit peer candidates and upstream caches.
///
/// Ordering is deterministic: preferred earlier-wave (or previous-generation
/// during rollback) Tier 0 peers, other Tier 0 peers, Tier 1b peers, Tier 2
/// peers, then upstream HTTP caches in configured order, with wave/load/node
/// id/name/base URL tie-breaks. Sources quarantined until `now` or expired
/// hints are excluded; peers at their load cap are demoted after available
/// sources (still returned so a caller can wait/backpressure safely).
pub fn select_fetch_sources(
    candidates: &[CachePeerCandidate],
    upstream: &[HttpCacheConfig],
    blacklist: &BTreeMap<String, Timestamp>,
    now: Timestamp,
) -> Vec<FetchSource> {
    select_fetch_sources_with_policy(
        candidates,
        upstream,
        blacklist,
        now,
        &FetchSourcePolicy::default(),
        &BTreeMap::new(),
    )
}

/// Deterministic policy/load-aware source selection (pure; tested with fake
/// clocks and load snapshots).
pub fn select_fetch_sources_with_policy(
    candidates: &[CachePeerCandidate],
    upstream: &[HttpCacheConfig],
    blacklist: &BTreeMap<String, Timestamp>,
    now: Timestamp,
    policy: &FetchSourcePolicy,
    loads: &BTreeMap<NodeId, u32>,
) -> Vec<FetchSource> {
    let mut peers: Vec<CachePeerCandidate> = candidates
        .iter()
        .filter(|candidate| {
            candidate.expires_at.is_none_or(|expires| now < expires)
                && !blacklist
                    .get(&format!(
                        "peer:{}:{}",
                        candidate.node_id,
                        candidate.tier.as_str()
                    ))
                    .is_some_and(|until| now < *until)
        })
        .cloned()
        .collect();
    let sort = |peers: &mut Vec<CachePeerCandidate>| {
        peers.sort_by(|left, right| {
            source_preference_key(left, policy, loads)
                .cmp(&source_preference_key(right, policy, loads))
                .then_with(|| left.node_id.cmp(&right.node_id))
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.endpoint.cmp(&right.endpoint))
        });
    };
    let (mut available, mut capped): (Vec<_>, Vec<_>) = peers.drain(..).partition(|candidate| {
        let load = loads.get(&candidate.node_id).copied().unwrap_or(0);
        load < candidate.max_concurrent_requests.max(1)
    });
    sort(&mut available);
    sort(&mut capped);
    let mut sources: Vec<FetchSource> = available.into_iter().map(FetchSource::Peer).collect();
    for config in upstream {
        let key = format!("upstream:{}", config.base_url);
        if !blacklist.get(&key).is_some_and(|until| now < *until) {
            sources.push(FetchSource::Upstream(config.clone()));
        }
    }
    sources.extend(capped.into_iter().map(FetchSource::Peer));
    sources
}

fn source_preference_key(
    candidate: &CachePeerCandidate,
    policy: &FetchSourcePolicy,
    loads: &BTreeMap<NodeId, u32>,
) -> (u8, bool, u32, u32) {
    let preferred_previous =
        policy.rollback && candidate.tier == CacheTier::Tier0 && candidate.previous_generation;
    let earlier_wave = policy.wave_preference
        && candidate.tier == CacheTier::Tier0
        && matches!(
            (candidate.rollout_wave, policy.local_wave),
            (Some(wave), Some(local)) if wave < local
        );
    let tier_rank: u8 = match candidate.tier {
        CacheTier::Tier0 if preferred_previous => 0,
        CacheTier::Tier0 if earlier_wave => 1,
        CacheTier::Tier0 => 2,
        CacheTier::Tier1b => 3,
        CacheTier::Tier2 => 4,
        CacheTier::Tier1 | CacheTier::Upstream => 5,
    };
    let load = loads.get(&candidate.node_id).copied().unwrap_or(0);
    let at_cap = load >= candidate.max_concurrent_requests.max(1);
    let effective_rank = if at_cap {
        tier_rank.saturating_add(10)
    } else {
        tier_rank
    };
    let wave_key = candidate.rollout_wave.unwrap_or(u32::MAX);
    (effective_rank, at_cap, wave_key, load)
}

/// Applies TTL-bound advisory availability hints to already-authorized
/// candidates. Hints never create candidates or grants; unknown peers,
/// expired hints and namespace/tier mismatches are ignored.
pub(crate) fn apply_availability_hints(
    candidates: &[CachePeerCandidate],
    hints: &[CacheAvailabilityRecord],
    namespace: &CacheNamespace,
    store_paths: &[String],
    now: Timestamp,
) -> Vec<CachePeerCandidate> {
    let mut active: Vec<&CacheAvailabilityRecord> = hints
        .iter()
        .filter(|hint| {
            hint.namespace == *namespace
                && now < hint.expires_at
                && hint.validate().is_ok()
                && hint
                    .store_path
                    .as_deref()
                    .is_none_or(|hint_path| store_paths.iter().any(|path| path == hint_path))
        })
        .collect();
    active.sort_by(|left, right| {
        right
            .expires_at
            .cmp(&left.expires_at)
            .then_with(|| left.node_id.cmp(&right.node_id))
            .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
    });
    candidates
        .iter()
        .map(|candidate| {
            let mut annotated = candidate.clone();
            for hint in active
                .iter()
                .filter(|hint| hint.node_id == candidate.node_id && hint.tier == candidate.tier)
            {
                if let Some(wave) = hint.rollout_wave {
                    annotated.rollout_wave = Some(match annotated.rollout_wave {
                        Some(existing) => existing.min(wave),
                        None => wave,
                    });
                }
                annotated.previous_generation |= hint.previous_generation;
                if let Some(existing) = annotated.expires_at {
                    annotated.expires_at = Some(existing.min(hint.expires_at));
                }
            }
            annotated
        })
        .collect()
}

pub(crate) fn source_is_preferred(source: &FetchSource, policy: &FetchSourcePolicy) -> bool {
    let FetchSource::Peer(candidate) = source else {
        return false;
    };
    if candidate.tier != CacheTier::Tier0 {
        return false;
    }
    if policy.rollback && candidate.previous_generation {
        return true;
    }
    policy.wave_preference
        && matches!(
            (candidate.rollout_wave, policy.local_wave),
            (Some(wave), Some(local)) if wave < local
        )
}

/// Pure bounded per-peer chunk assignment. With one source or no cap all
/// remaining chunks are assigned; with multiple sources each gets at most
/// `max_chunks_per_peer` chunks per round so a single canary/peer is not
/// overloaded and remaining chunks continue in later rounds.
pub(crate) fn assign_chunk_batches(
    source_count: usize,
    remaining: &BTreeSet<ArtifactHash>,
    max_chunks_per_peer: u32,
) -> Vec<Vec<ArtifactHash>> {
    if source_count == 0 {
        return Vec::new();
    }
    let hashes: Vec<ArtifactHash> = remaining.iter().copied().collect();
    if source_count == 1 || max_chunks_per_peer == 0 {
        let mut buckets: Vec<Vec<ArtifactHash>> = vec![Vec::new(); source_count];
        for (index, hash) in hashes.into_iter().enumerate() {
            buckets[index % source_count].push(hash);
        }
        return buckets;
    }
    let cap = max_chunks_per_peer as usize;
    let mut buckets: Vec<Vec<ArtifactHash>> = vec![Vec::new(); source_count];
    let mut index = 0usize;
    for hash in hashes {
        let mut assigned = false;
        for offset in 0..source_count {
            let target = (index + offset) % source_count;
            if buckets[target].len() < cap {
                buckets[target].push(hash);
                index = (target + 1) % source_count;
                assigned = true;
                break;
            }
        }
        if !assigned {
            break;
        }
    }
    buckets
}

pub(crate) fn failure_reason(error: &NodError) -> &'static str {
    match error {
        NodError::Unauthorized { .. } | NodError::Auth { .. } => "unauthorized",
        NodError::Artifact { code, .. }
            if code.contains("hash_mismatch")
                || code.contains("invalid")
                || code.contains("corrupt")
                || code.contains("parity")
                || code.contains("conflict") =>
        {
            "corrupt"
        }
        NodError::Artifact { code, .. }
            if code.contains("unavailable") || code.contains("timeout") =>
        {
            "unreachable"
        }
        NodError::Timeout { .. } | NodError::Unavailable { .. } => "unreachable",
        NodError::RateLimited { .. } | NodError::Busy { .. } => "load_capped",
        _ => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::time::from_unix_secs;

    fn source(seed: u8) -> StorePathSource {
        StorePathSource {
            node_id: NodeKeypair::from_secret_bytes([seed; 32]).node_id(),
            ticket: format!("nod-iroh:v1:source-{seed}"),
        }
    }

    #[test]
    fn source_ordering_honors_trust_quarantine_and_preference() {
        let a = source(1);
        let b = source(2);
        let c = source(3);
        let now = from_unix_secs(100);
        let trusted = vec![a.node_id, b.node_id];
        let quarantined =
            BTreeMap::from([(a.node_id, (from_unix_secs(200), "corrupt".to_string()))]);
        let ordered = ordered_sources(
            &[a.clone(), b.clone(), c.clone()],
            &trusted,
            &quarantined,
            now,
            None,
        )
        .unwrap();
        assert_eq!(ordered, vec![b.clone()]);
        let ordered = ordered_sources(
            &[a.clone(), b.clone()],
            &trusted,
            &BTreeMap::new(),
            now,
            Some(b.node_id),
        )
        .unwrap();
        assert_eq!(ordered[0].node_id, b.node_id);
        assert!(matches!(
            ordered_sources(
                std::slice::from_ref(&c),
                &trusted,
                &BTreeMap::new(),
                now,
                None
            ),
            Err(StorePathError::TrustNode(_))
        ));
        let expired = BTreeMap::from([(a.node_id, (from_unix_secs(50), "corrupt".to_string()))]);
        assert!(ordered_sources(std::slice::from_ref(&a), &trusted, &expired, now, None).is_ok());
        let all_quarantined = BTreeMap::from([
            (a.node_id, (from_unix_secs(200), "corrupt".to_string())),
            (b.node_id, (from_unix_secs(200), "corrupt".to_string())),
        ]);
        assert!(matches!(
            ordered_sources(&[a, b], &trusted, &all_quarantined, now, None),
            Err(StorePathError::Unavailable(_))
        ));
    }

    #[test]
    fn overhead_is_conservative_and_saturating() {
        assert_eq!(
            staging_overhead(&[100, 50, 25], 2),
            150 + STAGING_OVERHEAD_RESERVE_BYTES
        );
        assert_eq!(
            staging_overhead(&[10], 8),
            10 + STAGING_OVERHEAD_RESERVE_BYTES
        );
        assert_eq!(staging_overhead(&[u64::MAX, 1], 2), u64::MAX);
    }

    #[test]
    fn chunk_batches_are_bounded_and_ordered() {
        let remaining = BTreeMap::from([
            (5, ArtifactHash::of_bytes(b"5")),
            (1, ArtifactHash::of_bytes(b"1")),
            (3, ArtifactHash::of_bytes(b"3")),
            (2, ArtifactHash::of_bytes(b"2")),
        ]);
        let batches = chunk_batches(&remaining, 2);
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0][0].0, 1);
        assert_eq!(batches[0][1].0, 2);
        assert_eq!(batches[1][0].0, 3);
        assert_eq!(batches[1][1].0, 5);
    }

    #[test]
    fn quarantine_classification_matches_source_failures() {
        assert!(should_quarantine(&StorePathError::HashMismatch {
            expected: "a".into(),
            actual: "b".into()
        }));
        assert!(should_quarantine(&StorePathError::TrustSignature(
            "bad".into()
        )));
        assert!(!should_quarantine(&StorePathError::PathConflict(
            "bad".into()
        )));
        assert!(!should_quarantine(&StorePathError::DiskSpace {
            required: 2,
            available: 1
        }));
        assert!(!should_quarantine(&StorePathError::Cancelled));
        assert!(!should_quarantine(&StorePathError::StagingQuota(
            "full".into()
        )));
    }
}
