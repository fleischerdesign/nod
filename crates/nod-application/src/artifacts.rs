//! Generic opaque artifact export, chunked transfer, verification and cache use
//! case.
//!
//! The service is transport- and storage-neutral: it composes the local
//! content-addressed cache, workspace and remote data-plane source ports.
//! Every chunk and the complete payload are BLAKE3-verified, signed manifests
//! are trust checked, and operations cancel only at safe points.

use std::collections::BTreeSet;
use std::sync::Arc;

use nod_domain::artifact::{
    ensure_disk_space, manifest_from_chunks, required_import_space, validate_artifact_id,
    ArtifactCancellation, ArtifactError, ArtifactFetchReport, ArtifactHash, ArtifactKind,
    ArtifactLimits, ArtifactManifest, ArtifactProgressCallback, ArtifactPullReport, ArtifactSource,
    ArtifactTrustPolicy, ServedArtifact,
};
use nod_domain::errors::NodError;
use nod_domain::idempotency::{JournalOutcome, JournalState};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort, ArtifactWorkspacePort};
use nod_domain::ports::identity::OperationJournalPort;
use nod_domain::time::now;
use tokio::sync::Mutex;

/// Request for one artifact pull.
#[derive(Clone)]
pub struct ArtifactPullRequest {
    /// Remote source descriptor.
    pub source: ArtifactSource,
    /// Inline signed manifest, when the caller already has it.
    pub manifest: Option<ArtifactManifest>,
    /// Hash of the canonical manifest blob to fetch from the source.
    pub manifest_hash: Option<ArtifactHash>,
    /// Optional idempotency key.
    pub idempotency_key: Option<String>,
    /// Cooperative cancellation token.
    pub cancellation: ArtifactCancellation,
    /// Optional progress callback.
    pub progress: Option<ArtifactProgressCallback>,
}

impl std::fmt::Debug for ArtifactPullRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactPullRequest")
            .field("source", &self.source)
            .field("manifest_hash", &self.manifest_hash)
            .field("has_inline_manifest", &self.manifest.is_some())
            .field("idempotency_key", &self.idempotency_key)
            .finish()
    }
}

struct PreparedArtifactPull {
    manifest: ArtifactManifest,
    manifest_bytes: Vec<u8>,
    manifest_hash: ArtifactHash,
    fetch_report: ArtifactFetchReport,
    temp: std::path::PathBuf,
}

/// Artifact use-case service.
#[derive(Clone)]
pub struct ArtifactService {
    cache: Arc<dyn ArtifactCachePort>,
    workspace: Arc<dyn ArtifactWorkspacePort>,
    sources: Vec<Arc<dyn ArtifactSourcePort>>,
    journal: Option<Arc<dyn OperationJournalPort>>,
    journal_lock: Arc<Mutex<()>>,
    signer: Option<Arc<NodeKeypair>>,
    trust: ArtifactTrustPolicy,
    limits: ArtifactLimits,
    local_ticket: Option<String>,
}

impl ArtifactService {
    /// Builds a service over the local cache/workspace ports.
    pub fn new(
        cache: Arc<dyn ArtifactCachePort>,
        workspace: Arc<dyn ArtifactWorkspacePort>,
    ) -> Self {
        Self {
            cache,
            workspace,
            sources: Vec::new(),
            journal: None,
            journal_lock: Arc::new(Mutex::new(())),
            signer: None,
            trust: ArtifactTrustPolicy::default(),
            limits: ArtifactLimits::default(),
            local_ticket: None,
        }
    }

    /// Registers a remote source adapter.
    pub fn with_source(mut self, source: Arc<dyn ArtifactSourcePort>) -> Self {
        self.sources.push(source);
        self
    }

    /// Binds a persisted operation journal for pull idempotency.
    pub fn with_journal(mut self, journal: Arc<dyn OperationJournalPort>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Binds the node keypair used to sign exported manifests.
    pub fn with_signer(mut self, signer: Arc<NodeKeypair>) -> Self {
        self.signer = Some(signer);
        self
    }

    /// Sets the trust policy used on pulls.
    pub fn with_trust(mut self, trust: ArtifactTrustPolicy) -> Self {
        self.trust = trust;
        self
    }

    /// Sets artifact bounds.
    pub fn with_limits(mut self, limits: ArtifactLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Records the local Iroh endpoint ticket for operator output.
    pub fn with_local_ticket(mut self, ticket: impl Into<String>) -> Self {
        self.local_ticket = Some(ticket.into());
        self
    }

    /// The local endpoint ticket, when an Iroh endpoint is attached.
    pub fn local_ticket(&self) -> Option<&str> {
        self.local_ticket.as_deref()
    }

    /// Effective artifact limits.
    pub fn limits(&self) -> &ArtifactLimits {
        &self.limits
    }

    /// Marks already cached artifacts/blobs as explicitly servable.
    pub async fn serve_cached(
        &self,
        artifact_ids: &[String],
        hashes: &[ArtifactHash],
    ) -> Result<(Vec<ServedArtifact>, Vec<ArtifactHash>), NodError> {
        if artifact_ids.is_empty() && hashes.is_empty() {
            return Err(ArtifactError::InvalidInput(
                "cache serving requires explicit artifact ids or blob hashes".into(),
            )
            .into());
        }
        let mut served_artifacts = Vec::new();
        for artifact_id in artifact_ids {
            validate_artifact_id(artifact_id)?;
            let Some((manifest, manifest_hash)) = self.workspace.load_manifest(artifact_id).await?
            else {
                return Err(ArtifactError::NotFound(artifact_id.clone()).into());
            };
            manifest.validate_with_limits(&self.limits)?;
            if !self.cache.has(&manifest_hash).await? {
                return Err(
                    ArtifactError::NotFound(format!("manifest blob {manifest_hash}")).into(),
                );
            }
            for chunk in &manifest.chunks {
                if !self.cache.has(&chunk.hash).await? {
                    return Err(ArtifactError::NotFound(format!(
                        "chunk {} of artifact {artifact_id}",
                        chunk.hash
                    ))
                    .into());
                }
            }
            self.cache.allow_serving(&manifest_hash).await?;
            for chunk in &manifest.chunks {
                self.cache.allow_serving(&chunk.hash).await?;
            }
            served_artifacts.push(ServedArtifact {
                artifact_id: manifest.artifact_id.clone(),
                content_hash: manifest.content_hash,
                manifest_hash,
                size_bytes: manifest.size_bytes,
                chunks: manifest.chunks.clone(),
                serving_node_id: manifest.serving_node_id,
                manifest,
            });
        }
        let mut served_hashes = Vec::new();
        for hash in hashes {
            if !self.cache.has(hash).await? {
                return Err(ArtifactError::NotFound(hash.to_string()).into());
            }
            self.cache.allow_serving(hash).await?;
            if !served_hashes.contains(hash) {
                served_hashes.push(*hash);
            }
        }
        Ok((served_artifacts, served_hashes))
    }

    /// Exports arbitrary content-addressed bytes (for example a build graph
    /// document) as a signed generic artifact and exposes it for serving.
    pub async fn export_bytes(
        &self,
        artifact_id: impl Into<String>,
        bytes: &[u8],
    ) -> Result<ServedArtifact, NodError> {
        let artifact_id = artifact_id.into();
        validate_artifact_id(&artifact_id)?;
        let signer = self.signer.as_ref().ok_or_else(|| {
            NodError::artifact(
                "artifact.unavailable.signer",
                "no node identity keypair is configured to sign artifact manifests",
            )
        })?;
        let temp = self.workspace.create_temp("bytes").await?;
        let result: Result<ServedArtifact, NodError> = async {
            std::fs::write(&temp, bytes).map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!("cannot stage artifact bytes: {error}"),
                )
            })?;
            let chunking = self
                .workspace
                .store_file_chunked(&temp, self.limits.normalized_chunk_bytes(), None)
                .await?;
            let mut manifest = manifest_from_chunks(
                artifact_id.clone(),
                ArtifactKind::generic(),
                chunking.content_hash,
                chunking.size_bytes,
                chunking.chunks,
                signer.node_id(),
            );
            manifest.validate_with_limits(&self.limits)?;
            manifest.sign(signer)?;
            let manifest_bytes = manifest.canonical_bytes()?;
            let manifest_hash = ArtifactHash::of_bytes(&manifest_bytes);
            self.cache
                .put_bytes(&manifest_hash, &manifest_bytes)
                .await?;
            self.workspace
                .index_manifest(&manifest, &manifest_hash)
                .await?;
            self.cache.allow_serving(&manifest_hash).await?;
            for chunk in &manifest.chunks {
                self.cache.allow_serving(&chunk.hash).await?;
            }
            Ok(ServedArtifact {
                artifact_id: manifest.artifact_id.clone(),
                content_hash: manifest.content_hash,
                manifest_hash,
                size_bytes: manifest.size_bytes,
                chunks: manifest.chunks.clone(),
                serving_node_id: manifest.serving_node_id,
                manifest,
            })
        }
        .await;
        let _ = self.workspace.remove_temp(&temp).await;
        result
    }

    /// Reads and verifies a locally indexed generic artifact's payload bytes.
    pub async fn read_artifact_bytes(
        &self,
        artifact_id: &str,
        expected_manifest_hash: Option<&ArtifactHash>,
    ) -> Result<Vec<u8>, NodError> {
        let Some((manifest, manifest_hash)) = self.workspace.load_manifest(artifact_id).await?
        else {
            return Err(ArtifactError::NotFound(artifact_id.to_string()).into());
        };
        manifest.validate_with_limits(&self.limits)?;
        if let Some(expected) = expected_manifest_hash {
            if expected != &manifest_hash {
                return Err(ArtifactError::HashMismatch {
                    expected: expected.to_hex(),
                    actual: manifest_hash.to_hex(),
                }
                .into());
            }
        }
        self.trust.verify_manifest(&manifest)?;
        let temp = self.workspace.create_temp("read").await?;
        let result = async {
            let (size, content_hash) = self
                .workspace
                .assemble_file(&manifest.chunks, &temp, None)
                .await?;
            if size != manifest.size_bytes || content_hash != manifest.content_hash {
                return Err(NodError::from(ArtifactError::HashMismatch {
                    expected: manifest.content_hash.to_hex(),
                    actual: content_hash.to_hex(),
                }));
            }
            std::fs::read(&temp).map_err(|error| {
                NodError::artifact(
                    "artifact.io",
                    format!("cannot read artifact bytes: {error}"),
                )
            })
        }
        .await;
        let _ = self.workspace.remove_temp(&temp).await;
        result
    }

    /// Pulls, verifies and imports one artifact from `request.source`.
    pub async fn pull(&self, request: ArtifactPullRequest) -> Result<ArtifactPullReport, NodError> {
        request.source.validate()?;
        let journal_key = match self.begin_pull(&request).await? {
            PullBegin::Replay(report) => return Ok(report),
            PullBegin::Proceed(key) => key,
        };
        let result = self.pull_inner(&request).await;
        self.finish_pull(&journal_key, &result).await;
        result
    }

    /// Whether the local artifact index currently contains `manifest_hash`
    /// for `artifact_id`.
    pub async fn has_indexed_manifest(
        &self,
        artifact_id: &str,
        manifest_hash: &ArtifactHash,
    ) -> Result<bool, NodError> {
        let Some((_, actual)) = self.workspace.load_manifest(artifact_id).await? else {
            return Ok(false);
        };
        Ok(&actual == manifest_hash)
    }

    /// Pulls and validates an artifact's manifest and chunks without indexing
    /// the artifact locally, and returns the verified manifest.
    pub async fn pull_verified_manifest(
        &self,
        request: ArtifactPullRequest,
    ) -> Result<ArtifactManifest, NodError> {
        request.source.validate()?;
        request.cancellation.check()?;
        let prepared = self.fetch_verified_payload(&request).await?;
        let result = Ok(prepared.manifest.clone());
        let _ = self.workspace.remove_temp(&prepared.temp).await;
        result
    }

    async fn pull_inner(
        &self,
        request: &ArtifactPullRequest,
    ) -> Result<ArtifactPullReport, NodError> {
        request.cancellation.check()?;
        let PreparedArtifactPull {
            manifest,
            manifest_bytes,
            manifest_hash,
            fetch_report,
            temp,
        } = self.fetch_verified_payload(request).await?;
        let result: Result<ArtifactPullReport, NodError> = async {
            self.cache
                .put_bytes(&manifest_hash, &manifest_bytes)
                .await?;
            self.workspace
                .index_manifest(&manifest, &manifest_hash)
                .await?;
            let chunks_total = manifest.chunks.len() as u32;
            let chunks_downloaded = fetch_report.downloaded;
            let chunks_deduplicated = chunks_total.saturating_sub(chunks_downloaded);
            Ok(ArtifactPullReport {
                artifact_id: manifest.artifact_id.clone(),
                content_hash: manifest.content_hash,
                manifest_hash,
                size_bytes: manifest.size_bytes,
                chunks_total,
                chunks_downloaded,
                chunks_deduplicated,
                bytes_downloaded: fetch_report.bytes,
                idempotent_replay: false,
            })
        }
        .await;
        let _ = self.workspace.remove_temp(&temp).await;
        result
    }

    async fn fetch_verified_payload(
        &self,
        request: &ArtifactPullRequest,
    ) -> Result<PreparedArtifactPull, NodError> {
        request.cancellation.check()?;
        let source_port = self
            .sources
            .iter()
            .find(|source| source.transport() == request.source.transport)
            .cloned()
            .ok_or_else(|| {
                ArtifactError::Unavailable(format!(
                    "no artifact source adapter for transport `{}`",
                    request.source.transport
                ))
            })?;
        let source_node = source_port.source_node_id(&request.source)?;

        let (manifest, manifest_bytes, manifest_hash) =
            self.resolve_manifest(request, source_port.as_ref()).await?;
        manifest.validate_with_limits(&self.limits)?;
        if let Some(node_id) = source_node {
            if node_id != manifest.serving_node_id {
                return Err(ArtifactError::SignatureInvalid(format!(
                    "source node {node_id} does not match manifest serving node {}",
                    manifest.serving_node_id
                ))
                .into());
            }
        }
        self.trust.verify_manifest(&manifest)?;

        // Disk-space preflight before downloading or importing.
        let required = required_import_space(manifest.size_bytes);
        let available = self.workspace.available_bytes().await?;
        ensure_disk_space(required, available)?;

        // Determine which chunks are missing; complete chunks are reused.
        let mut missing = BTreeSet::new();
        for chunk in &manifest.chunks {
            request.cancellation.check()?;
            if !self.cache.has(&chunk.hash).await? {
                missing.insert(chunk.hash);
            }
        }
        let missing_hashes: Vec<ArtifactHash> = missing.iter().copied().collect();
        let fetch_report = if missing_hashes.is_empty() {
            ArtifactFetchReport::default()
        } else {
            let progress = request.progress.clone();
            source_port
                .fetch_blobs(
                    &request.source,
                    &missing_hashes,
                    self.limits.max_parallel_pulls.max(1),
                    self.limits.normalized_chunk_bytes(),
                    &self.cache,
                    &request.cancellation,
                    progress,
                )
                .await?
        };
        request.cancellation.check()?;

        // Verify every chunk hash and length explicitly after transfer.
        for chunk in &manifest.chunks {
            let bytes = match self
                .cache
                .get_bytes(&chunk.hash, self.limits.normalized_chunk_bytes())
                .await
            {
                Ok(bytes) => bytes,
                Err(error) => {
                    if is_hash_mismatch(&error) {
                        let _ = self.cache.remove(&chunk.hash).await;
                    }
                    return Err(error);
                }
            };
            if bytes.len() as u64 != chunk.length {
                let _ = self.cache.remove(&chunk.hash).await;
                return Err(ArtifactError::HashMismatch {
                    expected: format!("{} bytes", chunk.length),
                    actual: format!("{} bytes", bytes.len()),
                }
                .into());
            }
            let actual = ArtifactHash::of_bytes(&bytes);
            if actual != chunk.hash {
                let _ = self.cache.remove(&chunk.hash).await;
                return Err(ArtifactError::HashMismatch {
                    expected: chunk.hash.to_hex(),
                    actual: actual.to_hex(),
                }
                .into());
            }
        }

        let temp = self.workspace.create_temp("import").await?;
        let result: Result<PreparedArtifactPull, NodError> = async {
            let (size, content_hash) = self
                .workspace
                .assemble_file(&manifest.chunks, &temp, request.progress.clone())
                .await?;
            if size != manifest.size_bytes || content_hash != manifest.content_hash {
                return Err(ArtifactError::HashMismatch {
                    expected: manifest.content_hash.to_hex(),
                    actual: content_hash.to_hex(),
                }
                .into());
            }
            request.cancellation.check()?;
            Ok(PreparedArtifactPull {
                manifest,
                manifest_bytes,
                manifest_hash,
                fetch_report,
                temp: temp.clone(),
            })
        }
        .await;
        if result.is_err() {
            let _ = self.workspace.remove_temp(&temp).await;
        }
        result
    }

    async fn resolve_manifest(
        &self,
        request: &ArtifactPullRequest,
        source_port: &dyn ArtifactSourcePort,
    ) -> Result<(ArtifactManifest, Vec<u8>, ArtifactHash), NodError> {
        if let Some(manifest) = &request.manifest {
            manifest.validate_with_limits(&self.limits)?;
            let bytes = manifest.canonical_bytes()?;
            let hash = ArtifactHash::of_bytes(&bytes);
            if let Some(expected) = &request.manifest_hash {
                if expected != &hash {
                    return Err(ArtifactError::HashMismatch {
                        expected: expected.to_hex(),
                        actual: hash.to_hex(),
                    }
                    .into());
                }
            }
            self.cache.put_bytes(&hash, &bytes).await?;
            return Ok((manifest.clone(), bytes, hash));
        }
        let Some(manifest_hash) = request.manifest_hash else {
            return Err(ArtifactError::InvalidInput(
                "artifact pull requires a manifest or manifest hash".into(),
            )
            .into());
        };
        source_port
            .fetch_blob(
                &request.source,
                &manifest_hash,
                self.limits.max_manifest_bytes as u64,
                &self.cache,
            )
            .await?;
        let bytes = self
            .cache
            .get_bytes(&manifest_hash, self.limits.max_manifest_bytes as u64)
            .await?;
        let actual = ArtifactHash::of_bytes(&bytes);
        if actual != manifest_hash {
            return Err(ArtifactError::HashMismatch {
                expected: manifest_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        let manifest = ArtifactManifest::parse_canonical(&bytes, self.limits.max_manifest_bytes)?;
        manifest.validate_with_limits(&self.limits)?;
        Ok((manifest, bytes, manifest_hash))
    }

    async fn begin_pull(&self, request: &ArtifactPullRequest) -> Result<PullBegin, NodError> {
        let Some(key) = request.idempotency_key.as_deref() else {
            return Ok(PullBegin::Proceed(None));
        };
        let Some(journal) = &self.journal else {
            return Ok(PullBegin::Proceed(None));
        };
        let digest = self.pull_request_digest(request)?;
        let operation_id = format!("artifact_pull:{key}:{}", digest.to_hex());
        let _guard = self.journal_lock.lock().await;
        let mut loaded = journal.load()?;
        let outcome = loaded
            .begin(&operation_id, key, None, "artifact.pull", now())
            .map_err(journal_error)?;
        match outcome {
            JournalOutcome::Accepted(_) => {
                journal.save(&loaded)?;
                Ok(PullBegin::Proceed(Some(PullJournalKey {
                    operation_id,
                    key: key.to_string(),
                })))
            }
            JournalOutcome::InProgress(_) => Err(ArtifactError::Conflict(format!(
                "artifact pull with idempotency key `{key}` is still in progress"
            ))
            .into()),
            JournalOutcome::Duplicate(record) => match record.state {
                JournalState::Completed => {
                    let Some(value) = record.result else {
                        return Err(ArtifactError::Conflict(
                            "completed idempotent pull has no recorded result".into(),
                        )
                        .into());
                    };
                    let mut report: ArtifactPullReport =
                        serde_json::from_value(value).map_err(|error| {
                            ArtifactError::Io(format!(
                                "cannot decode recorded pull result: {error}"
                            ))
                        })?;
                    report.idempotent_replay = true;
                    Ok(PullBegin::Replay(report))
                }
                JournalState::Cancelled => Err(ArtifactError::Cancelled.into()),
                JournalState::Failed => Err(ArtifactError::Conflict(format!(
                    "artifact pull with idempotency key `{key}` previously failed"
                ))
                .into()),
                JournalState::InProgress => Err(ArtifactError::Conflict(format!(
                    "artifact pull with idempotency key `{key}` is still in progress"
                ))
                .into()),
            },
        }
    }

    async fn finish_pull(
        &self,
        key: &Option<PullJournalKey>,
        result: &Result<ArtifactPullReport, NodError>,
    ) {
        let (Some(key), Some(journal)) = (key, &self.journal) else {
            return;
        };
        let _guard = self.journal_lock.lock().await;
        let Ok(mut loaded) = journal.load() else {
            return;
        };
        let now_ts = now();
        let update = match result {
            Ok(report) => match serde_json::to_value(report) {
                Ok(value) => loaded
                    .complete(&key.operation_id, value, now_ts)
                    .map(|_| ()),
                Err(error) => Err(nod_domain::idempotency::JournalError::InvalidInput(
                    error.to_string(),
                )),
            },
            Err(error) => {
                let is_cancel = matches!(error, NodError::Artifact { code, .. } if code == "artifact.cancelled");
                let payload = serde_json::json!({
                    "code": artifact_error_code(error),
                    "message": error.to_string(),
                });
                if is_cancel {
                    loaded
                        .cancel(&key.operation_id, payload, now_ts)
                        .map(|_| ())
                } else {
                    loaded.fail(&key.operation_id, payload, now_ts).map(|_| ())
                }
            }
        };
        if update.is_ok() {
            let _ = journal.save(&loaded);
        }
    }

    fn pull_request_digest(&self, request: &ArtifactPullRequest) -> Result<ArtifactHash, NodError> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(request.source.transport.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(request.source.address.as_bytes());
        bytes.push(0);
        if let Some(manifest) = &request.manifest {
            bytes.extend_from_slice(&manifest.canonical_bytes()?);
        } else if let Some(hash) = &request.manifest_hash {
            bytes.extend_from_slice(hash.as_bytes());
        }
        Ok(ArtifactHash::of_bytes(&bytes))
    }
}

enum PullBegin {
    Proceed(Option<PullJournalKey>),
    Replay(ArtifactPullReport),
}

struct PullJournalKey {
    operation_id: String,
    #[allow(dead_code)]
    key: String,
}

fn is_hash_mismatch(error: &NodError) -> bool {
    matches!(
        error,
        NodError::Artifact { code, .. } if code == "artifact.hash_mismatch"
    )
}

fn artifact_error_code(error: &NodError) -> &'static str {
    match error {
        NodError::Artifact { code, .. } => match code.as_str() {
            "artifact.cancelled" => "artifact.cancelled",
            _ => "artifact.failed",
        },
        _ => "artifact.failed",
    }
}

fn journal_error(error: nod_domain::idempotency::JournalError) -> NodError {
    match error {
        nod_domain::idempotency::JournalError::IdempotencyConflict(key) => ArtifactError::Conflict(
            format!("idempotency key `{key}` was already used for a different artifact pull"),
        )
        .into(),
        other => ArtifactError::Io(other.to_string()).into(),
    }
}

#[cfg(test)]
mod tests;
