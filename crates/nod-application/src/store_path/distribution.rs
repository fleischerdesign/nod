//! `StorePathDistributionPort` implementation over the core service.

use std::fmt::Write as _;

use async_trait::async_trait;

use nod_domain::artifact::ArtifactHash;
use nod_domain::build::model::CanonicalDigest;
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::store_path::{
    NarChunk, StoreClosureEntry, StoreClosurePullRequest, StoreClosureRef, StoreClosureSummary,
    StorePathCancellation, StorePathChunkRequest, StorePathError, StorePathScope, StorePathSource,
    StorePullReport,
};

use super::StoreDistributionService;

fn root_canonical_digest(entry: &StoreClosureEntry) -> Result<CanonicalDigest, StorePathError> {
    let mut hex = String::with_capacity(64);
    for byte in entry.nar_hash.as_bytes() {
        write!(&mut hex, "{byte:02x}")
            .map_err(|_| StorePathError::Invalid("cannot format NAR digest".into()))?;
    }
    CanonicalDigest::sha256_hex(&hex)
        .map_err(|error| StorePathError::Invalid(format!("invalid NAR digest: {error}")))
}

impl StoreDistributionService {
    async fn verify_remote_closure_reference(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<CanonicalDigest, StorePathError> {
        let source_ticket = reference.source_ticket.as_deref().ok_or_else(|| {
            StorePathError::Invalid(
                "store closure reference has no source ticket for remote verification".into(),
            )
        })?;
        let source = StorePathSource {
            node_id: reference.source_node_id,
            ticket: source_ticket.to_string(),
        };
        source.validate()?;
        let cancellation = StorePathCancellation::new();
        let sources = vec![source.clone()];
        let verified = self
            .fetch_verified_closure(
                &reference.root,
                Some(reference.closure_digest),
                &sources,
                &cancellation,
                &None,
            )
            .await?;
        let root_entry = verified
            .spool
            .entry_for_path(&reference.root)?
            .ok_or_else(|| {
                StorePathError::Closure("verified closure does not contain its root".into())
            })?;
        // Verify every path manifest and chunk stream without importing.
        let source_port = self.ports.source.clone().ok_or_else(|| {
            StorePathError::Unavailable("no store-path source transport is configured".into())
        })?;
        let mut preferred_source = Some(verified.source_node_id);
        let entry_count = verified.spool.count();
        for index in 0..entry_count {
            cancellation.check()?;
            let entry = verified.spool.entry_at(index)?;
            let (verified_manifest, source_node) = self
                .fetch_manifest_with_fallback(
                    &reference.root,
                    reference.closure_digest,
                    &entry,
                    &sources,
                    preferred_source,
                    &cancellation,
                )
                .await?;
            let manifest = verified_manifest.manifest;
            let pending_ca = verified_manifest.pending_ca;
            preferred_source = Some(source_node);
            let manifest_hash = manifest.manifest_hash()?;
            let request = StorePathChunkRequest {
                request_id: self.next_request_id("verify-chunk"),
                scope: StorePathScope::Core,
                store_path: entry.path.clone(),
                manifest_hash,
                chunks: Vec::new(),
            };
            request.validate(&self.options.limits.paths)?;
            let mut stream = source_port.open_chunk_stream(&source, &request).await?;
            let result: Result<(), StorePathError> = async {
                let mut seen = 0u64;
                while let Some(chunk) = stream.next_chunk().await? {
                    cancellation.check()?;
                    if chunk.request_id != request.request_id
                        || chunk.scope != request.scope
                        || chunk.store_path != request.store_path
                        || chunk.manifest_hash != request.manifest_hash
                    {
                        return Err(StorePathError::Chunk(
                            "chunk stream metadata does not match request".into(),
                        ));
                    }
                    let descriptor: &NarChunk = manifest
                        .chunks
                        .get(chunk.chunk_index as usize)
                        .ok_or_else(|| StorePathError::Chunk("chunk index out of range".into()))?;
                    if descriptor.content_hash != chunk.content_hash
                        || descriptor.raw_len != chunk.raw_len
                        || chunk.data.len() as u64 != chunk.raw_len
                        || ArtifactHash::of_bytes(&chunk.data) != chunk.content_hash
                    {
                        return Err(StorePathError::HashMismatch {
                            expected: format!(
                                "{} / {} bytes",
                                descriptor.content_hash, descriptor.raw_len
                            ),
                            actual: format!("{} / {} bytes", chunk.content_hash, chunk.data.len()),
                        });
                    }
                    seen = seen.saturating_add(1);
                }
                if seen != manifest.chunks.len() as u64 {
                    return Err(StorePathError::Chunk(format!(
                        "chunk stream sent {seen} chunks, manifest declares {}",
                        manifest.chunks.len()
                    )));
                }
                let _ = pending_ca;
                Ok(())
            }
            .await;
            let _ = stream.close().await;
            result?;
        }
        root_canonical_digest(&root_entry)
    }
}

#[async_trait]
impl StorePathDistributionPort for StoreDistributionService {
    async fn publish_closure(
        &self,
        root: &str,
        owner: &str,
        ttl_secs: Option<u64>,
    ) -> Result<StoreClosureRef, StorePathError> {
        StoreDistributionService::publish_closure(self, root, owner, ttl_secs).await
    }

    async fn unpublish_closure(&self, root: &str) -> Result<(), StorePathError> {
        StoreDistributionService::unpublish_closure(self, root).await
    }

    async fn pull_closure(
        &self,
        request: StoreClosurePullRequest,
    ) -> Result<StorePullReport, StorePathError> {
        StoreDistributionService::pull_closure(self, request).await
    }

    async fn verify_closure_digest(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<CanonicalDigest, StorePathError> {
        reference.validate()?;
        // A complete local closure that matches the pinned closure digest has
        // identical content and can be verified locally without import. A
        // local path with a different digest is never trusted: fall through to
        // remote streaming verification when a source ticket is present.
        if let Ok(summary) = self.closure_summary(&reference.root).await {
            if summary.closure_digest == reference.closure_digest {
                let metadata = self.ports.nix.query_path_metadata(&reference.root).await?;
                return root_canonical_digest(&metadata.to_closure_entry());
            }
        }
        if reference.source_ticket.is_some() {
            return self.verify_remote_closure_reference(reference).await;
        }
        let summary = self.closure_summary(&reference.root).await?;
        if summary.closure_digest != reference.closure_digest {
            return Err(StorePathError::ClosureMismatch(
                "local closure digest does not match reference".into(),
            ));
        }
        let metadata = self.ports.nix.query_path_metadata(&reference.root).await?;
        root_canonical_digest(&metadata.to_closure_entry())
    }

    async fn materialize_closure(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<StorePullReport, StorePathError> {
        reference.validate()?;
        if let Ok(summary) = self.closure_summary(&reference.root).await {
            if summary.closure_digest == reference.closure_digest {
                return Ok(StorePullReport {
                    root: reference.root.clone(),
                    closure_digest: reference.closure_digest,
                    source_node_id: Some(reference.source_node_id),
                    paths_total: summary.path_count,
                    paths_missing: 0,
                    paths_imported: 0,
                    paths_already_present: summary.path_count,
                    bytes_missing: 0,
                    bytes_downloaded: 0,
                    chunks_downloaded: 0,
                    chunks_reused: 0,
                    gc_root: None,
                    idempotent_replay: false,
                });
            }
        }
        let source_ticket = reference.source_ticket.as_deref().ok_or_else(|| {
            StorePathError::Invalid(
                "store closure reference has no source ticket to materialize".into(),
            )
        })?;
        let source = StorePathSource {
            node_id: reference.source_node_id,
            ticket: source_ticket.to_string(),
        };
        source.validate()?;
        self.pull_closure(StoreClosurePullRequest {
            sources: vec![source],
            root: reference.root.clone(),
            closure_digest: Some(reference.closure_digest),
            idempotency_key: None,
        })
        .await
    }

    async fn closure_summary(&self, root: &str) -> Result<StoreClosureSummary, StorePathError> {
        nod_domain::store_path::validate_nix_store_path(root)?;
        let index = self.local_closure_index(root).await?;
        Ok(StoreClosureSummary {
            root: root.to_string(),
            closure_digest: index.summary.digest,
            path_count: index.summary.path_count,
            total_nar_bytes: index.summary.total_nar_bytes,
        })
    }
}
