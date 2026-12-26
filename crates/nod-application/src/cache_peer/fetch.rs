//! Deterministic multi-source cache fetch pipeline (Tier 0 peers, Tier 2
//! cache nodes, Tier 1 staging/resume and explicit upstream HTTP fallback).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::task::JoinSet;

use nod_domain::artifact::{
    ensure_disk_space, required_import_space, validate_nix_store_path, ArtifactError, ArtifactHash,
};
use nod_domain::cache::model::*;
use nod_domain::cache::peer::*;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::node_config::HttpCacheConfig;
use nod_domain::ports::cache::{CacheNixExportPort, CachePeerCandidate};
use nod_domain::store_path::StorePathLimits;
use nod_domain::time::Timestamp;

use crate::store_path::fetch_plan::{chunk_batches, staged_chunk_needs};

use super::{
    build_through, error_code, CacheFetchRequest, CacheOperationContext, CachePeerService,
    CachePrefetchRequest, PeerDeps,
};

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

impl FetchSourcePolicy {
    pub(super) fn from_deps(deps: &PeerDeps) -> Self {
        Self {
            wave_preference: deps.options.seeding.wave_preference,
            local_wave: deps.options.seeding.rollout_wave,
            rollback: deps.options.seeding.rollback,
            max_chunks_per_peer: deps.options.seeding.max_chunks_per_peer,
            max_parallel_chunks_per_peer: deps.options.seeding.max_parallel_chunks_per_peer,
        }
    }

    fn active(&self) -> bool {
        (self.wave_preference && self.local_wave.is_some()) || self.rollback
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
pub(super) fn apply_availability_hints(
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

fn source_is_preferred(source: &FetchSource, policy: &FetchSourcePolicy) -> bool {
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
pub(super) fn assign_chunk_batches(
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

#[derive(Debug, Clone, Default)]
struct FetchAccounting {
    metrics: CachePeerMetrics,
    sources: BTreeMap<(CacheTier, Option<NodeId>), (u64, u64)>,
}

impl FetchAccounting {
    fn record_source(&mut self, tier: CacheTier, node_id: Option<NodeId>, chunks: u64, bytes: u64) {
        if chunks == 0 && bytes == 0 {
            return;
        }
        match tier {
            CacheTier::Tier0 => {
                self.metrics.source_tier0_chunks =
                    self.metrics.source_tier0_chunks.saturating_add(chunks);
                self.metrics.source_tier0_bytes =
                    self.metrics.source_tier0_bytes.saturating_add(bytes);
            }
            CacheTier::Tier1 => {
                self.metrics.source_tier1_chunks =
                    self.metrics.source_tier1_chunks.saturating_add(chunks);
                self.metrics.source_tier1_bytes =
                    self.metrics.source_tier1_bytes.saturating_add(bytes);
            }
            CacheTier::Tier1b => {
                self.metrics.source_tier1b_chunks =
                    self.metrics.source_tier1b_chunks.saturating_add(chunks);
                self.metrics.source_tier1b_bytes =
                    self.metrics.source_tier1b_bytes.saturating_add(bytes);
            }
            CacheTier::Tier2 => {
                self.metrics.source_tier2_chunks =
                    self.metrics.source_tier2_chunks.saturating_add(chunks);
                self.metrics.source_tier2_bytes =
                    self.metrics.source_tier2_bytes.saturating_add(bytes);
            }
            CacheTier::Upstream => {
                self.metrics.source_upstream_chunks =
                    self.metrics.source_upstream_chunks.saturating_add(chunks);
                self.metrics.source_upstream_bytes =
                    self.metrics.source_upstream_bytes.saturating_add(bytes);
            }
        }
        let entry = self.sources.entry((tier, node_id)).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(chunks);
        entry.1 = entry.1.saturating_add(bytes);
    }

    fn record_fallback(&mut self, reason: &str) {
        let entry = self
            .metrics
            .fallback_reasons
            .entry(reason.to_string())
            .or_insert(0);
        *entry = entry.saturating_add(1);
    }

    fn total_fetched(&self) -> (u64, u64) {
        let chunks = self
            .sources
            .values()
            .map(|(chunks, _)| *chunks)
            .fold(0u64, u64::saturating_add);
        let bytes = self
            .sources
            .values()
            .map(|(_, bytes)| *bytes)
            .fold(0u64, u64::saturating_add);
        (chunks, bytes)
    }

    fn source_breakdown(&self) -> Vec<CacheSourceUsage> {
        let mut sources: Vec<CacheSourceUsage> = self
            .sources
            .iter()
            .map(|((tier, node_id), (chunks, bytes))| CacheSourceUsage {
                tier: *tier,
                node_id: *node_id,
                chunks: *chunks,
                bytes: *bytes,
            })
            .collect();
        sources.sort_by(|left, right| {
            left.tier
                .cmp(&right.tier)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        sources
    }
}

#[derive(Debug, Clone)]
struct ChunkLocation {
    manifest: StorePathManifest,
    manifest_hash: ArtifactHash,
    chunk_index: u32,
}

#[derive(Debug, Clone, Default)]
struct FetchSourceOutcome {
    completed: Vec<(ArtifactHash, u64)>,
    error: Option<NodError>,
    corrupt: bool,
}

impl FetchSourceOutcome {
    fn failed(&self) -> bool {
        self.error.is_some()
    }
}

fn failure_reason(error: &NodError) -> &'static str {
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

fn note_selection_fallback(
    accounting: &mut FetchAccounting,
    candidates: &[CachePeerCandidate],
    blacklist: &BTreeMap<String, Timestamp>,
    now: Timestamp,
) {
    if candidates
        .iter()
        .any(|candidate| candidate.expires_at.is_some_and(|expires| now >= expires))
    {
        accounting.record_fallback("stale_hint");
    }
    let quarantined = candidates.iter().any(|candidate| {
        blacklist
            .get(&format!(
                "peer:{}:{}",
                candidate.node_id,
                candidate.tier.as_str()
            ))
            .is_some_and(|until| now < *until)
    });
    if quarantined {
        accounting.record_fallback("quarantined");
    }
}

fn note_source_failure(
    deps: &PeerDeps,
    accounting: &mut FetchAccounting,
    namespace: &CacheNamespace,
    reason: &str,
) {
    accounting.record_fallback(reason);
    deps.cache.publish_event(Event::CachePeerFallback {
        namespace: namespace.to_string(),
        reason: reason.to_string(),
    });
}

async fn try_query_local_metadata(
    nix_export: &Arc<dyn CacheNixExportPort>,
    path: &str,
) -> Result<Option<StorePathMetadata>, NodError> {
    if !nix_export.has_store_path(path).await? {
        return Ok(None);
    }
    let paths = match nix_export.query_paths(path, false).await {
        Ok(paths) => paths,
        Err(_) => return Ok(None),
    };
    Ok(paths.into_iter().find(|entry| entry.store_path == path))
}

async fn query_local_metadata(
    nix_export: &Arc<dyn CacheNixExportPort>,
    path: &str,
) -> Result<StorePathMetadata, NodError> {
    let paths = nix_export.query_paths(path, false).await?;
    paths
        .into_iter()
        .find(|entry| entry.store_path == path)
        .ok_or_else(|| NodError::artifact("cache.tier0.missing", "local store path is missing"))
}

async fn resolve_manifest_for_fetch(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    expected_hash: Option<&ArtifactHash>,
    deriver_hint: Option<&str>,
    context: &CacheOperationContext,
    accounting: &mut FetchAccounting,
) -> Result<(StorePathManifest, ArtifactHash, CacheTier, Option<NodeId>), NodError> {
    if let Some(entry) = deps.cache.lookup_manifest(namespace, store_path).await? {
        if expected_hash.is_none_or(|expected| expected == &entry.manifest_hash) {
            return Ok((entry.manifest, entry.manifest_hash, CacheTier::Tier2, None));
        }
        return Err(NodError::artifact(
            "cache.conflict",
            "local cache manifest hash does not match the requested hash",
        ));
    }
    let now = deps.cache.now();
    let candidates = discover_candidates(deps, namespace, &[store_path.to_string()]).await?;
    let blacklist = deps.blacklist_snapshot();
    let policy = FetchSourcePolicy::from_deps(deps);
    let loads = deps.load_snapshot();
    note_selection_fallback(accounting, &candidates, &blacklist, now);
    let sources = select_fetch_sources_with_policy(
        &candidates,
        &deps.options.upstream_http_caches,
        &blacklist,
        now,
        &policy,
        &loads,
    );
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    let mut last_error: Option<NodError> = None;
    for source in sources {
        match &source {
            FetchSource::Peer(candidate) => {
                let Some(client) = &deps.client else {
                    accounting.metrics.peer_failures =
                        accounting.metrics.peer_failures.saturating_add(1);
                    accounting.metrics.peer_fallbacks =
                        accounting.metrics.peer_fallbacks.saturating_add(1);
                    note_source_failure(deps, accounting, namespace, "unreachable");
                    last_error = Some(NodError::artifact(
                        "cache.peer.unavailable",
                        "no outbound peer cache client is bound",
                    ));
                    continue;
                };
                let result = match tokio::time::timeout(
                    timeout,
                    client.fetch_manifest_with_hint(candidate, namespace, store_path, deriver_hint),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(NodError::timeout("peer manifest request timed out")),
                };
                match result {
                    Ok(data) => {
                        if data.namespace != *namespace || data.store_path != store_path {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            note_source_failure(deps, accounting, namespace, "corrupt");
                            last_error = Some(NodError::artifact(
                                "cache.peer.invalid",
                                "peer manifest response namespace/store path mismatch",
                            ));
                            continue;
                        }
                        let actual = match data.manifest.manifest_hash() {
                            Ok(hash) => hash,
                            Err(error) => {
                                accounting.metrics.peer_failures =
                                    accounting.metrics.peer_failures.saturating_add(1);
                                accounting.metrics.peer_fallbacks =
                                    accounting.metrics.peer_fallbacks.saturating_add(1);
                                note_source_failure(deps, accounting, namespace, "corrupt");
                                last_error = Some(NodError::from(error));
                                continue;
                            }
                        };
                        if actual != data.manifest_hash
                            || expected_hash.is_some_and(|expected| expected != &data.manifest_hash)
                        {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            note_source_failure(deps, accounting, namespace, "corrupt");
                            last_error = Some(NodError::artifact(
                                "cache.peer.invalid",
                                "peer manifest hash mismatch",
                            ));
                            continue;
                        }
                        if let Err(error) = deps
                            .cache
                            .verify_incoming_manifest(namespace, &data.manifest)
                            .await
                        {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            let reason = failure_reason(&error);
                            note_source_failure(deps, accounting, namespace, reason);
                            last_error = Some(error);
                            continue;
                        }
                        deps.record_availability(
                            CacheAvailabilityRecord {
                                node_id: candidate.node_id,
                                namespace: namespace.clone(),
                                store_path: Some(store_path.to_string()),
                                manifest_hash: data.manifest_hash,
                                tier: data.tier,
                                expires_at: now
                                    + chrono::Duration::seconds(
                                        i64::try_from(deps.options.fetch.availability_ttl_secs)
                                            .unwrap_or(i64::MAX),
                                    ),
                                capacity_hint: None,
                                authoritative: true,
                                rollout_wave: candidate.rollout_wave,
                                previous_generation: candidate.previous_generation,
                            },
                            false,
                        )
                        .await;
                        return Ok((
                            data.manifest,
                            data.manifest_hash,
                            data.tier,
                            Some(candidate.node_id),
                        ));
                    }
                    Err(error) => {
                        accounting.metrics.peer_failures =
                            accounting.metrics.peer_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        deps.quarantine_source(&source.key());
                        let reason = failure_reason(&error);
                        note_source_failure(deps, accounting, namespace, reason);
                        last_error = Some(error);
                    }
                }
            }
            FetchSource::Upstream(config) => {
                let Some(upstream) = &deps.upstream else {
                    accounting.metrics.upstream_http_failures =
                        accounting.metrics.upstream_http_failures.saturating_add(1);
                    accounting.metrics.peer_fallbacks =
                        accounting.metrics.peer_fallbacks.saturating_add(1);
                    note_source_failure(deps, accounting, namespace, "unreachable");
                    last_error = Some(NodError::artifact(
                        "cache.upstream.unavailable",
                        "no upstream HTTP cache adapter is bound",
                    ));
                    continue;
                };
                accounting.metrics.upstream_http_requests =
                    accounting.metrics.upstream_http_requests.saturating_add(1);
                match deps
                    .resolve_upstream_manifest(
                        namespace,
                        store_path,
                        config,
                        upstream,
                        expected_hash,
                    )
                    .await
                {
                    Ok(Some((manifest, hash))) => {
                        return Ok((manifest, hash, CacheTier::Upstream, None));
                    }
                    Ok(None) => {
                        accounting.metrics.upstream_http_failures =
                            accounting.metrics.upstream_http_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        note_source_failure(deps, accounting, namespace, "not_found");
                        last_error = Some(NodError::artifact(
                            "cache.upstream.not_found",
                            "upstream HTTP cache has no narinfo for store path",
                        ));
                    }
                    Err(error) => {
                        accounting.metrics.upstream_http_failures =
                            accounting.metrics.upstream_http_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        deps.quarantine_source(&source.key());
                        let reason = failure_reason(&error);
                        note_source_failure(deps, accounting, namespace, reason);
                        last_error = Some(error);
                    }
                }
            }
        }
    }
    if build_through::build_through_allowed(deps, namespace) {
        if let Some(entry) = build_through::execute_build_through(
            deps,
            namespace,
            store_path,
            deriver_hint,
            context,
            "cache.fetch",
        )
        .await?
        {
            return Ok((entry.manifest, entry.manifest_hash, CacheTier::Tier2, None));
        }
    }
    Err(last_error.unwrap_or_else(|| {
        NodError::artifact(
            "cache.not_found",
            "no authorized source has a manifest for this store path",
        )
    }))
}

async fn discover_candidates(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    paths: &[String],
) -> Result<Vec<CachePeerCandidate>, NodError> {
    let Some(discovery) = &deps.discovery else {
        return Ok(Vec::new());
    };
    let mut by_key: BTreeMap<(String, CacheTier, NodeId), CachePeerCandidate> = BTreeMap::new();
    for path in paths {
        for candidate in discovery.candidates(namespace, path).await? {
            by_key.insert(
                (
                    candidate.endpoint.clone(),
                    candidate.tier,
                    candidate.node_id,
                ),
                candidate,
            );
        }
    }
    let candidates: Vec<CachePeerCandidate> = by_key.into_values().collect();
    let now = deps.cache.now();
    let hints = deps.load_external_hints(namespace).await;
    Ok(apply_availability_hints(
        &candidates,
        &hints,
        namespace,
        paths,
        now,
    ))
}

async fn record_import_availability(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    manifest_hash: ArtifactHash,
) {
    let Some(node_id) = deps.cache.node_signer_id() else {
        return;
    };
    let record = CacheAvailabilityRecord {
        node_id,
        namespace: namespace.clone(),
        store_path: Some(store_path.to_string()),
        manifest_hash,
        tier: CacheTier::Tier0,
        expires_at: deps.cache.now()
            + chrono::Duration::seconds(
                i64::try_from(deps.options.fetch.availability_ttl_secs).unwrap_or(i64::MAX),
            ),
        capacity_hint: None,
        authoritative: true,
        rollout_wave: deps.options.seeding.rollout_wave,
        previous_generation: false,
    };
    deps.record_availability(record, true).await;
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_locked(
    deps: Arc<PeerDeps>,
    request: &CacheFetchRequest,
    deriver_hint: Option<&str>,
    locks: &Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
) -> Result<CacheFetchReport, NodError> {
    validate_nix_store_path(&request.store_path)?;
    request.namespace.validate()?;
    let lock_key = format!("{}\0{}", request.namespace, request.store_path);
    let lock = {
        let mut table = locks.lock().await;
        table
            .entry(lock_key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let result = {
        let _guard = lock.lock().await;
        let started = Instant::now();
        let mut accounting = FetchAccounting::default();
        let result = fetch_pipeline(deps.clone(), request, deriver_hint, &mut accounting).await;
        drop(_guard);
        drop(lock);
        {
            let mut table = locks.lock().await;
            if table
                .get(&lock_key)
                .is_some_and(|entry| Arc::strong_count(entry) == 1)
            {
                table.remove(&lock_key);
            }
        }
        (started, accounting, result)
    };
    let (started, accounting, result) = result;
    match result {
        Ok(report) => {
            let mut peer = accounting.metrics;
            peer.fetches = peer.fetches.saturating_add(1);
            peer.imports = peer
                .imports
                .saturating_add(usize::from(!report.imported_paths.is_empty()) as u64);
            peer.imported_paths = peer
                .imported_paths
                .saturating_add(report.imported_paths.len() as u64);
            let _ = deps
                .cache
                .add_metrics_checked(
                    &request.namespace,
                    &CacheMetrics {
                        peer,
                        ..Default::default()
                    },
                )
                .await;
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.fetch",
                    "fetch",
                    "completed",
                    format!(
                        "namespace={} path_hash={} bytes_fetched={} chunks_fetched={} imported={} skipped_local={}",
                        request.namespace,
                        nod_domain::cache::nix::store_path_hash(&request.store_path)
                            .unwrap_or("unknown"),
                        report.bytes_fetched,
                        report.chunks_fetched,
                        report.imported_paths.len(),
                        report.local_store_skips
                    ),
                    started,
                )
                .await;
            deps.cache.publish_event(Event::CacheFetchCompleted {
                namespace: request.namespace.to_string(),
                store_path_hash: nod_domain::cache::nix::store_path_hash(&request.store_path)
                    .unwrap_or("unknown")
                    .to_string(),
                chunks_fetched: report.chunks_fetched,
                bytes_fetched: report.bytes_fetched,
                imported_paths: report.imported_paths.len() as u64,
                local_store_skips: report.local_store_skips,
            });
            deps.cache.publish_usage(CacheUsageEvent {
                namespace: request.namespace.clone(),
                operation: CacheUsageOperation::Fetch,
                bytes_in: report.bytes_fetched,
                bytes_out: 0,
                bytes_deduplicated: report.bytes_from_staging,
                bytes_reclaimed: report.staging_bytes_reclaimed,
                requests: 1,
                manifests: report.imported_paths.len() as u64,
                chunks: report.chunks_total,
                chunks_written: report.chunks_fetched,
                chunks_deduplicated: report.chunks_from_staging,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: deps.cache.now(),
            });
            Ok(report)
        }
        Err(error) => {
            let mut peer = accounting.metrics;
            peer.fetch_failures = peer.fetch_failures.saturating_add(1);
            let _ = deps
                .cache
                .add_metrics_checked(
                    &request.namespace,
                    &CacheMetrics {
                        peer,
                        ..Default::default()
                    },
                )
                .await;
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.fetch",
                    "fetch",
                    "failed",
                    format!(
                        "namespace={} path_hash={} error={}",
                        request.namespace,
                        nod_domain::cache::nix::store_path_hash(&request.store_path)
                            .unwrap_or("unknown"),
                        error_code(&error)
                    ),
                    started,
                )
                .await;
            Err(error)
        }
    }
}

async fn fetch_pipeline(
    deps: Arc<PeerDeps>,
    request: &CacheFetchRequest,
    deriver_hint: Option<&str>,
    accounting: &mut FetchAccounting,
) -> Result<CacheFetchReport, NodError> {
    validate_nix_store_path(&request.store_path)?;
    request.namespace.validate()?;
    let namespace = request.namespace.clone();
    let _record = deps.cache.namespace_record_checked(&namespace).await?;
    let limits = deps.cache.options().limits.clone();
    let nix_export = deps.cache.ports().nix_export.clone().ok_or_else(|| {
        NodError::artifact(
            "cache.nix_unavailable",
            "no Nix NAR export adapter is bound",
        )
    })?;
    let storage = deps.cache.ports().storage.clone();

    if !request.closure && nix_export.has_store_path(&request.store_path).await? {
        let metadata = query_local_metadata(&nix_export, &request.store_path).await?;
        accounting.metrics.local_store_skips =
            accounting.metrics.local_store_skips.saturating_add(1);
        accounting.metrics.local_store_bytes_skipped = accounting
            .metrics
            .local_store_bytes_skipped
            .saturating_add(metadata.nar_size);
        return Ok(CacheFetchReport {
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            manifest_hash: None,
            nar_hash: metadata.nar_hash,
            nar_size: metadata.nar_size,
            closure_paths: vec![request.store_path.clone()],
            already_present: true,
            chunks_total: 0,
            chunks_from_staging: 0,
            bytes_from_staging: 0,
            chunks_fetched: 0,
            bytes_fetched: 0,
            local_store_skips: 1,
            bytes_skipped_local: metadata.nar_size,
            imported_paths: Vec::new(),
            gc_root: None,
            staging_bytes_reclaimed: 0,
            staging_chunks_reclaimed: 0,
            sources: Vec::new(),
        });
    }

    let mut manifests: BTreeMap<String, StorePathManifest> = BTreeMap::new();
    let mut hashes: BTreeMap<String, ArtifactHash> = BTreeMap::new();
    let mut local_meta: BTreeMap<String, StorePathMetadata> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut scheduled: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<(String, bool)> = vec![(request.store_path.clone(), false)];
    scheduled.insert(request.store_path.clone());
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            order.push(path);
            continue;
        }
        if let Some(meta) = try_query_local_metadata(&nix_export, &path).await? {
            local_meta.insert(path.clone(), meta.clone());
            stack.push((path.clone(), true));
            for reference in meta.references.iter().rev() {
                if reference == &path {
                    continue;
                }
                if !request.closure && !nix_export.has_store_path(reference).await? {
                    return Err(ArtifactError::ClosureIncomplete(format!(
                        "reference {reference} is not present locally and closure expansion is disabled"
                    ))
                    .into());
                }
                if scheduled.insert(reference.clone()) {
                    stack.push((reference.clone(), false));
                }
            }
            if manifests.len() + local_meta.len() > limits.max_closure_paths {
                return Err(ArtifactError::LimitExceeded(format!(
                    "closure exceeds {} paths",
                    limits.max_closure_paths
                ))
                .into());
            }
            continue;
        }
        let path_hint = if path == request.store_path {
            deriver_hint
        } else {
            None
        };
        match resolve_manifest_for_fetch(
            &deps,
            &namespace,
            &path,
            None,
            path_hint,
            &request.context,
            accounting,
        )
        .await
        {
            Ok((manifest, hash, _tier, _node)) => {
                stack.push((path.clone(), true));
                let references = manifest.references.clone();
                manifests.insert(path.clone(), manifest);
                hashes.insert(path.clone(), hash);
                for reference in references.iter().rev() {
                    if reference == &path {
                        continue;
                    }
                    if !request.closure && !nix_export.has_store_path(reference).await? {
                        return Err(ArtifactError::ClosureIncomplete(format!(
                            "reference {reference} is not present locally and closure expansion is disabled"
                        ))
                        .into());
                    }
                    if scheduled.insert(reference.clone()) {
                        stack.push((reference.clone(), false));
                    }
                }
                if manifests.len() + local_meta.len() > limits.max_closure_paths {
                    return Err(ArtifactError::LimitExceeded(format!(
                        "closure exceeds {} paths",
                        limits.max_closure_paths
                    ))
                    .into());
                }
            }
            Err(error) => {
                if path == request.store_path {
                    return Err(error);
                }
                return Err(NodError::artifact(
                    "cache.closure",
                    format!(
                        "reference store path could not be resolved: {}",
                        error_code(&error)
                    ),
                ));
            }
        }
    }

    let closure_paths = order.clone();
    let local_store_skips = local_meta.len() as u64;
    let bytes_skipped_local = local_meta
        .values()
        .map(|meta| meta.nar_size)
        .fold(0u64, u64::saturating_add);
    accounting.metrics.local_store_skips = accounting
        .metrics
        .local_store_skips
        .saturating_add(local_store_skips);
    accounting.metrics.local_store_bytes_skipped = accounting
        .metrics
        .local_store_bytes_skipped
        .saturating_add(bytes_skipped_local);

    let import_paths: Vec<String> = order
        .iter()
        .filter(|path| !local_meta.contains_key(*path))
        .cloned()
        .collect();
    let root_meta = local_meta
        .get(&request.store_path)
        .cloned()
        .or_else(|| {
            manifests
                .get(&request.store_path)
                .map(|manifest| StorePathMetadata {
                    store_path: manifest.store_path.clone(),
                    nar_hash: manifest.nar_hash,
                    nar_size: manifest.nar_size,
                    references: manifest.references.clone(),
                    deriver: manifest.deriver.clone(),
                    ca: manifest.ca.clone(),
                    signatures: manifest.sigs.clone(),
                })
        })
        .ok_or_else(|| NodError::internal("resolved closure is missing the requested root path"))?;

    if import_paths.is_empty() {
        if let Some(hash) = hashes.get(&request.store_path) {
            record_import_availability(&deps, &namespace, &request.store_path, *hash).await;
        }
        return Ok(CacheFetchReport {
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            manifest_hash: hashes.get(&request.store_path).copied(),
            nar_hash: root_meta.nar_hash,
            nar_size: root_meta.nar_size,
            closure_paths,
            already_present: true,
            chunks_total: 0,
            chunks_from_staging: 0,
            bytes_from_staging: 0,
            chunks_fetched: 0,
            bytes_fetched: 0,
            local_store_skips,
            bytes_skipped_local,
            imported_paths: Vec::new(),
            gc_root: None,
            staging_bytes_reclaimed: 0,
            staging_chunks_reclaimed: 0,
            sources: Vec::new(),
        });
    }

    let import_manifests: Vec<&StorePathManifest> = import_paths
        .iter()
        .filter_map(|path| manifests.get(path))
        .collect();
    if import_manifests.len() != import_paths.len() {
        return Err(NodError::internal(
            "import closure contains a path without a manifest",
        ));
    }
    let mut unique_needs: BTreeMap<ArtifactHash, u64> = BTreeMap::new();
    for manifest in &import_manifests {
        for need in staged_chunk_needs(&manifest.chunks) {
            if let Some(existing) = unique_needs.get(&need.content_hash) {
                if *existing != need.raw_len {
                    return Err(ArtifactError::InvalidInput(
                        "same chunk hash has conflicting raw lengths".into(),
                    )
                    .into());
                }
            } else {
                unique_needs.insert(need.content_hash, need.raw_len);
            }
        }
    }
    let needs: Vec<CacheStageChunkNeed> = unique_needs
        .into_iter()
        .map(|(content_hash, raw_len)| CacheStageChunkNeed {
            content_hash,
            raw_len,
        })
        .collect();
    for need in &needs {
        need.validate(limits.max_chunk_bytes)?;
    }
    let total_import_bytes = import_manifests
        .iter()
        .map(|manifest| manifest.nar_size)
        .fold(0u64, u64::saturating_add);
    ensure_disk_space(
        required_import_space(total_import_bytes),
        nix_export.available_bytes().await?,
    )?;

    let lease = deps.staging.acquire_operation(&namespace, &needs).await?;
    let available: BTreeSet<ArtifactHash> = lease.available_chunks.iter().copied().collect();
    let chunks_total = needs.len() as u64;
    let chunks_from_staging = available.len() as u64;
    let bytes_from_staging = needs
        .iter()
        .filter(|need| available.contains(&need.content_hash))
        .map(|need| need.raw_len)
        .fold(0u64, u64::saturating_add);
    accounting.record_source(
        CacheTier::Tier1,
        None,
        chunks_from_staging,
        bytes_from_staging,
    );
    let missing: Vec<ArtifactHash> = needs
        .iter()
        .filter(|need| !available.contains(&need.content_hash))
        .map(|need| need.content_hash)
        .collect();
    let bytes_fetched = needs
        .iter()
        .filter(|need| !available.contains(&need.content_hash))
        .map(|need| need.raw_len)
        .fold(0u64, u64::saturating_add);
    let mut locations: BTreeMap<ArtifactHash, ChunkLocation> = BTreeMap::new();
    if !missing.is_empty() {
        let mut sorted_paths: Vec<&String> = import_paths.iter().collect();
        sorted_paths.sort();
        for path in sorted_paths {
            let Some(manifest) = manifests.get(path) else {
                continue;
            };
            let Some(manifest_hash) = hashes.get(path).copied() else {
                continue;
            };
            for (index, chunk) in manifest.chunks.iter().enumerate() {
                locations
                    .entry(chunk.content_hash)
                    .or_insert_with(|| ChunkLocation {
                        manifest: manifest.clone(),
                        manifest_hash,
                        chunk_index: index as u32,
                    });
            }
        }
        if let Err(error) = fetch_missing_arc(
            deps.clone(),
            &namespace,
            &missing,
            &locations,
            &lease,
            &limits,
            &import_paths,
            accounting,
        )
        .await
        {
            let _ = deps.staging.finish_failure(&lease).await;
            return Err(error);
        }
    }

    let mut imported_paths = Vec::new();
    let mut root_gc_root = None;
    let mut imported_chunk_hashes = BTreeSet::new();
    for path in &import_paths {
        let Some(manifest) = manifests.get(path).cloned() else {
            let _ = deps.staging.finish_failure(&lease).await;
            return Err(NodError::internal("manifest missing during import"));
        };
        let temp = match storage.create_temp_file("cache-fetch").await {
            Ok(path) => path,
            Err(error) => {
                let _ = deps.staging.finish_failure(&lease).await;
                return Err(error);
            }
        };
        let result: Result<CacheImportOutcome, NodError> = async {
            deps.staging
                .assemble_chunks(&namespace, &manifest, &temp, &limits)
                .await?;
            let record = deps.cache.namespace_record_checked(&namespace).await?;
            nix_export
                .import_nar_manifest(&temp, &manifest, &record.trust, &limits)
                .await
        }
        .await;
        let _ = storage.remove_temp_file(&temp).await;
        match result {
            Ok(outcome) => {
                if outcome.already_present {
                    accounting.metrics.local_store_skips =
                        accounting.metrics.local_store_skips.saturating_add(1);
                    accounting.metrics.local_store_bytes_skipped = accounting
                        .metrics
                        .local_store_bytes_skipped
                        .saturating_add(manifest.nar_size);
                } else {
                    imported_paths.push(path.clone());
                }
                if path == &request.store_path {
                    root_gc_root = Some(outcome.gc_root);
                }
                for chunk in &manifest.chunks {
                    imported_chunk_hashes.insert(chunk.content_hash);
                }
            }
            Err(error) => {
                let _ = deps.staging.finish_failure(&lease).await;
                return Err(error);
            }
        }
    }
    let imported_hashes: Vec<ArtifactHash> = imported_chunk_hashes.into_iter().collect();
    let release = deps
        .staging
        .finish_success(&lease, &imported_hashes)
        .await?;
    let expected_closure: Vec<String> = order.clone();
    nix_export
        .verify_closure_complete(&request.store_path, &expected_closure)
        .await?;
    if let Some(peer_cache) = &deps.peer_cache {
        for path in &order {
            let _ = peer_cache.remove_store_path(&namespace, path).await;
        }
    }
    if let Some(hash) = hashes.get(&request.store_path).copied() {
        record_import_availability(&deps, &namespace, &request.store_path, hash).await;
    }
    let chunks_fetched = missing.len() as u64;
    let sources = accounting.source_breakdown();
    Ok(CacheFetchReport {
        namespace: namespace.clone(),
        store_path: request.store_path.clone(),
        manifest_hash: hashes.get(&request.store_path).copied(),
        nar_hash: root_meta.nar_hash,
        nar_size: root_meta.nar_size,
        closure_paths,
        already_present: imported_paths.is_empty() && local_store_skips > 0,
        chunks_total,
        chunks_from_staging,
        bytes_from_staging,
        chunks_fetched,
        bytes_fetched,
        local_store_skips,
        bytes_skipped_local,
        imported_paths,
        gc_root: root_gc_root,
        staging_bytes_reclaimed: release.bytes_reclaimed,
        staging_chunks_reclaimed: release.chunks_reclaimed,
        sources,
    })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_missing_arc(
    deps: Arc<PeerDeps>,
    namespace: &CacheNamespace,
    missing: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    limits: &CacheLimits,
    import_paths: &[String],
    accounting: &mut FetchAccounting,
) -> Result<(), NodError> {
    let candidates = discover_candidates(&deps, namespace, import_paths).await?;
    let mut remaining: BTreeSet<ArtifactHash> = missing.iter().copied().collect();
    // A local namespace Tier 2 cache (for example just filled by a
    // policy-gated build-through) can supply verified chunks without a remote
    // peer round trip.
    let local_candidates: Vec<ArtifactHash> = remaining.iter().copied().collect();
    for hash in local_candidates {
        let Some(location) = locations.get(&hash) else {
            continue;
        };
        let bytes = match deps
            .cache
            .read_manifest_chunk(namespace, &location.manifest, location.chunk_index)
            .await
        {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        if deps
            .staging
            .put_chunk(lease, &hash, &bytes, limits.max_chunk_bytes)
            .await
            .is_err()
        {
            continue;
        }
        if remaining.remove(&hash) {
            accounting.record_source(CacheTier::Tier2, None, 1, bytes.len() as u64);
        }
    }
    let mut last_error: Option<NodError> = None;
    let max_parallel_sources = deps.options.fetch.max_parallel_sources.max(1) as usize;
    let policy = FetchSourcePolicy::from_deps(&deps);
    while !remaining.is_empty() {
        let now = deps.cache.now();
        let blacklist = deps.blacklist_snapshot();
        let loads = deps.load_snapshot();
        note_selection_fallback(accounting, &candidates, &blacklist, now);
        let sources: Vec<FetchSource> = select_fetch_sources_with_policy(
            &candidates,
            &deps.options.upstream_http_caches,
            &blacklist,
            now,
            &policy,
            &loads,
        );
        if sources.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                NodError::artifact(
                    "cache.fetch.unavailable",
                    "all cache fetch sources are exhausted or quarantined",
                )
            }));
        }
        let group: Vec<FetchSource> = sources.into_iter().take(max_parallel_sources).collect();
        let assigned_lists =
            assign_chunk_batches(group.len(), &remaining, policy.max_chunks_per_peer);
        if assigned_lists.iter().all(Vec::is_empty) {
            return Err(NodError::artifact(
                "cache.fetch.incomplete",
                "no fetch source could be assigned remaining chunks",
            ));
        }
        let mut group_progress = 0u64;
        let mut group_failed = false;
        let mut tasks: JoinSet<(FetchSource, FetchSourceOutcome)> = JoinSet::new();
        for (source, assigned) in group.iter().cloned().zip(assigned_lists) {
            if assigned.is_empty() {
                continue;
            }
            if source.tier() == CacheTier::Upstream {
                accounting.metrics.upstream_http_requests =
                    accounting.metrics.upstream_http_requests.saturating_add(1);
            }
            let deps = deps.clone();
            let namespace = namespace.clone();
            let locations = locations.clone();
            let lease = lease.clone();
            let limits = limits.clone();
            tasks.spawn(async move {
                let outcome = fetch_from_source(
                    deps, &source, &assigned, &locations, &lease, &namespace, &limits,
                )
                .await;
                (source, outcome)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((source, outcome)) => {
                    let completed_bytes = outcome
                        .completed
                        .iter()
                        .map(|(_, bytes)| *bytes)
                        .fold(0u64, u64::saturating_add);
                    let mut newly_completed = 0u64;
                    for (hash, _) in &outcome.completed {
                        if remaining.remove(hash) {
                            newly_completed = newly_completed.saturating_add(1);
                        }
                    }
                    group_progress = group_progress.saturating_add(newly_completed);
                    accounting.record_source(
                        source.tier(),
                        source.node_id(),
                        newly_completed,
                        completed_bytes,
                    );
                    if policy.active() && newly_completed > 0 {
                        if source_is_preferred(&source, &policy) {
                            accounting.metrics.wave_seeding_hits = accounting
                                .metrics
                                .wave_seeding_hits
                                .saturating_add(newly_completed);
                        } else {
                            accounting.metrics.wave_seeding_misses = accounting
                                .metrics
                                .wave_seeding_misses
                                .saturating_add(newly_completed);
                        }
                    }
                    if outcome.failed() {
                        group_failed = true;
                        if outcome.corrupt {
                            accounting.metrics.corrupt_chunks =
                                accounting.metrics.corrupt_chunks.saturating_add(1);
                        }
                        accounting.metrics.peer_failures =
                            accounting.metrics.peer_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        if source.tier() == CacheTier::Upstream {
                            accounting.metrics.upstream_http_failures =
                                accounting.metrics.upstream_http_failures.saturating_add(1);
                        }
                        deps.quarantine_source(&source.key());
                        let reason = outcome
                            .error
                            .as_ref()
                            .map(failure_reason)
                            .unwrap_or(if outcome.corrupt { "corrupt" } else { "error" });
                        note_source_failure(&deps, accounting, namespace, reason);
                        if let Some(error) = outcome.error {
                            last_error = Some(error);
                        }
                    }
                }
                Err(error) => {
                    group_failed = true;
                    accounting.metrics.peer_failures =
                        accounting.metrics.peer_failures.saturating_add(1);
                    note_source_failure(&deps, accounting, namespace, "error");
                    last_error = Some(NodError::artifact(
                        "cache.fetch.task",
                        format!("cache fetch source task failed: {error}"),
                    ));
                }
            }
        }
        if group_progress == 0 && !group_failed {
            return Err(NodError::artifact(
                "cache.fetch.incomplete",
                "cache fetch sources completed without providing remaining chunks",
            ));
        }
    }
    Ok(())
}

async fn fetch_from_source(
    deps: Arc<PeerDeps>,
    source: &FetchSource,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    match source {
        FetchSource::Peer(candidate) => {
            fetch_from_peer(
                deps,
                candidate.clone(),
                assigned,
                locations,
                lease,
                namespace,
                limits,
            )
            .await
        }
        FetchSource::Upstream(config) => {
            fetch_from_upstream(
                deps,
                config.clone(),
                assigned,
                locations,
                lease,
                namespace,
                limits,
            )
            .await
        }
    }
}

async fn fetch_from_peer(
    deps: Arc<PeerDeps>,
    candidate: CachePeerCandidate,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    let Some(client) = deps.client.clone() else {
        return FetchSourceOutcome {
            completed: Vec::new(),
            error: Some(NodError::artifact(
                "cache.peer.unavailable",
                "no outbound peer cache client is bound",
            )),
            corrupt: false,
        };
    };
    let mut by_manifest: BTreeMap<(String, ArtifactHash), (StorePathManifest, Vec<u32>)> =
        BTreeMap::new();
    for hash in assigned {
        let Some(location) = locations.get(hash) else {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(NodError::internal("chunk location missing during fetch")),
                corrupt: false,
            };
        };
        by_manifest
            .entry((location.manifest.store_path.clone(), location.manifest_hash))
            .or_insert_with(|| (location.manifest.clone(), Vec::new()))
            .1
            .push(location.chunk_index);
    }
    let max_parallel =
        deps.options
            .fetch
            .max_parallel_chunks
            .max(1)
            .min(candidate.max_concurrent_requests.max(1))
            .min(deps.options.seeding.max_parallel_chunks_per_peer.max(1)) as usize;
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    let gate = deps.peer_gate(candidate.node_id, candidate.max_concurrent_requests);
    let mut completed = Vec::new();
    let mut first_error = None;
    let mut corrupt = false;
    for ((store_path, _planned_manifest_hash), (manifest, mut chunk_indices)) in by_manifest {
        // Tier 0 manifests are synthesized and signed per serving node, so
        // their canonical hash/signature can differ between equivalent peers
        // even when the NAR and chunk map are identical. Resolve this source's
        // own manifest and align the chunk request to it before streaming.
        let manifest_permit = match gate.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => {
                first_error.get_or_insert_with(|| {
                    NodError::artifact("cache.fetch.task", "peer load gate closed")
                });
                continue;
            }
        };
        let manifest_result = tokio::time::timeout(
            timeout,
            client.fetch_manifest(&candidate, namespace, &store_path),
        )
        .await;
        drop(manifest_permit);
        let remote = match manifest_result {
            Ok(Ok(remote)) => remote,
            Ok(Err(error)) => {
                first_error.get_or_insert(error);
                continue;
            }
            Err(_) => {
                first_error.get_or_insert_with(|| {
                    NodError::timeout("peer manifest request timed out during chunk fetch")
                });
                continue;
            }
        };
        if remote.namespace != *namespace || remote.store_path != store_path {
            corrupt = true;
            first_error.get_or_insert_with(|| {
                NodError::artifact(
                    "cache.peer.invalid",
                    "peer manifest response namespace/store path mismatch",
                )
            });
            continue;
        }
        let remote_hash = match remote.manifest.manifest_hash() {
            Ok(hash) if hash == remote.manifest_hash => hash,
            Ok(_) => {
                corrupt = true;
                first_error.get_or_insert_with(|| {
                    NodError::artifact("cache.peer.invalid", "peer manifest hash mismatch")
                });
                continue;
            }
            Err(error) => {
                corrupt = true;
                first_error.get_or_insert_with(|| NodError::from(error));
                continue;
            }
        };
        if let Err(error) = deps
            .cache
            .verify_incoming_manifest(namespace, &remote.manifest)
            .await
        {
            corrupt = true;
            first_error.get_or_insert(error);
            continue;
        }
        if remote.manifest.nar_hash != manifest.nar_hash
            || remote.manifest.nar_size != manifest.nar_size
            || remote.manifest.chunks != manifest.chunks
        {
            first_error.get_or_insert_with(|| {
                NodError::artifact(
                    "cache.peer.incompatible",
                    "peer manifest content/chunking does not match planned manifest",
                )
            });
            continue;
        }
        let manifest_hash = remote_hash;
        chunk_indices.sort_unstable();
        chunk_indices.dedup();
        let mut remaining_chunks: BTreeMap<u32, ArtifactHash> = BTreeMap::new();
        for index in &chunk_indices {
            let Some(descriptor) = manifest.chunks.get(*index as usize) else {
                return FetchSourceOutcome {
                    completed: Vec::new(),
                    error: Some(NodError::artifact(
                        "cache.peer.invalid",
                        "planned chunk index is out of manifest bounds",
                    )),
                    corrupt: true,
                };
            };
            remaining_chunks.insert(*index, descriptor.content_hash);
        }
        let batches: Vec<Vec<u32>> = chunk_batches(
            &remaining_chunks,
            StorePathLimits::default().max_chunk_request_entries,
        )
        .into_iter()
        .map(|batch| batch.into_iter().map(|(index, _)| index).collect())
        .collect();
        let semaphore = Arc::new(tokio::sync::Semaphore::new(max_parallel));
        let mut tasks = JoinSet::new();
        for batch in batches {
            let permit = match semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    first_error.get_or_insert_with(|| {
                        NodError::artifact("cache.fetch.task", "peer fetch semaphore closed")
                    });
                    continue;
                }
            };
            let client = client.clone();
            let staging = deps.staging.clone();
            let candidate = candidate.clone();
            let manifest = manifest.clone();
            let lease = lease.clone();
            let namespace = namespace.clone();
            let store_path = store_path.clone();
            let limits = limits.clone();
            let gate = gate.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let _peer_permit = match gate.acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => {
                        return (
                            Vec::new(),
                            Some(NodError::artifact(
                                "cache.fetch.task",
                                "peer load gate closed",
                            )),
                            false,
                        )
                    }
                };
                let mut batch_completed = Vec::new();
                let request_id = uuid::Uuid::new_v4().to_string();
                let expected_namespace = namespace.clone();
                let query = CachePeerChunkQuery {
                    request_id: request_id.clone(),
                    namespace,
                    store_path,
                    manifest_hash,
                    chunks: batch.clone(),
                };
                let stream_result =
                    tokio::time::timeout(timeout, client.open_chunk_stream(&candidate, query))
                        .await;
                let mut stream = match stream_result {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => return (batch_completed, Some(error), false),
                    Err(_) => {
                        return (
                            batch_completed,
                            Some(NodError::timeout("peer chunk stream request timed out")),
                            false,
                        )
                    }
                };
                let requested: BTreeSet<u32> = batch.iter().copied().collect();
                let mut seen = BTreeSet::new();
                let mut error = None;
                let mut corrupt = false;
                loop {
                    let next = tokio::time::timeout(timeout, stream.next_chunk()).await;
                    match next {
                        Ok(Ok(Some(chunk))) => {
                            let index = chunk.chunk_index;
                            if !requested.contains(&index) || !seen.insert(index) {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk index was not requested or duplicated",
                                ));
                                break;
                            }
                            let Some(manifest_chunk) = manifest.chunks.get(index as usize) else {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk index out of manifest bounds",
                                ));
                                break;
                            };
                            if chunk.request_id != request_id
                                || chunk.namespace != expected_namespace
                                || chunk.store_path != manifest.store_path
                                || chunk.manifest_hash != manifest_hash
                            {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk metadata does not match request/manifest",
                                ));
                                break;
                            }
                            if let Err(verify_error) = verify_chunk_against_manifest(
                                manifest_chunk,
                                index,
                                &chunk,
                                limits.max_chunk_bytes,
                            ) {
                                corrupt = true;
                                error = Some(NodError::from(verify_error));
                                break;
                            }
                            if let Err(put_error) = staging
                                .put_chunk(
                                    &lease,
                                    &chunk.content_hash,
                                    &chunk.data,
                                    limits.max_chunk_bytes,
                                )
                                .await
                            {
                                corrupt = matches!(
                                    put_error,
                                    NodError::Artifact { ref code, .. }
                                        if code.contains("hash_mismatch")
                                            || code.contains("invalid")
                                );
                                error = Some(put_error);
                                break;
                            }
                            batch_completed.push((chunk.content_hash, chunk.raw_len));
                        }
                        Ok(Ok(None)) => break,
                        Ok(Err(stream_error)) => {
                            error = Some(stream_error);
                            break;
                        }
                        Err(_) => {
                            error = Some(NodError::timeout("peer chunk stream timed out"));
                            break;
                        }
                    }
                }
                let _ = stream.close().await;
                if error.is_none() && seen != requested {
                    error = Some(NodError::artifact(
                        "cache.peer.truncated",
                        "peer chunk stream ended before all requested chunks",
                    ));
                }
                (batch_completed, error, corrupt)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((batch_completed, error, batch_corrupt)) => {
                    completed.extend(batch_completed);
                    corrupt |= batch_corrupt;
                    if let Some(error) = error {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        NodError::artifact(
                            "cache.fetch.task",
                            format!("peer chunk task failed: {error}"),
                        )
                    });
                }
            }
        }
    }
    FetchSourceOutcome {
        completed,
        error: first_error,
        corrupt,
    }
}

async fn fetch_from_upstream(
    deps: Arc<PeerDeps>,
    config: HttpCacheConfig,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    let Some(upstream) = deps.upstream.clone() else {
        return FetchSourceOutcome {
            completed: Vec::new(),
            error: Some(NodError::artifact(
                "cache.upstream.unavailable",
                "no upstream HTTP cache adapter is bound",
            )),
            corrupt: false,
        };
    };
    let storage = deps.cache.ports().storage.clone();
    let data = deps.cache.ports().data.clone();
    let record = match deps.cache.namespace_record_checked(namespace).await {
        Ok(record) => record,
        Err(error) => {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(error),
                corrupt: false,
            }
        }
    };
    let mut by_manifest: BTreeMap<(String, ArtifactHash), (StorePathManifest, Vec<ArtifactHash>)> =
        BTreeMap::new();
    for hash in assigned {
        let Some(location) = locations.get(hash) else {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(NodError::internal(
                    "chunk location missing during upstream fetch",
                )),
                corrupt: false,
            };
        };
        by_manifest
            .entry((location.manifest.store_path.clone(), location.manifest_hash))
            .or_insert_with(|| (location.manifest.clone(), Vec::new()))
            .1
            .push(*hash);
    }
    let mut completed = Vec::new();
    let mut first_error = None;
    let mut corrupt = false;
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    for ((_, _), (manifest, hashes)) in by_manifest {
        let result: Result<Vec<(ArtifactHash, u64)>, NodError> = async {
            let info = match tokio::time::timeout(
                timeout,
                upstream.fetch_narinfo(&config, &manifest.store_path, limits),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => return Err(NodError::timeout("upstream narinfo request timed out")),
            };
            let Some(info) = info else {
                return Err(NodError::artifact(
                    "cache.upstream.not_found",
                    "upstream cache has no narinfo for store path",
                ));
            };
            deps.cache
                .verify_upstream_narinfo_trust(namespace, &record.trust, &info)
                .await?;
            validate_upstream_narinfo(&info, &manifest, limits)?;
            let temp = storage.create_temp_file("upstream-chunks").await?;
            let result: Result<Vec<(ArtifactHash, u64)>, NodError> = async {
                upstream.download_nar(&config, &info, &temp, limits).await?;
                let spec = ChunkingSpec::parse(&manifest.chunking)?;
                let scan = data
                    .scan_nar_file(
                        &temp,
                        spec,
                        limits,
                        Some(manifest.nar_hash),
                        Some(manifest.nar_size),
                    )
                    .await?;
                if scan.chunks != manifest.chunks {
                    return Err(NodError::artifact(
                        "cache.upstream.parity",
                        "upstream NAR chunking does not match manifest chunk map",
                    ));
                }
                let mut batch_completed = Vec::new();
                for hash in &hashes {
                    let Some(location) = locations.get(hash) else {
                        continue;
                    };
                    let Some(chunk) = manifest.chunks.get(location.chunk_index as usize) else {
                        return Err(NodError::artifact(
                            "cache.upstream.invalid",
                            "manifest chunk index out of bounds",
                        ));
                    };
                    if &chunk.content_hash != hash {
                        return Err(NodError::artifact(
                            "cache.upstream.invalid",
                            "manifest chunk hash/index mismatch",
                        ));
                    }
                    let bytes = storage
                        .read_temp_range(&temp, chunk.offset, chunk.raw_len)
                        .await?;
                    if bytes.len() as u64 != chunk.raw_len {
                        return Err(ArtifactError::HashMismatch {
                            expected: format!("{} bytes", chunk.raw_len),
                            actual: format!("{} bytes", bytes.len()),
                        }
                        .into());
                    }
                    let actual = ArtifactHash::of_bytes(&bytes);
                    if actual != *hash {
                        return Err(ArtifactError::HashMismatch {
                            expected: hash.to_hex(),
                            actual: actual.to_hex(),
                        }
                        .into());
                    }
                    deps.staging
                        .put_chunk(lease, hash, &bytes, limits.max_chunk_bytes)
                        .await?;
                    batch_completed.push((*hash, chunk.raw_len));
                }
                Ok(batch_completed)
            }
            .await;
            let _ = storage.remove_temp_file(&temp).await;
            result
        }
        .await;
        match result {
            Ok(batch_completed) => completed.extend(batch_completed),
            Err(error) => {
                corrupt = matches!(
                    error,
                    NodError::Artifact { ref code, .. }
                        if code.contains("hash_mismatch") || code.contains("parity")
                );
                first_error.get_or_insert(error);
            }
        }
    }
    FetchSourceOutcome {
        completed,
        error: first_error,
        corrupt,
    }
}

fn validate_prefetch_policy(
    deps: &PeerDeps,
    request: &CachePrefetchRequest,
) -> Result<(), NodError> {
    request.namespace.validate()?;
    if request.store_paths.is_empty() {
        return Err(ArtifactError::InvalidInput(
            "cache prefetch requires at least one store path".into(),
        )
        .into());
    }
    if request.store_paths.len() > deps.options.prefetch.max_paths as usize {
        return Err(ArtifactError::LimitExceeded(format!(
            "cache prefetch exceeds {} root paths",
            deps.options.prefetch.max_paths
        ))
        .into());
    }
    for path in &request.store_paths {
        validate_nix_store_path(path)?;
    }
    if !deps.prefetch_allowed(&request.namespace) {
        return Err(NodError::artifact(
            "cache.prefetch.disabled",
            format!(
                "cache prefetch is not enabled for namespace `{}`",
                request.namespace
            ),
        ));
    }
    match request.target {
        CachePrefetchTarget::Store => {
            if !deps.options.prefetch.allow_store {
                return Err(NodError::artifact(
                    "cache.prefetch.target",
                    "store prefetch target is not allowed by cache.prefetch policy",
                ));
            }
        }
        CachePrefetchTarget::Tier1b => {
            if !deps.options.prefetch.allow_tier1b {
                return Err(NodError::artifact(
                    "cache.prefetch.target",
                    "Tier 1b prefetch target is not allowed by cache.prefetch policy",
                ));
            }
            if !deps.peer_cache_allowed(&request.namespace) || deps.peer_cache.is_none() {
                return Err(NodError::artifact(
                    "cache.prefetch.target",
                    "Tier 1b peer cache is not enabled for this namespace",
                ));
            }
        }
    }
    Ok(())
}

async fn prefetch_store(
    deps: Arc<PeerDeps>,
    request: &CachePrefetchRequest,
    locks: &Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
) -> Result<CachePrefetchReport, NodError> {
    let namespace = request.namespace.clone();
    let mut manifests = 0u64;
    let mut skipped_local = 0u64;
    let mut chunks_fetched = 0u64;
    let mut bytes_fetched = 0u64;
    let mut imported_paths = Vec::new();
    let mut already_present = true;
    let mut staging_bytes_reclaimed = 0u64;
    let mut sources: BTreeMap<(CacheTier, Option<NodeId>), (u64, u64)> = BTreeMap::new();
    for path in &request.store_paths {
        let report = fetch_locked(
            deps.clone(),
            &CacheFetchRequest {
                namespace: namespace.clone(),
                store_path: path.clone(),
                closure: request.closure,
                context: request.context.clone(),
            },
            None,
            locks,
        )
        .await?;
        if report.manifest_hash.is_some() {
            manifests = manifests.saturating_add(1);
        }
        skipped_local = skipped_local.saturating_add(report.local_store_skips);
        chunks_fetched = chunks_fetched.saturating_add(report.chunks_fetched);
        bytes_fetched = bytes_fetched.saturating_add(report.bytes_fetched);
        imported_paths.extend(report.imported_paths);
        already_present &= report.already_present;
        staging_bytes_reclaimed =
            staging_bytes_reclaimed.saturating_add(report.staging_bytes_reclaimed);
        for source in report.sources {
            let entry = sources
                .entry((source.tier, source.node_id))
                .or_insert((0, 0));
            entry.0 = entry.0.saturating_add(source.chunks);
            entry.1 = entry.1.saturating_add(source.bytes);
        }
    }
    let mut source_list: Vec<CacheSourceUsage> = sources
        .into_iter()
        .map(|((tier, node_id), (chunks, bytes))| CacheSourceUsage {
            tier,
            node_id,
            chunks,
            bytes,
        })
        .collect();
    source_list.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    Ok(CachePrefetchReport {
        namespace,
        target: CachePrefetchTarget::Store,
        store_paths: request.store_paths.clone(),
        manifests,
        skipped_local,
        chunks_fetched,
        bytes_fetched,
        chunks_admitted: 0,
        bytes_admitted: 0,
        imported_paths,
        already_present,
        evictions: 0,
        staging_bytes_reclaimed,
        sources: source_list,
    })
}

async fn prefetch_tier1b(
    deps: Arc<PeerDeps>,
    request: &CachePrefetchRequest,
    accounting: &mut FetchAccounting,
) -> Result<CachePrefetchReport, NodError> {
    let peer_cache = deps.peer_cache.clone().ok_or_else(|| {
        NodError::artifact(
            "cache.peer_cache.unavailable",
            "no Tier 1b peer cache adapter is bound",
        )
    })?;
    let nix_export = deps.cache.ports().nix_export.clone().ok_or_else(|| {
        NodError::artifact(
            "cache.nix_unavailable",
            "no Nix NAR export adapter is bound",
        )
    })?;
    let limits = deps.cache.options().limits.clone();
    let namespace = request.namespace.clone();
    let mut resolved: BTreeMap<String, (StorePathManifest, ArtifactHash)> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut scheduled: BTreeSet<String> = request.store_paths.iter().cloned().collect();
    let mut skipped_local = 0u64;
    let mut stack: Vec<(String, bool)> = request
        .store_paths
        .iter()
        .rev()
        .map(|path| (path.clone(), false))
        .collect();
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            order.push(path);
            continue;
        }
        if nix_export.has_store_path(&path).await.unwrap_or(false) {
            skipped_local = skipped_local.saturating_add(1);
            let _ = peer_cache.remove_store_path(&namespace, &path).await;
            stack.push((path.clone(), true));
            if request.closure {
                if let Ok(paths) = nix_export.query_paths(&path, false).await {
                    if let Some(meta) = paths.into_iter().find(|meta| meta.store_path == path) {
                        for reference in meta.references.iter().rev() {
                            if reference != &path && scheduled.insert(reference.clone()) {
                                stack.push((reference.clone(), false));
                            }
                        }
                    }
                }
            }
            continue;
        }
        let (manifest, hash, _tier, _node) = match resolve_manifest_for_fetch(
            &deps,
            &namespace,
            &path,
            None,
            None,
            &request.context,
            accounting,
        )
        .await
        {
            Ok(value) => value,
            Err(error) if request.store_paths.contains(&path) => return Err(error),
            Err(error) => {
                return Err(NodError::artifact(
                    "cache.closure",
                    format!(
                        "reference store path could not be resolved for prefetch: {}",
                        error_code(&error)
                    ),
                ))
            }
        };
        if request.closure {
            for reference in manifest.references.iter().rev() {
                if reference != &path && scheduled.insert(reference.clone()) {
                    stack.push((reference.clone(), false));
                }
            }
        }
        resolved.insert(path.clone(), (manifest, hash));
        stack.push((path, true));
        if resolved.len() > limits.max_closure_paths {
            return Err(ArtifactError::LimitExceeded(format!(
                "prefetch closure exceeds {} paths",
                limits.max_closure_paths
            ))
            .into());
        }
    }
    let mut manifests = 0u64;
    let mut chunks_admitted = 0u64;
    let mut bytes_admitted = 0u64;
    let mut evictions = 0u64;
    let mut staging_bytes_reclaimed = 0u64;
    let mut paths: Vec<String> = resolved.keys().cloned().collect();
    paths.sort();
    for path in paths {
        let Some((manifest, hash)) = resolved.get(&path).cloned() else {
            continue;
        };
        let existing = peer_cache
            .get_manifest_by_hash(&namespace, &hash)
            .await?
            .is_some();
        let stats_before = peer_cache.stats().await?;
        peer_cache
            .put_manifest(&namespace, manifest.clone(), &hash)
            .await?;
        let mut unique_missing: BTreeMap<ArtifactHash, (u32, u64)> = BTreeMap::new();
        for (index, chunk) in manifest.chunks.iter().enumerate() {
            if peer_cache
                .get_chunk(&namespace, &hash, index as u32, limits.max_chunk_bytes)
                .await
                .is_err()
            {
                unique_missing
                    .entry(chunk.content_hash)
                    .or_insert((index as u32, chunk.raw_len));
            }
        }
        if !unique_missing.is_empty() {
            let needs: Vec<CacheStageChunkNeed> = unique_missing
                .iter()
                .map(|(content_hash, (_, raw_len))| CacheStageChunkNeed {
                    content_hash: *content_hash,
                    raw_len: *raw_len,
                })
                .collect();
            let lease = match deps.staging.acquire_operation(&namespace, &needs).await {
                Ok(lease) => lease,
                Err(error) => {
                    if !existing {
                        let _ = peer_cache.discard_manifest(&namespace, &hash).await;
                    }
                    return Err(error);
                }
            };
            let locations: BTreeMap<ArtifactHash, ChunkLocation> = manifest
                .chunks
                .iter()
                .enumerate()
                .map(|(index, chunk)| {
                    (
                        chunk.content_hash,
                        ChunkLocation {
                            manifest: manifest.clone(),
                            manifest_hash: hash,
                            chunk_index: index as u32,
                        },
                    )
                })
                .collect();
            let available: BTreeSet<ArtifactHash> =
                lease.available_chunks.iter().copied().collect();
            let to_fetch: Vec<ArtifactHash> = unique_missing
                .keys()
                .filter(|hash| !available.contains(*hash))
                .copied()
                .collect();
            if !to_fetch.is_empty() {
                if let Err(error) = fetch_missing_arc(
                    deps.clone(),
                    &namespace,
                    &to_fetch,
                    &locations,
                    &lease,
                    &limits,
                    std::slice::from_ref(&path),
                    accounting,
                )
                .await
                {
                    let _ = deps.staging.finish_failure(&lease).await;
                    if !existing {
                        let _ = peer_cache.discard_manifest(&namespace, &hash).await;
                    }
                    return Err(error);
                }
            }
            let mut admitted_chunks = 0u64;
            let mut admitted_bytes = 0u64;
            for (content_hash, (index, raw_len)) in &unique_missing {
                let bytes = match deps
                    .staging
                    .get_chunk(&namespace, content_hash, limits.max_chunk_bytes)
                    .await
                {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let _ = deps.staging.finish_failure(&lease).await;
                        if !existing {
                            let _ = peer_cache.discard_manifest(&namespace, &hash).await;
                        }
                        return Err(error);
                    }
                };
                if let Err(error) = peer_cache
                    .put_chunk(&namespace, &hash, *index, &bytes, limits.max_chunk_bytes)
                    .await
                {
                    let _ = deps.staging.finish_failure(&lease).await;
                    if !existing {
                        let _ = peer_cache.discard_manifest(&namespace, &hash).await;
                    }
                    return Err(error);
                }
                admitted_chunks = admitted_chunks.saturating_add(1);
                admitted_bytes = admitted_bytes.saturating_add(*raw_len);
            }
            let all_hashes: Vec<ArtifactHash> = manifest
                .chunks
                .iter()
                .map(|chunk| chunk.content_hash)
                .collect();
            let release = deps.staging.finish_success(&lease, &all_hashes).await?;
            staging_bytes_reclaimed =
                staging_bytes_reclaimed.saturating_add(release.bytes_reclaimed);
            chunks_admitted = chunks_admitted.saturating_add(admitted_chunks);
            bytes_admitted = bytes_admitted.saturating_add(admitted_bytes);
        }
        let stats_after = peer_cache.stats().await?;
        evictions =
            evictions.saturating_add(stats_after.evictions.saturating_sub(stats_before.evictions));
        manifests = manifests.saturating_add(1);
    }
    let (chunks_fetched, bytes_fetched) = accounting.total_fetched();
    let sources = accounting.source_breakdown();
    let _ = order;
    Ok(CachePrefetchReport {
        namespace,
        target: CachePrefetchTarget::Tier1b,
        store_paths: request.store_paths.clone(),
        manifests,
        skipped_local,
        chunks_fetched,
        bytes_fetched,
        chunks_admitted,
        bytes_admitted,
        imported_paths: Vec::new(),
        already_present: resolved.is_empty() && skipped_local > 0,
        evictions,
        staging_bytes_reclaimed,
        sources,
    })
}

pub(super) async fn prefetch_locked(
    deps: Arc<PeerDeps>,
    request: &CachePrefetchRequest,
    locks: &Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
) -> Result<CachePrefetchReport, NodError> {
    let started = Instant::now();
    let mut accounting = FetchAccounting::default();
    let namespace = request.namespace.clone();
    let result: Result<CachePrefetchReport, NodError> = async {
        validate_prefetch_policy(&deps, request)?;
        match request.target {
            CachePrefetchTarget::Store => prefetch_store(deps.clone(), request, locks).await,
            CachePrefetchTarget::Tier1b => {
                prefetch_tier1b(deps.clone(), request, &mut accounting).await
            }
        }
    }
    .await;
    match result {
        Ok(report) => {
            let (chunks, bytes) = if report.target == CachePrefetchTarget::Tier1b {
                (report.chunks_admitted, report.bytes_admitted)
            } else {
                (report.chunks_fetched, report.bytes_fetched)
            };
            let mut peer = accounting.metrics;
            peer.prefetch_runs = peer.prefetch_runs.saturating_add(1);
            peer.prefetch_paths = peer
                .prefetch_paths
                .saturating_add(request.store_paths.len() as u64);
            peer.prefetch_chunks = peer.prefetch_chunks.saturating_add(chunks);
            peer.prefetch_bytes = peer.prefetch_bytes.saturating_add(bytes);
            if report.target == CachePrefetchTarget::Tier1b {
                peer.tier1b_admissions = peer.tier1b_admissions.saturating_add(report.manifests);
                peer.tier1b_evictions = peer.tier1b_evictions.saturating_add(report.evictions);
            }
            let delta = CacheMetrics {
                peer,
                ..Default::default()
            };
            let _ = deps.cache.add_metrics_checked(&namespace, &delta).await;
            deps.cache.publish_event(Event::CachePrefetchCompleted {
                namespace: namespace.to_string(),
                target: report.target.as_str().to_string(),
                paths: request.store_paths.len() as u64,
                manifests: report.manifests,
                chunks_fetched: report.chunks_fetched,
                bytes_fetched: report.bytes_fetched,
                imported_paths: report.imported_paths.len() as u64,
                evictions: report.evictions,
            });
            deps.cache.publish_usage(CacheUsageEvent {
                namespace: namespace.clone(),
                operation: CacheUsageOperation::Prefetch,
                bytes_in: report.bytes_fetched,
                bytes_out: 0,
                bytes_deduplicated: 0,
                bytes_reclaimed: report.staging_bytes_reclaimed,
                requests: 1,
                manifests: report.manifests,
                chunks,
                chunks_written: report.chunks_admitted,
                chunks_deduplicated: 0,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: deps.cache.now(),
            });
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.prefetch",
                    "prefetch",
                    "completed",
                    format!(
                        "namespace={} target={} roots={} manifests={} chunks_admitted={} bytes_admitted={} evictions={}",
                        namespace,
                        report.target.as_str(),
                        request.store_paths.len(),
                        report.manifests,
                        report.chunks_admitted,
                        report.bytes_admitted,
                        report.evictions
                    ),
                    started,
                )
                .await;
            Ok(report)
        }
        Err(error) => {
            let mut peer = accounting.metrics;
            peer.prefetch_failures = peer.prefetch_failures.saturating_add(1);
            let quota_rejected = matches!(
                &error,
                NodError::Artifact { code, .. } if code == "cache.peer_cache.quota"
            ) || error.to_string().contains("quota");
            if quota_rejected {
                peer.tier1b_quota_rejects = peer.tier1b_quota_rejects.saturating_add(1);
            }
            let _ = deps
                .cache
                .add_metrics_checked(
                    &namespace,
                    &CacheMetrics {
                        peer,
                        ..Default::default()
                    },
                )
                .await;
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.prefetch",
                    "prefetch",
                    "failed",
                    format!(
                        "namespace={} target={} error={}",
                        namespace,
                        request.target.as_str(),
                        error_code(&error)
                    ),
                    started,
                )
                .await;
            Err(error)
        }
    }
}

impl CachePeerService {
    /// Fetches, verifies and imports a store path/closure from authorized
    /// peers or explicit upstream HTTP caches.
    pub async fn fetch(&self, request: CacheFetchRequest) -> Result<CacheFetchReport, NodError> {
        fetch_locked(self.deps.clone(), &request, None, &self.fetch_locks).await
    }

    /// Fetches with optional request metadata (a derivation hint for
    /// policy-gated build-through on a miss).
    pub async fn fetch_with_deriver(
        &self,
        request: CacheFetchRequest,
        deriver: Option<&str>,
    ) -> Result<CacheFetchReport, NodError> {
        fetch_locked(self.deps.clone(), &request, deriver, &self.fetch_locks).await
    }

    /// Explicit policy-gated prefetch into the local store or Tier 1b cache.
    pub async fn prefetch(
        &self,
        request: CachePrefetchRequest,
    ) -> Result<CachePrefetchReport, NodError> {
        prefetch_locked(self.deps.clone(), &request, &self.fetch_locks).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_selection_orders_tiers_and_honors_quarantine_and_expiry() {
        let peer0 = nod_domain::identity::NodeKeypair::from_secret_bytes([1; 32]).node_id();
        let peer2 = nod_domain::identity::NodeKeypair::from_secret_bytes([2; 32]).node_id();
        let now = nod_domain::time::from_unix_secs(100);
        let candidates = vec![
            CachePeerCandidate {
                name: "cache".into(),
                node_id: peer2,
                endpoint: "ticket2".into(),
                tier: CacheTier::Tier2,
                expires_at: None,
                max_concurrent_requests: 4,
                max_bytes_per_sec: 0,
                rollout_wave: None,
                previous_generation: false,
            },
            CachePeerCandidate {
                name: "edge".into(),
                node_id: peer0,
                endpoint: "ticket0".into(),
                tier: CacheTier::Tier0,
                expires_at: Some(nod_domain::time::from_unix_secs(200)),
                max_concurrent_requests: 4,
                max_bytes_per_sec: 0,
                rollout_wave: None,
                previous_generation: false,
            },
            CachePeerCandidate {
                name: "stale".into(),
                node_id: nod_domain::identity::NodeKeypair::from_secret_bytes([3; 32]).node_id(),
                endpoint: "ticket3".into(),
                tier: CacheTier::Tier0,
                expires_at: Some(nod_domain::time::from_unix_secs(99)),
                max_concurrent_requests: 1,
                max_bytes_per_sec: 0,
                rollout_wave: None,
                previous_generation: false,
            },
        ];
        let upstream = vec![
            HttpCacheConfig {
                base_url: "http://upstream-a".into(),
                timeout_secs: Some(5),
            },
            HttpCacheConfig {
                base_url: "http://upstream-b".into(),
                timeout_secs: Some(5),
            },
        ];
        let selected = select_fetch_sources(&candidates, &upstream, &BTreeMap::new(), now);
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{peer0}:tier0"));
        assert_eq!(keys[1], format!("peer:{peer2}:tier2"));
        assert_eq!(keys[2], "upstream:http://upstream-a");
        assert_eq!(keys[3], "upstream:http://upstream-b");
        let mut blacklist = BTreeMap::new();
        blacklist.insert(
            format!("peer:{peer0}:tier0"),
            nod_domain::time::from_unix_secs(150),
        );
        let selected = select_fetch_sources(&candidates, &upstream, &blacklist, now);
        assert_eq!(selected[0].key(), format!("peer:{peer2}:tier2"));
        assert_eq!(selected.len(), 3);
    }

    fn candidate(
        seed: u8,
        tier: CacheTier,
        wave: Option<u32>,
        previous: bool,
        max_concurrent: u32,
    ) -> CachePeerCandidate {
        let node_id = nod_domain::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id();
        CachePeerCandidate {
            name: format!("peer-{seed}"),
            node_id,
            endpoint: format!("ticket-{seed}"),
            tier,
            expires_at: None,
            max_concurrent_requests: max_concurrent,
            max_bytes_per_sec: 0,
            rollout_wave: wave,
            previous_generation: previous,
        }
    }

    #[test]
    fn wave_policy_prefers_earlier_tier0_and_demotes_at_cap_sources() {
        let now = nod_domain::time::from_unix_secs(100);
        let earlier = candidate(1, CacheTier::Tier0, Some(2), false, 2);
        let same_wave = candidate(2, CacheTier::Tier0, Some(3), false, 2);
        let unknown_wave = candidate(3, CacheTier::Tier0, None, false, 2);
        let tier1b = candidate(4, CacheTier::Tier1b, Some(2), false, 1);
        let tier2 = candidate(5, CacheTier::Tier2, None, false, 2);
        let upstream = vec![HttpCacheConfig {
            base_url: "http://upstream".into(),
            timeout_secs: Some(5),
        }];
        let candidates = vec![
            unknown_wave.clone(),
            tier2.clone(),
            tier1b.clone(),
            same_wave.clone(),
            earlier.clone(),
        ];
        let policy = FetchSourcePolicy {
            wave_preference: true,
            local_wave: Some(3),
            rollback: false,
            max_chunks_per_peer: 2,
            max_parallel_chunks_per_peer: 2,
        };
        let selected = select_fetch_sources_with_policy(
            &candidates,
            &upstream,
            &BTreeMap::new(),
            now,
            &policy,
            &BTreeMap::new(),
        );
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{}:tier0", earlier.node_id));
        assert_eq!(keys[1], format!("peer:{}:tier0", same_wave.node_id));
        assert_eq!(keys[2], format!("peer:{}:tier0", unknown_wave.node_id));
        assert_eq!(keys[3], format!("peer:{}:tier1b", tier1b.node_id));
        assert_eq!(keys[4], format!("peer:{}:tier2", tier2.node_id));
        assert_eq!(keys[5], "upstream:http://upstream");
        assert!(source_is_preferred(&selected[0], &policy));
        assert!(!source_is_preferred(&selected[1], &policy));
        // A saturated earlier-wave peer is demoted behind available sources.
        let loads = BTreeMap::from([(earlier.node_id, 2)]);
        let selected = select_fetch_sources_with_policy(
            &candidates,
            &upstream,
            &BTreeMap::new(),
            now,
            &policy,
            &loads,
        );
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{}:tier0", same_wave.node_id));
        assert_eq!(keys[1], format!("peer:{}:tier0", unknown_wave.node_id));
        assert_eq!(keys[2], format!("peer:{}:tier1b", tier1b.node_id));
        assert_eq!(keys[3], format!("peer:{}:tier2", tier2.node_id));
        assert_eq!(keys[4], "upstream:http://upstream");
        assert_eq!(keys[5], format!("peer:{}:tier0", earlier.node_id));
        // Wave preference disabled keeps pure tier order (earlier wave is a
        // Tier 0 peer and still ranks by deterministic node id).
        let disabled = FetchSourcePolicy {
            wave_preference: false,
            ..policy
        };
        let selected = select_fetch_sources_with_policy(
            &candidates,
            &upstream,
            &BTreeMap::new(),
            now,
            &disabled,
            &BTreeMap::new(),
        );
        assert_eq!(selected[0].tier(), CacheTier::Tier0);
        assert!(!source_is_preferred(&selected[0], &disabled));
    }

    #[test]
    fn rollback_prefers_previous_generation_tier0_then_tier2_fallback() {
        let now = nod_domain::time::from_unix_secs(100);
        let previous = candidate(1, CacheTier::Tier0, None, true, 2);
        let normal = candidate(2, CacheTier::Tier0, None, false, 2);
        let tier2 = candidate(3, CacheTier::Tier2, None, false, 2);
        let upstream = vec![HttpCacheConfig {
            base_url: "http://upstream".into(),
            timeout_secs: Some(5),
        }];
        let policy = FetchSourcePolicy {
            wave_preference: false,
            local_wave: Some(4),
            rollback: true,
            max_chunks_per_peer: 0,
            max_parallel_chunks_per_peer: 2,
        };
        let selected = select_fetch_sources_with_policy(
            &[normal.clone(), tier2.clone(), previous.clone()],
            &upstream,
            &BTreeMap::new(),
            now,
            &policy,
            &BTreeMap::new(),
        );
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{}:tier0", previous.node_id));
        assert!(source_is_preferred(&selected[0], &policy));
        assert_eq!(keys[1], format!("peer:{}:tier0", normal.node_id));
        assert_eq!(keys[2], format!("peer:{}:tier2", tier2.node_id));
        assert_eq!(keys[3], "upstream:http://upstream");
        // Previous generation GC'd/offline: Tier 0 normal then Tier 2, then
        // upstream; fallback remains deterministic.
        let mut expired = previous.clone();
        expired.expires_at = Some(nod_domain::time::from_unix_secs(99));
        let selected = select_fetch_sources_with_policy(
            &[normal.clone(), tier2.clone(), expired],
            &upstream,
            &BTreeMap::new(),
            now,
            &policy,
            &BTreeMap::new(),
        );
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{}:tier0", normal.node_id));
        assert_eq!(keys[1], format!("peer:{}:tier2", tier2.node_id));
        assert_eq!(keys[2], "upstream:http://upstream");
        assert_eq!(keys.len(), 3);
        // No Tier 0 left: Tier 2 is selected before upstream.
        let selected = select_fetch_sources_with_policy(
            std::slice::from_ref(&tier2),
            &upstream,
            &BTreeMap::new(),
            now,
            &policy,
            &BTreeMap::new(),
        );
        assert_eq!(selected[0].tier(), CacheTier::Tier2);
    }

    #[test]
    fn availability_hints_annotate_only_authorized_valid_candidates() {
        let now = nod_domain::time::from_unix_secs(100);
        let namespace = CacheNamespace::default();
        let a = candidate(1, CacheTier::Tier0, None, false, 2);
        let b = candidate(2, CacheTier::Tier0, None, false, 2);
        let unknown = candidate(3, CacheTier::Tier0, None, false, 2);
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".to_string();
        let hints = vec![
            CacheAvailabilityRecord {
                node_id: a.node_id,
                namespace: namespace.clone(),
                store_path: Some(path.clone()),
                manifest_hash: ArtifactHash::of_bytes(b"m"),
                tier: CacheTier::Tier0,
                expires_at: nod_domain::time::from_unix_secs(200),
                capacity_hint: None,
                authoritative: false,
                rollout_wave: Some(1),
                previous_generation: false,
            },
            // Unknown peer hint is ignored (never creates candidates).
            CacheAvailabilityRecord {
                node_id: unknown.node_id,
                namespace: namespace.clone(),
                store_path: Some(path.clone()),
                manifest_hash: ArtifactHash::of_bytes(b"m"),
                tier: CacheTier::Tier0,
                expires_at: nod_domain::time::from_unix_secs(200),
                capacity_hint: None,
                authoritative: false,
                rollout_wave: Some(1),
                previous_generation: false,
            },
            // Expired hint for B is ignored.
            CacheAvailabilityRecord {
                node_id: b.node_id,
                namespace: namespace.clone(),
                store_path: Some(path.clone()),
                manifest_hash: ArtifactHash::of_bytes(b"m"),
                tier: CacheTier::Tier0,
                expires_at: nod_domain::time::from_unix_secs(99),
                capacity_hint: None,
                authoritative: false,
                rollout_wave: Some(1),
                previous_generation: true,
            },
            // Tier mismatch for A is ignored.
            CacheAvailabilityRecord {
                node_id: a.node_id,
                namespace: namespace.clone(),
                store_path: Some(path.clone()),
                manifest_hash: ArtifactHash::of_bytes(b"m"),
                tier: CacheTier::Tier1b,
                expires_at: nod_domain::time::from_unix_secs(300),
                capacity_hint: None,
                authoritative: false,
                rollout_wave: Some(2),
                previous_generation: true,
            },
        ];
        let annotated = apply_availability_hints(
            &[a.clone(), b.clone()],
            &hints,
            &namespace,
            std::slice::from_ref(&path),
            now,
        );
        assert_eq!(annotated.len(), 2);
        assert_eq!(annotated[0].rollout_wave, Some(1));
        assert!(!annotated[0].previous_generation);
        assert_eq!(annotated[1].rollout_wave, None);
        assert!(!annotated[1].previous_generation);
        // A valid previous-generation hint on B annotates it for rollback.
        let mut valid_b = hints[0].clone();
        valid_b.node_id = b.node_id;
        valid_b.rollout_wave = Some(2);
        valid_b.previous_generation = true;
        let annotated = apply_availability_hints(
            &[a, b.clone()],
            &[valid_b.clone()],
            &namespace,
            &[path],
            now,
        );
        assert_eq!(annotated[1].rollout_wave, Some(2));
        assert!(annotated[1].previous_generation);
        // Wrong namespace is ignored.
        let other = CacheNamespace::parse("other").unwrap();
        let annotated = apply_availability_hints(&[b], &[valid_b], &other, &[], now);
        assert_eq!(annotated[0].rollout_wave, None);
    }

    #[test]
    fn chunk_assignment_bounds_per_peer_and_covers_all_chunks() {
        let hashes: BTreeSet<ArtifactHash> = (0..5u8)
            .map(|index| ArtifactHash::of_bytes(&[index]))
            .collect();
        let buckets = assign_chunk_batches(2, &hashes, 2);
        assert_eq!(buckets.len(), 2);
        assert!(buckets.iter().all(|bucket| bucket.len() <= 2));
        let assigned: Vec<ArtifactHash> = buckets.iter().flatten().copied().collect();
        assert!(!assigned.is_empty() && assigned.len() < hashes.len());
        let mut remaining: BTreeSet<ArtifactHash> = hashes.clone();
        for hash in &assigned {
            remaining.remove(hash);
        }
        let next = assign_chunk_batches(2, &remaining, 2);
        assert_eq!(next.iter().map(Vec::len).sum::<usize>(), 1);
        // Single source or unlimited cap receives everything.
        let single = assign_chunk_batches(1, &hashes, 1);
        assert_eq!(single[0].len(), 5);
        let unlimited = assign_chunk_batches(2, &hashes, 0);
        assert_eq!(unlimited.iter().map(Vec::len).sum::<usize>(), 5);
    }

    #[test]
    #[ignore]
    fn benchmark_rollout_policy_selection_and_canary_partition() {
        let now = nod_domain::time::from_unix_secs(100);
        let earlier = candidate(1, CacheTier::Tier0, Some(1), false, 2);
        let same = candidate(2, CacheTier::Tier0, Some(2), false, 2);
        let tier1b = candidate(3, CacheTier::Tier1b, Some(1), false, 2);
        let tier2 = candidate(4, CacheTier::Tier2, None, false, 2);
        let candidates = vec![tier2.clone(), tier1b.clone(), same.clone(), earlier.clone()];
        let upstream = vec![HttpCacheConfig {
            base_url: "http://127.0.0.1:1".into(),
            timeout_secs: Some(5),
        }];
        let policy = FetchSourcePolicy {
            wave_preference: true,
            local_wave: Some(2),
            rollback: false,
            max_chunks_per_peer: 64,
            max_parallel_chunks_per_peer: 2,
        };
        let loads = BTreeMap::from([(earlier.node_id, 2)]);
        let blacklist = BTreeMap::new();
        let iterations = 200_000u32;
        let started = std::time::Instant::now();
        let mut checksum = 0u64;
        for _ in 0..iterations {
            let selected = select_fetch_sources_with_policy(
                &candidates,
                &upstream,
                &blacklist,
                now,
                &policy,
                &loads,
            );
            checksum = checksum.wrapping_add(selected.len() as u64);
        }
        let elapsed = started.elapsed();
        let ns_per_op = elapsed.as_nanos() / u128::from(iterations);
        assert_eq!(checksum, u64::from(iterations) * 5);
        // Canary/cap model: 10,000 chunks over 4 peers capped at 64 each.
        let chunks: BTreeSet<ArtifactHash> = (0..10_000u32)
            .map(|index| ArtifactHash::of_bytes(&index.to_le_bytes()))
            .collect();
        let started_assign = std::time::Instant::now();
        let mut remaining = chunks.clone();
        let mut rounds = 0u32;
        let mut max_bucket = 0usize;
        while !remaining.is_empty() {
            let buckets = assign_chunk_batches(4, &remaining, 64);
            max_bucket = max_bucket.max(buckets.iter().map(Vec::len).max().unwrap_or(0));
            let mut progressed = false;
            for bucket in buckets {
                for hash in bucket {
                    if remaining.remove(&hash) {
                        progressed = true;
                    }
                }
            }
            assert!(progressed);
            rounds += 1;
        }
        let assign_elapsed = started_assign.elapsed();
        let hits = 9_000u64;
        let misses = 1_000u64;
        let hit_ratio_bps = hits * 10_000 / (hits + misses);
        println!(
            "BENCH policy_select_ns_per_op={ns_per_op} iterations={iterations} canary_peers=4 cap_per_peer=64 chunks={} rounds={rounds} max_bucket={max_bucket} assign_total_ms={} wave_hit_ratio_bps={hit_ratio_bps}",
            chunks.len(),
            assign_elapsed.as_millis()
        );
    }

    #[test]
    fn fallback_reasons_are_safe_bounded_labels() {
        let mut accounting = FetchAccounting::default();
        accounting.record_fallback(failure_reason(&NodError::timeout("t")));
        accounting.record_fallback(failure_reason(&NodError::artifact(
            "cache.peer.invalid",
            "corrupt",
        )));
        accounting.record_fallback("stale_hint");
        assert_eq!(
            accounting.metrics.fallback_reasons.get("unreachable"),
            Some(&1)
        );
        assert_eq!(accounting.metrics.fallback_reasons.get("corrupt"), Some(&1));
        assert_eq!(
            accounting.metrics.fallback_reasons.get("stale_hint"),
            Some(&1)
        );
    }
}
