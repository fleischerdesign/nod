//! `StorePathDistributionPort` implementation over the core service.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use nod_domain::artifact::ArtifactHash;
use nod_domain::build::model::CanonicalDigest;
use nod_domain::identity::NodeId;
use nod_domain::ports::store_path::StorePathDistributionPort;
use nod_domain::store_path::{
    NixSha256, StoreClosureEntry, StoreClosurePullRequest, StoreClosureRef, StoreClosureSummary,
    StorePathCancellation, StorePathChunkRequest, StorePathError, StorePathScope, StorePathSource,
    StorePullReport,
};

use super::StoreDistributionService;

struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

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
        let sources = vec![source];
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
        if self.ports.source.is_none() {
            return Err(StorePathError::Unavailable(
                "no store-path source transport is configured".into(),
            ));
        }
        let path_timeout =
            Duration::from_secs(self.options.limits.transfer.path_timeout_secs.max(1));
        let mut preferred_source = Some(verified.source_node_id);
        let entry_count = verified.spool.count();
        for index in 0..entry_count {
            cancellation.check()?;
            let entry = verified.spool.entry_at(index)?;
            let source_node = tokio::time::timeout(
                path_timeout,
                self.verify_remote_entry(
                    &reference.root,
                    reference.closure_digest,
                    &entry,
                    &sources,
                    preferred_source,
                    &cancellation,
                ),
            )
            .await
            .map_err(|_| {
                StorePathError::Timeout(format!(
                    "remote verification timed out for `{}`",
                    entry.path
                ))
            })??;
            preferred_source = Some(source_node);
        }
        root_canonical_digest(&root_entry)
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_remote_entry(
        &self,
        root: &str,
        closure_digest: ArtifactHash,
        entry: &StoreClosureEntry,
        sources: &[StorePathSource],
        preferred_source: Option<NodeId>,
        cancellation: &StorePathCancellation,
    ) -> Result<NodeId, StorePathError> {
        let source_port = self.ports.source.clone().ok_or_else(|| {
            StorePathError::Unavailable("no store-path source transport is configured".into())
        })?;
        let (verified_manifest, source_node) = self
            .fetch_manifest_with_fallback(
                root,
                closure_digest,
                entry,
                sources,
                preferred_source,
                cancellation,
            )
            .await?;
        let manifest = verified_manifest.manifest;
        let pending_ca = verified_manifest.pending_ca;
        let selected_source = sources
            .iter()
            .find(|source| source.node_id == source_node)
            .cloned()
            .ok_or_else(|| {
                StorePathError::TrustNode(format!(
                    "selected manifest source {source_node} is not an allowed source"
                ))
            })?;
        let manifest_hash = manifest.manifest_hash()?;
        let request = StorePathChunkRequest {
            request_id: self.next_request_id("verify-chunk"),
            scope: StorePathScope::Core,
            store_path: entry.path.clone(),
            manifest_hash,
            chunks: Vec::new(),
        };
        request.validate(&self.options.limits.paths)?;
        if manifest.chunks.len() > u32::MAX as usize {
            return Err(StorePathError::Limit(
                "manifest chunk count exceeds addressable chunk index space".into(),
            ));
        }
        self.preflight_disk(0, manifest.nar_size).await?;
        let temp = self.ports.staging.create_temp_path("verify-nar").await?;
        let mut guard = TempFileGuard::new(temp.clone());
        let mut stream = match source_port
            .open_chunk_stream(&selected_source, &request)
            .await
        {
            Ok(stream) => stream,
            Err(error) => {
                let _ = self.ports.staging.remove_temp_path(&temp).await;
                guard.disarm();
                return Err(error);
            }
        };
        let result: Result<(), StorePathError> = async {
            let (actual_hash, actual_size) = {
                let mut file = File::create(&temp).map_err(|error| {
                    StorePathError::Io(format!("cannot create verification NAR temp: {error}"))
                })?;
                let mut hasher = Sha256::new();
                let mut total_size = 0u64;
                let mut expected_index = 0u32;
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
                    if chunk.chunk_index as usize >= manifest.chunks.len() {
                        return Err(StorePathError::Chunk(format!(
                            "chunk index {} is out of manifest range {}",
                            chunk.chunk_index,
                            manifest.chunks.len()
                        )));
                    }
                    if chunk.chunk_index != expected_index {
                        return Err(StorePathError::Chunk(format!(
                            "chunk index {} is duplicated, missing or out of order (expected {expected_index})",
                            chunk.chunk_index
                        )));
                    }
                    let descriptor = &manifest.chunks[expected_index as usize];
                    chunk.validate_descriptor(
                        descriptor,
                        expected_index,
                        &self.options.limits.paths,
                    )?;
                    total_size = total_size
                        .checked_add(chunk.raw_len)
                        .ok_or_else(|| StorePathError::Limit("NAR size overflow".into()))?;
                    if total_size > manifest.nar_size {
                        return Err(StorePathError::HashMismatch {
                            expected: format!("{} bytes", manifest.nar_size),
                            actual: format!("at least {total_size} bytes"),
                        });
                    }
                    hasher.update(&chunk.data);
                    file.write_all(&chunk.data).map_err(|error| {
                        StorePathError::Io(format!("cannot write verification NAR temp: {error}"))
                    })?;
                    expected_index = expected_index.checked_add(1).ok_or_else(|| {
                        StorePathError::Limit("chunk index overflow".into())
                    })?;
                }
                if expected_index as usize != manifest.chunks.len() {
                    return Err(StorePathError::Chunk(format!(
                        "chunk stream sent {expected_index} chunks, manifest declares {}",
                        manifest.chunks.len()
                    )));
                }
                file.flush().map_err(|error| {
                    StorePathError::Io(format!("cannot flush verification NAR temp: {error}"))
                })?;
                let digest = hasher.finalize();
                let mut bytes = [0u8; 32];
                bytes.copy_from_slice(&digest);
                (NixSha256::from_bytes(bytes), total_size)
            };
            if actual_size != manifest.nar_size || actual_hash != manifest.nar_hash {
                return Err(StorePathError::HashMismatch {
                    expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
                    actual: format!("{actual_hash} / {actual_size} bytes"),
                });
            }
            if actual_size != entry.nar_size || actual_hash != entry.nar_hash {
                return Err(StorePathError::HashMismatch {
                    expected: format!("{} / {} bytes", entry.nar_hash, entry.nar_size),
                    actual: format!("{actual_hash} / {actual_size} bytes"),
                });
            }
            self.ports
                .nix
                .validate_nar_file(&temp, &self.options.limits.paths)
                .await?;
            if let Some(binding) = pending_ca {
                let content_digest = self
                    .ports
                    .nix
                    .flat_nar_content_digest(&temp, &self.options.limits.paths)
                    .await?
                    .ok_or_else(|| {
                        StorePathError::Invalid(
                            "flat/text content-addressed path NAR root must be a regular file"
                                .into(),
                        )
                    })?;
                self.options
                    .trust
                    .verify_pending_ca_content(binding, content_digest)?;
            }
            Ok(())
        }
        .await;
        let _ = stream.close().await;
        let cleanup = self.ports.staging.remove_temp_path(&temp).await;
        guard.disarm();
        result?;
        cleanup?;
        Ok(source_node)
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

    fn publication_ttl_secs(&self) -> u64 {
        self.options().cleanup.published_root_ttl_secs
    }
}
