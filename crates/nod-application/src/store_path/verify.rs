//! Verification helpers for store-path pulls: manifest stream reconstruction,
//! closure digest/metadata binding and final local closure completeness.

use nod_domain::artifact::ArtifactHash;
use nod_domain::ports::store_path::{StorePathNixPort, StorePathSourcePort};
use nod_domain::store_path::{
    validate_closure, verify_manifest_ca_static, CaBinding, ClosureDigestAccumulator,
    ManifestTrustOutcome, NarChunk, StoreClosureEntry, StorePathCancellation, StorePathError,
    StorePathLimits, StorePathManifest, StorePathManifestChunkPage, StorePathManifestRequest,
    StorePathSource, StoreTrustPolicy,
};

/// Fetched, verified manifest plus any pending flat/text content-address
/// proof that the caller must verify against the NAR content before import.
#[derive(Debug, Clone)]
pub(crate) struct VerifiedManifest {
    pub(crate) manifest: StorePathManifest,
    pub(crate) pending_ca: Option<CaBinding>,
}

/// Fetches a manifest header + descriptor pages, reconstructs and validates
/// the canonical manifest, verifies its hash/signature/metadata binding and
/// Nix signatures under `trust`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_verified_manifest(
    source_port: &dyn StorePathSourcePort,
    source: &StorePathSource,
    request: &StorePathManifestRequest,
    expected_entry: &StoreClosureEntry,
    limits: &StorePathLimits,
    trust: &StoreTrustPolicy,
    cancellation: &StorePathCancellation,
) -> Result<VerifiedManifest, StorePathError> {
    request.validate()?;
    cancellation.check()?;
    let mut stream = source_port
        .open_manifest_stream(source, request, limits)
        .await?;
    let result: Result<VerifiedManifest, StorePathError> = async {
        let header = stream.header().clone();
        header.validate(limits)?;
        if header.request_id != request.request_id
            || header.scope != request.scope
            || header.store_path != request.store_path
        {
            return Err(StorePathError::ManifestMismatch(
                "manifest header request/scope/path mismatch".into(),
            ));
        }
        if header.nar_hash != expected_entry.nar_hash {
            return Err(StorePathError::ManifestStale(format!(
                "source manifest nar_hash {} does not match closure entry {}",
                header.nar_hash, expected_entry.nar_hash
            )));
        }
        if let Some(expected_hash) = &request.expected_nar_hash {
            if &header.nar_hash != expected_hash {
                return Err(StorePathError::ManifestStale(
                    "source manifest nar_hash does not match requested expected_nar_hash".into(),
                ));
            }
        }
        let mut chunks: Vec<NarChunk> = Vec::new();
        let mut expected_page_index = 0u64;
        let mut expected_offset = 0u64;
        let total_chunks = usize::try_from(header.chunk_count).map_err(|_| {
            StorePathError::Limit("manifest chunk_count exceeds addressable size".into())
        })?;
        if total_chunks > limits.max_chunks {
            return Err(StorePathError::Limit(format!(
                "manifest chunk_count {total_chunks} exceeds max_chunks {}",
                limits.max_chunks
            )));
        }
        loop {
            cancellation.check()?;
            let page: StorePathManifestChunkPage = match stream.next_page().await? {
                Some(page) => page,
                None => {
                    return Err(StorePathError::Protocol(
                        "manifest descriptor stream ended before complete page".into(),
                    ))
                }
            };
            page.validate(limits, &header)?;
            if page.page_index != expected_page_index {
                return Err(StorePathError::ManifestMismatch(format!(
                    "manifest chunk page index {} does not match expected {expected_page_index}",
                    page.page_index
                )));
            }
            for chunk in &page.chunks {
                if chunk.offset != expected_offset {
                    return Err(StorePathError::ManifestMismatch(
                        "manifest chunk offsets are not contiguous".into(),
                    ));
                }
                expected_offset = expected_offset.checked_add(chunk.raw_len).ok_or_else(|| {
                    StorePathError::Limit("manifest chunk offset overflow".into())
                })?;
                if chunks.len() >= total_chunks {
                    return Err(StorePathError::ManifestMismatch(
                        "manifest descriptor pages contain more chunks than header chunk_count"
                            .into(),
                    ));
                }
                chunks.push(chunk.clone());
            }
            if page.complete {
                break;
            }
            expected_page_index = expected_page_index.saturating_add(1);
        }
        if chunks.len() != total_chunks {
            return Err(StorePathError::ManifestMismatch(format!(
                "manifest provided {} chunks but header declared {total_chunks}",
                chunks.len()
            )));
        }
        let manifest = header.reconstruct(chunks, limits)?;
        if manifest.nar_hash != expected_entry.nar_hash
            || manifest.nar_size != expected_entry.nar_size
        {
            return Err(StorePathError::ManifestStale(
                "manifest NAR hash/size does not match closure entry".into(),
            ));
        }
        let trust_outcome =
            trust.verify_manifest_deferred_ca(source.node_id, &manifest, expected_entry)?;
        let static_binding = verify_manifest_ca_static(&manifest)?;
        let pending_ca = match trust_outcome {
            ManifestTrustOutcome::PendingCaContent(binding) => Some(binding),
            ManifestTrustOutcome::Verified => match static_binding {
                Some(binding) if binding.requires_content_proof() => Some(binding),
                _ => None,
            },
        };
        let _ = header;
        Ok(VerifiedManifest {
            manifest,
            pending_ca,
        })
    }
    .await;
    let _ = stream.close().await;
    result
}

/// Validates a complete closure graph + expected digest and returns the
/// canonical digest.
pub fn validate_verified_closure(
    root: &str,
    entries: &[StoreClosureEntry],
    limits: &StorePathLimits,
    expected_digest: Option<ArtifactHash>,
    page_digest: ArtifactHash,
) -> Result<ArtifactHash, StorePathError> {
    let digest = validate_closure(root, entries, limits)?;
    if digest != page_digest {
        return Err(StorePathError::ClosureMismatch(
            "recomputed closure digest does not match signed page digest".into(),
        ));
    }
    if let Some(expected) = expected_digest {
        if digest != expected {
            return Err(StorePathError::ClosureMismatch(format!(
                "closure digest {digest} does not match expected {expected}"
            )));
        }
    }
    // Recompute streaming digest as an additional bounded/accumulating check
    // (guards canonical encoding differences).
    let mut accumulator = ClosureDigestAccumulator::new(root, limits)?;
    for entry in entries {
        accumulator.push_entry(entry)?;
    }
    let streaming = accumulator.finish()?;
    if streaming != digest {
        return Err(StorePathError::ClosureMismatch(
            "streaming closure digest disagrees with complete closure digest".into(),
        ));
    }
    Ok(digest)
}

/// Streaming final local closure verification over the disk-backed spool.
///
/// Memory stays bounded to a constant stream batch plus one decoded spool
/// entry; the full closure is never materialized in memory.
pub(crate) async fn verify_local_closure_spool(
    nix: &dyn StorePathNixPort,
    root: &str,
    spool: &super::plan::ClosureSpool,
    limits: &StorePathLimits,
) -> Result<(), StorePathError> {
    // 1) Exact requisites path set: merge the sorted stream with the spool.
    let mut requisites = nix.query_requisites(root, limits).await?;
    let mut reader = spool.reader()?;
    let mut expected = reader.next_entry()?;
    let mut missing = 0u64;
    let mut extra = 0u64;
    loop {
        let Some(batch) = requisites.next_batch(1024).await? else {
            break;
        };
        for path in batch {
            let mut matched = false;
            while let Some(entry) = expected.as_ref() {
                match entry.path.as_str().cmp(path.as_str()) {
                    std::cmp::Ordering::Equal => {
                        expected = reader.next_entry()?;
                        matched = true;
                        break;
                    }
                    std::cmp::Ordering::Less => {
                        missing = missing.saturating_add(1);
                        expected = reader.next_entry()?;
                    }
                    std::cmp::Ordering::Greater => {
                        extra = extra.saturating_add(1);
                        matched = true;
                        break;
                    }
                }
            }
            if !matched {
                extra = extra.saturating_add(1);
            }
        }
    }
    let _ = requisites.close().await;
    while expected.is_some() {
        missing = missing.saturating_add(1);
        expected = reader.next_entry()?;
    }
    if missing > 0 || extra > 0 {
        return Err(StorePathError::Closure(format!(
            "local requisites closure for {root} does not match expected closure (missing {missing}, extra {extra})"
        )));
    }

    // 2) Local store DB metadata must match each closure entry.
    let mut closure = nix.query_closure(root, limits).await?;
    let mut reader = spool.reader()?;
    let mut expected = reader.next_entry()?;
    let result: Result<(), StorePathError> = async {
        while let Some(batch) = closure.next_batch(1024).await? {
            for actual in batch {
                let Some(entry) = expected.take() else {
                    return Err(StorePathError::Closure(format!(
                        "local closure contains extra path `{}`",
                        actual.path
                    )));
                };
                if actual.path != entry.path {
                    return Err(StorePathError::Closure(format!(
                        "local closure path `{}` does not match expected `{}`",
                        actual.path, entry.path
                    )));
                }
                if actual.nar_hash != entry.nar_hash || actual.nar_size != entry.nar_size {
                    return Err(StorePathError::PathConflict(format!(
                        "local store path `{}` NAR hash/size differs from verified closure entry",
                        actual.path
                    )));
                }
                if actual.references != entry.references
                    || actual.deriver != entry.deriver
                    || actual.ca != entry.ca
                {
                    return Err(StorePathError::PathConflict(format!(
                        "local store path `{}` metadata differs from verified closure entry",
                        actual.path
                    )));
                }
                expected = reader.next_entry()?;
            }
        }
        if expected.take().is_some() {
            let mut count = 1u64;
            while reader.next_entry()?.is_some() {
                count = count.saturating_add(1);
            }
            return Err(StorePathError::Closure(format!(
                "local closure for {root} is missing {count} paths"
            )));
        }
        Ok(())
    }
    .await;
    let _ = closure.close().await;
    result
}

/// Final local closure verification: exact requisites path set via
/// `nix-store --query --requisites`, and metadata (NAR hash/size, references,
/// deriver, CA) via the local store DB stream.
pub async fn verify_local_closure(
    nix: &dyn StorePathNixPort,
    root: &str,
    entries: &[StoreClosureEntry],
    limits: &StorePathLimits,
) -> Result<(), StorePathError> {
    // 1) Exact requisites path set.
    let mut requisites = nix.query_requisites(root, limits).await?;
    let mut index = 0usize;
    let mut missing = 0usize;
    let mut extra = 0usize;
    let result: Result<(), StorePathError> = async {
        while let Some(batch) = requisites.next_batch(1024).await? {
            for path in batch {
                if index >= entries.len() {
                    extra += 1;
                    continue;
                }
                let expected_path = &entries[index].path;
                if path == *expected_path {
                    index += 1;
                } else if expected_path < &path {
                    while index < entries.len() && entries[index].path.as_str() < path.as_str() {
                        missing += 1;
                        index += 1;
                    }
                    if index < entries.len() && entries[index].path == path {
                        index += 1;
                    } else {
                        extra += 1;
                    }
                } else {
                    extra += 1;
                }
            }
        }
        missing += entries.len().saturating_sub(index);
        Ok(())
    }
    .await;
    let _ = requisites.close().await;
    result?;
    if missing > 0 || extra > 0 {
        return Err(StorePathError::Closure(format!(
            "local requisites closure for {root} does not match expected closure (missing {missing}, extra {extra})"
        )));
    }

    // 2) Local store DB metadata must match closure entries.
    let mut closure = nix.query_closure(root, limits).await?;
    let mut index = 0usize;
    let result: Result<(), StorePathError> = async {
        while let Some(batch) = closure.next_batch(1024).await? {
            for actual in batch {
                let Some(expected) = entries.get(index) else {
                    return Err(StorePathError::Closure(format!(
                        "local closure contains extra path `{}`",
                        actual.path
                    )));
                };
                if actual.path != expected.path {
                    return Err(StorePathError::Closure(format!(
                        "local closure path `{}` does not match expected `{}`",
                        actual.path, expected.path
                    )));
                }
                if actual.nar_hash != expected.nar_hash || actual.nar_size != expected.nar_size {
                    return Err(StorePathError::PathConflict(format!(
                        "local store path `{}` NAR hash/size differs from verified closure entry",
                        actual.path
                    )));
                }
                if actual.references != expected.references
                    || actual.deriver != expected.deriver
                    || actual.ca != expected.ca
                {
                    return Err(StorePathError::PathConflict(format!(
                        "local store path `{}` metadata differs from verified closure entry",
                        actual.path
                    )));
                }
                index += 1;
            }
        }
        Ok(())
    }
    .await;
    let _ = closure.close().await;
    result?;
    if index != entries.len() {
        return Err(StorePathError::Closure(format!(
            "local closure for {root} is missing {} paths",
            entries.len().saturating_sub(index)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::artifact::ArtifactHash;
    use nod_domain::store_path::path::NixSha256;

    fn entry(name: &str, refs: &[&str]) -> StoreClosureEntry {
        StoreClosureEntry {
            path: format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}"),
            references: refs
                .iter()
                .map(|item| format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{item}"))
                .collect(),
            deriver: None,
            nar_hash: NixSha256::of_bytes(name.as_bytes()),
            nar_size: 10,
            sigs: Vec::new(),
            ca: None,
            content_addressed: false,
        }
    }

    #[test]
    fn closure_validation_checks_expected_and_page_digest() {
        let base = entry("base", &[]);
        let root = entry("root", &["base"]);
        let entries = vec![base, root];
        let root_path = entries[1].path.clone();
        let limits = StorePathLimits::default();
        let digest = validate_closure(&root_path, &entries, &limits).unwrap();
        validate_verified_closure(&root_path, &entries, &limits, Some(digest), digest).unwrap();
        let other = ArtifactHash::of_bytes(b"other");
        assert_eq!(
            validate_verified_closure(&root_path, &entries, &limits, Some(other), digest)
                .unwrap_err()
                .code(),
            "store.closure.mismatch"
        );
        assert_eq!(
            validate_verified_closure(&root_path, &entries, &limits, None, other)
                .unwrap_err()
                .code(),
            "store.closure.mismatch"
        );
    }
}
