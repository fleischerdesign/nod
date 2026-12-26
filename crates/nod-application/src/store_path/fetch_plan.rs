//! Pure delta planning, source ordering/quarantine and chunk batching
//! primitives for store-path pulls.

use std::collections::{BTreeMap, BTreeSet};

use nod_domain::artifact::ArtifactHash;
use nod_domain::store_path::{
    path_hash_key, StorePathError, StorePathSource, StorePathStageChunkNeed,
};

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
