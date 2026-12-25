//! Artifact export, chunked transfer, verification and Nix import use case.
//!
//! The service is transport- and storage-neutral: it composes the local
//! content-addressed cache, workspace, remote data-plane source and Nix store
//! ports. Every chunk and the complete payload are BLAKE3-verified, manifests
//! are signature/trust checked, Nix closures are closure-complete and
//! signed, and operations cancel only at safe points (never mid-import).

use std::collections::BTreeSet;
use std::sync::Arc;

use nod_domain::artifact::{
    artifact_id_for_store_path, ensure_disk_space, manifest_from_chunks, required_import_space,
    validate_artifact_id, validate_nix_store_path, ArtifactCancellation, ArtifactError,
    ArtifactFetchReport, ArtifactHash, ArtifactKind, ArtifactLimits, ArtifactManifest,
    ArtifactProgress, ArtifactProgressCallback, ArtifactPullReport, ArtifactSource,
    ArtifactTrustPolicy, ServedArtifact,
};
use nod_domain::errors::NodError;
use nod_domain::idempotency::{JournalOutcome, JournalState};
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::artifact::{
    ArtifactCachePort, ArtifactSourcePort, ArtifactWorkspacePort, NixStorePort,
};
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
    nix: Arc<dyn NixStorePort>,
    sources: Vec<Arc<dyn ArtifactSourcePort>>,
    journal: Option<Arc<dyn OperationJournalPort>>,
    journal_lock: Arc<Mutex<()>>,
    signer: Option<Arc<NodeKeypair>>,
    trust: ArtifactTrustPolicy,
    limits: ArtifactLimits,
    local_ticket: Option<String>,
}

impl ArtifactService {
    /// Builds a service over the local cache/workspace and Nix store ports.
    pub fn new(
        cache: Arc<dyn ArtifactCachePort>,
        workspace: Arc<dyn ArtifactWorkspacePort>,
        nix: Arc<dyn NixStorePort>,
    ) -> Self {
        Self {
            cache,
            workspace,
            nix,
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

    /// Exports the Nix closure rooted at `root` into the local content-
    /// addressed cache and signs a manifest. When `publish` is set, the
    /// manifest and every chunk are added to the serving allowlist.
    pub async fn export_store_path(
        &self,
        root: &str,
        artifact_id: Option<String>,
        publish: bool,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ServedArtifact, NodError> {
        validate_nix_store_path(root)?;
        let signer = self.signer.as_ref().ok_or_else(|| {
            NodError::artifact(
                "artifact.unavailable.signer",
                "no node identity keypair is configured to sign artifact manifests",
            )
        })?;
        let artifact_id = match artifact_id {
            Some(value) => {
                validate_artifact_id(&value)?;
                value
            }
            None => artifact_id_for_store_path(root)?,
        };
        emit_progress(
            &progress,
            ArtifactProgress {
                phase: "export".into(),
                chunk_index: None,
                chunks_total: 0,
                bytes_done: 0,
                bytes_total: 0,
                message: Some(format!("exporting closure of {root}")),
            },
        );
        let temp = self.workspace.create_temp("export").await?;
        let result: Result<ServedArtifact, NodError> = async {
            let nix = self
                .nix
                .export_closure(root, &temp, &self.limits, progress.clone())
                .await?;
            let chunking = self
                .workspace
                .store_file_chunked(
                    &temp,
                    self.limits.normalized_chunk_bytes(),
                    progress.clone(),
                )
                .await?;
            if chunking.size_bytes > self.limits.max_blob_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "artifact size {} exceeds {} bytes",
                    chunking.size_bytes, self.limits.max_blob_bytes
                ))
                .into());
            }
            let mut manifest = manifest_from_chunks(
                artifact_id.clone(),
                ArtifactKind::nix_store_closure(),
                chunking.content_hash,
                chunking.size_bytes,
                chunking.chunks,
                Some(nix),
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
            if publish {
                self.cache.allow_serving(&manifest_hash).await?;
                for chunk in &manifest.chunks {
                    self.cache.allow_serving(&chunk.hash).await?;
                }
            }
            Ok(ServedArtifact {
                artifact_id: manifest.artifact_id.clone(),
                content_hash: manifest.content_hash,
                manifest_hash,
                nix_store_path: manifest.nix_store_path.clone(),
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
                nix_store_path: manifest.nix_store_path.clone(),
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
                None,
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
                nix_store_path: manifest.nix_store_path.clone(),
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
        let result = self.pull_inner(&request, &journal_key).await;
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

    /// Pulls and validates an artifact's manifest, chunks and (for Nix
    /// closures) its full export stream against the signed NAR metadata,
    /// without importing it into the local store. Returns the verified
    /// manifest.
    pub async fn pull_verified_manifest(
        &self,
        request: ArtifactPullRequest,
    ) -> Result<ArtifactManifest, NodError> {
        request.source.validate()?;
        request.cancellation.check()?;
        let prepared = self.fetch_verified_payload(&request).await?;
        let result = async {
            if prepared.manifest.nix.is_some()
                || prepared.manifest.kind == ArtifactKind::nix_store_closure()
            {
                self.nix
                    .verify_closure_export(
                        &prepared.temp,
                        &prepared.manifest,
                        &self.trust,
                        &self.limits,
                    )
                    .await?;
            }
            Ok(prepared.manifest.clone())
        }
        .await;
        let _ = self.workspace.remove_temp(&prepared.temp).await;
        result
    }

    async fn pull_inner(
        &self,
        request: &ArtifactPullRequest,
        _journal_key: &Option<PullJournalKey>,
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
            let import =
                if manifest.nix.is_some() || manifest.kind == ArtifactKind::nix_store_closure() {
                    self.nix
                        .import_closure(
                            &temp,
                            &manifest,
                            &self.trust,
                            &self.limits,
                            request.progress.clone(),
                        )
                        .await?
                } else {
                    nod_domain::artifact::ArtifactImportReport::default()
                };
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
                nix_store_path: manifest.nix_store_path.clone(),
                closure_paths: manifest.closure_paths(),
                chunks_total,
                chunks_downloaded,
                chunks_deduplicated,
                bytes_downloaded: fetch_report.bytes,
                gc_root: import.gc_root,
                imported_paths: import.imported_paths,
                already_present: import.already_present,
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
        if manifest.nix.is_some() {
            self.trust.verify_nix_metadata(&manifest)?;
        }

        // Disk-space preflight before downloading or importing.
        let required = required_import_space(manifest.size_bytes);
        let available = self.nix.available_bytes().await?;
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
            // Cancellation is only honored before the import critical section;
            // once Nix import starts it runs to completion and reports final state.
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
                "store pull requires a manifest or manifest hash".into(),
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
        let operation_id = format!("store_pull:{key}:{}", digest.to_hex());
        let _guard = self.journal_lock.lock().await;
        let mut loaded = journal.load()?;
        let outcome = loaded
            .begin(&operation_id, key, None, "store.pull", now())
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
                "store pull with idempotency key `{key}` is still in progress"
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
                    "store pull with idempotency key `{key}` previously failed"
                ))
                .into()),
                JournalState::InProgress => Err(ArtifactError::Conflict(format!(
                    "store pull with idempotency key `{key}` is still in progress"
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
            format!("idempotency key `{key}` was already used for a different store pull"),
        )
        .into(),
        other => ArtifactError::Io(other.to_string()).into(),
    }
}

fn emit_progress(progress: &Option<ArtifactProgressCallback>, event: ArtifactProgress) {
    if let Some(callback) = progress {
        callback(event);
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::collections::{BTreeSet, HashMap};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use nod_domain::artifact::{
        ArtifactChunk, ArtifactChunking, ArtifactFetchOutcome, ArtifactFetchReport,
        ArtifactImportReport, ArtifactNixMetadata, ArtifactNixPath, ArtifactProgress,
        ArtifactSource, ArtifactTrustPolicy,
    };
    use nod_domain::idempotency::OperationJournal;
    use nod_domain::identity::NodeId;
    use nod_domain::ports::artifact::{
        ArtifactCachePort, ArtifactSourcePort, ArtifactWorkspacePort, NixStorePort,
    };
    use nod_domain::ports::identity::OperationJournalPort;

    const ROOT: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
    const BASE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-base";
    const NAR_HASH: &str = "sha256-HDfQGvQL4ugGkd48w99EN3ppmvuxfGjwgJZLL9Bx/BM=";

    fn limits() -> ArtifactLimits {
        ArtifactLimits {
            max_chunk_bytes: 8,
            max_parallel_pulls: 2,
            ..Default::default()
        }
    }

    fn metadata() -> ArtifactNixMetadata {
        ArtifactNixMetadata {
            root: ROOT.into(),
            paths: vec![
                ArtifactNixPath {
                    path: BASE.into(),
                    references: Vec::new(),
                    deriver: None,
                    nar_hash: Some(NAR_HASH.into()),
                    nar_size: Some(120),
                    signatures: Vec::new(),
                    content_addressed: true,
                },
                ArtifactNixPath {
                    path: ROOT.into(),
                    references: vec![BASE.into()],
                    deriver: None,
                    nar_hash: Some(NAR_HASH.into()),
                    nar_size: Some(120),
                    signatures: Vec::new(),
                    content_addressed: true,
                },
            ],
        }
    }

    #[derive(Default)]
    struct FakeCache {
        blobs: Mutex<HashMap<ArtifactHash, Vec<u8>>>,
        allowlist: Mutex<BTreeSet<ArtifactHash>>,
        manifests: Mutex<HashMap<String, (ArtifactManifest, ArtifactHash)>>,
        temp_dir: PathBuf,
    }

    impl FakeCache {
        fn new(temp_dir: PathBuf) -> Arc<Self> {
            std::fs::create_dir_all(temp_dir.join("tmp")).unwrap();
            Arc::new(Self {
                temp_dir,
                ..Default::default()
            })
        }

        fn temp_files(&self) -> usize {
            std::fs::read_dir(self.temp_dir.join("tmp"))
                .map(|entries| entries.count())
                .unwrap_or(0)
        }
    }

    #[async_trait::async_trait]
    impl ArtifactCachePort for FakeCache {
        async fn put_bytes(&self, hash: &ArtifactHash, data: &[u8]) -> Result<(), NodError> {
            let actual = ArtifactHash::of_bytes(data);
            if &actual != hash {
                return Err(ArtifactError::HashMismatch {
                    expected: hash.to_hex(),
                    actual: actual.to_hex(),
                }
                .into());
            }
            self.blobs.lock().unwrap().insert(*hash, data.to_vec());
            Ok(())
        }

        async fn get_bytes(
            &self,
            hash: &ArtifactHash,
            max_bytes: u64,
        ) -> Result<Vec<u8>, NodError> {
            let bytes = self
                .blobs
                .lock()
                .unwrap()
                .get(hash)
                .cloned()
                .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
            if bytes.len() as u64 > max_bytes {
                return Err(ArtifactError::LimitExceeded("blob too large".into()).into());
            }
            let actual = ArtifactHash::of_bytes(&bytes);
            if &actual != hash {
                return Err(ArtifactError::HashMismatch {
                    expected: hash.to_hex(),
                    actual: actual.to_hex(),
                }
                .into());
            }
            Ok(bytes)
        }

        async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError> {
            Ok(self.blobs.lock().unwrap().contains_key(hash))
        }

        async fn remove(&self, hash: &ArtifactHash) -> Result<(), NodError> {
            self.blobs.lock().unwrap().remove(hash);
            Ok(())
        }

        async fn list(&self) -> Result<Vec<ArtifactHash>, NodError> {
            Ok(self.blobs.lock().unwrap().keys().copied().collect())
        }

        async fn allow_serving(&self, hash: &ArtifactHash) -> Result<(), NodError> {
            self.allowlist.lock().unwrap().insert(*hash);
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl ArtifactWorkspacePort for FakeCache {
        async fn create_temp(&self, prefix: &str) -> Result<PathBuf, NodError> {
            let path = self
                .temp_dir
                .join("tmp")
                .join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            std::fs::write(&path, b"").unwrap();
            Ok(path)
        }

        async fn remove_temp(&self, path: &Path) -> Result<(), NodError> {
            let _ = std::fs::remove_file(path);
            Ok(())
        }

        async fn store_file_chunked(
            &self,
            path: &Path,
            chunk_size: u64,
            _progress: Option<ArtifactProgressCallback>,
        ) -> Result<ArtifactChunking, NodError> {
            let data = std::fs::read(path).unwrap();
            let content_hash = ArtifactHash::of_bytes(&data);
            let mut chunks = Vec::new();
            let mut offset = 0u64;
            for (index, piece) in data.chunks(chunk_size as usize).enumerate() {
                let hash = ArtifactHash::of_bytes(piece);
                self.put_bytes(&hash, piece).await?;
                chunks.push(ArtifactChunk {
                    index: index as u32,
                    offset,
                    length: piece.len() as u64,
                    hash,
                });
                offset += piece.len() as u64;
            }
            Ok(ArtifactChunking {
                content_hash,
                size_bytes: data.len() as u64,
                chunks,
            })
        }

        async fn assemble_file(
            &self,
            chunks: &[ArtifactChunk],
            destination: &Path,
            _progress: Option<ArtifactProgressCallback>,
        ) -> Result<(u64, ArtifactHash), NodError> {
            let mut out = Vec::new();
            for chunk in chunks {
                let bytes = self.get_bytes(&chunk.hash, chunk.length).await?;
                if bytes.len() as u64 != chunk.length {
                    return Err(ArtifactError::HashMismatch {
                        expected: format!("{} bytes", chunk.length),
                        actual: format!("{} bytes", bytes.len()),
                    }
                    .into());
                }
                out.extend_from_slice(&bytes);
            }
            std::fs::write(destination, &out).unwrap();
            Ok((out.len() as u64, ArtifactHash::of_bytes(&out)))
        }

        async fn index_manifest(
            &self,
            manifest: &ArtifactManifest,
            manifest_hash: &ArtifactHash,
        ) -> Result<(), NodError> {
            self.manifests.lock().unwrap().insert(
                manifest.artifact_id.clone(),
                (manifest.clone(), *manifest_hash),
            );
            Ok(())
        }

        async fn load_manifest(
            &self,
            artifact_id: &str,
        ) -> Result<Option<(ArtifactManifest, ArtifactHash)>, NodError> {
            Ok(self.manifests.lock().unwrap().get(artifact_id).cloned())
        }
    }

    struct FakeNix {
        payload: Vec<u8>,
        metadata: ArtifactNixMetadata,
        available: Mutex<u64>,
        imported: Mutex<Vec<ArtifactManifest>>,
        on_import: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    }

    impl FakeNix {
        fn new(payload: Vec<u8>, metadata: ArtifactNixMetadata) -> Arc<Self> {
            Arc::new(Self {
                payload,
                metadata,
                available: Mutex::new(u64::MAX),
                imported: Mutex::new(Vec::new()),
                on_import: Mutex::new(None),
            })
        }
    }

    #[async_trait::async_trait]
    impl NixStorePort for FakeNix {
        async fn export_closure(
            &self,
            _root: &str,
            destination: &Path,
            _limits: &ArtifactLimits,
            _progress: Option<ArtifactProgressCallback>,
        ) -> Result<ArtifactNixMetadata, NodError> {
            std::fs::write(destination, &self.payload).unwrap();
            Ok(self.metadata.clone())
        }

        async fn import_closure(
            &self,
            payload: &Path,
            manifest: &ArtifactManifest,
            trust: &ArtifactTrustPolicy,
            _limits: &ArtifactLimits,
            _progress: Option<ArtifactProgressCallback>,
        ) -> Result<ArtifactImportReport, NodError> {
            trust.verify_nix_metadata(manifest)?;
            let data = std::fs::read(payload).unwrap();
            assert_eq!(ArtifactHash::of_bytes(&data), manifest.content_hash);
            if let Some(hook) = self.on_import.lock().unwrap().clone() {
                hook();
            }
            self.imported.lock().unwrap().push(manifest.clone());
            Ok(ArtifactImportReport {
                root: manifest.nix_store_path.clone().unwrap_or_default(),
                imported_paths: manifest.closure_paths(),
                gc_root: Some("/tmp/gc-root".into()),
                already_present: false,
            })
        }

        async fn verify_closure_export(
            &self,
            payload: &Path,
            manifest: &ArtifactManifest,
            trust: &ArtifactTrustPolicy,
            _limits: &ArtifactLimits,
        ) -> Result<(), NodError> {
            trust.verify_nix_metadata(manifest)?;
            let data = std::fs::read(payload).unwrap();
            assert_eq!(ArtifactHash::of_bytes(&data), manifest.content_hash);
            Ok(())
        }

        async fn has_store_path(&self, _path: &str) -> Result<bool, NodError> {
            Ok(false)
        }

        async fn verify_closure_complete(
            &self,
            _root: &str,
            _expected_paths: &[String],
        ) -> Result<(), NodError> {
            Ok(())
        }

        async fn available_bytes(&self) -> Result<u64, NodError> {
            Ok(*self.available.lock().unwrap())
        }
    }

    struct FakeSource {
        node_id: NodeId,
        remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>,
        fail_hash: Mutex<Option<ArtifactHash>>,
        fetch_calls: AtomicUsize,
        fetched: Mutex<Vec<ArtifactHash>>,
    }

    impl FakeSource {
        fn new(node_id: NodeId, remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>) -> Arc<Self> {
            Arc::new(Self {
                node_id,
                remote,
                fail_hash: Mutex::new(None),
                fetch_calls: AtomicUsize::new(0),
                fetched: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait::async_trait]
    impl ArtifactSourcePort for FakeSource {
        fn transport(&self) -> &'static str {
            "iroh"
        }

        fn source_node_id(&self, _source: &ArtifactSource) -> Result<Option<NodeId>, NodError> {
            Ok(Some(self.node_id))
        }

        async fn fetch_blob(
            &self,
            _source: &ArtifactSource,
            hash: &ArtifactHash,
            _max_bytes: u64,
            cache: &Arc<dyn ArtifactCachePort>,
        ) -> Result<ArtifactFetchOutcome, NodError> {
            self.fetch_calls.fetch_add(1, Ordering::SeqCst);
            let bytes = self
                .remote
                .lock()
                .unwrap()
                .get(hash)
                .cloned()
                .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
            cache.put_bytes(hash, &bytes).await?;
            self.fetched.lock().unwrap().push(*hash);
            Ok(ArtifactFetchOutcome {
                downloaded: true,
                bytes: bytes.len() as u64,
            })
        }

        async fn fetch_blobs(
            &self,
            _source: &ArtifactSource,
            hashes: &[ArtifactHash],
            _concurrency: usize,
            _max_bytes: u64,
            cache: &Arc<dyn ArtifactCachePort>,
            cancel: &ArtifactCancellation,
            progress: Option<ArtifactProgressCallback>,
        ) -> Result<ArtifactFetchReport, NodError> {
            let mut downloaded = 0u32;
            let mut deduplicated = 0u32;
            let mut bytes = 0u64;
            for hash in hashes {
                cancel.check()?;
                if cache.has(hash).await? {
                    deduplicated += 1;
                    continue;
                }
                self.fetch_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_hash.lock().unwrap().as_ref() == Some(hash) {
                    return Err(NodError::artifact(
                        "artifact.transfer",
                        "simulated transfer failure",
                    ));
                }
                let data = self
                    .remote
                    .lock()
                    .unwrap()
                    .get(hash)
                    .cloned()
                    .ok_or_else(|| ArtifactError::NotFound(hash.to_hex()))?;
                cache.put_bytes(hash, &data).await?;
                self.fetched.lock().unwrap().push(*hash);
                downloaded += 1;
                bytes += data.len() as u64;
                if let Some(callback) = &progress {
                    callback(ArtifactProgress {
                        phase: "fetch".into(),
                        chunk_index: None,
                        chunks_total: hashes.len() as u32,
                        bytes_done: bytes,
                        bytes_total: 0,
                        message: Some(hash.to_hex()),
                    });
                }
            }
            Ok(ArtifactFetchReport {
                downloaded,
                deduplicated,
                bytes,
            })
        }
    }

    #[derive(Default)]
    struct MemoryJournal(Mutex<OperationJournal>);

    impl OperationJournalPort for MemoryJournal {
        fn load(&self) -> Result<OperationJournal, NodError> {
            Ok(self.0.lock().unwrap().clone())
        }

        fn save(&self, journal: &OperationJournal) -> Result<(), NodError> {
            *self.0.lock().unwrap() = journal.clone();
            Ok(())
        }
    }

    struct Fixture {
        _temp: tempfile::TempDir,
        source_key: NodeKeypair,
        source_cache: Arc<FakeCache>,
        source_service: ArtifactService,
        served: ServedArtifact,
        remote: Arc<Mutex<HashMap<ArtifactHash, Vec<u8>>>>,
    }

    async fn fixture() -> Fixture {
        let temp = tempfile::tempdir().unwrap();
        let source_key = NodeKeypair::from_secret_bytes([7; 32]);
        let source_cache = FakeCache::new(temp.path().join("source"));
        let nix = FakeNix::new(b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec(), metadata());
        let source_service = ArtifactService::new(source_cache.clone(), source_cache.clone(), nix)
            .with_signer(Arc::new(source_key.clone()))
            .with_limits(limits());
        let served = source_service
            .export_store_path(ROOT, Some("artifact-1".into()), true, None)
            .await
            .unwrap();
        let remote = Arc::new(Mutex::new(source_cache.blobs.lock().unwrap().clone()));
        Fixture {
            _temp: temp,
            source_key,
            source_cache,
            source_service,
            served,
            remote,
        }
    }

    struct TargetFixture {
        _temp: tempfile::TempDir,
        service: ArtifactService,
        cache: Arc<FakeCache>,
        nix: Arc<FakeNix>,
        source: Arc<FakeSource>,
    }

    async fn target_fixture(fixture: &Fixture, available: u64) -> TargetFixture {
        let temp = tempfile::tempdir().unwrap();
        let cache = FakeCache::new(temp.path().join("target-cache"));
        let nix = FakeNix::new(Vec::new(), metadata());
        *nix.available.lock().unwrap() = available;
        let source = FakeSource::new(fixture.source_key.node_id(), fixture.remote.clone());
        let journal = Arc::new(MemoryJournal::default());
        let service = ArtifactService::new(cache.clone(), cache.clone(), nix.clone())
            .with_source(source.clone())
            .with_journal(journal)
            .with_limits(limits())
            .with_trust(ArtifactTrustPolicy {
                trusted_nodes: vec![fixture.source_key.node_id()],
                trusted_nix_public_keys: Vec::new(),
                require_manifest_signature: true,
                require_nix_signatures: true,
            });
        TargetFixture {
            _temp: temp,
            service,
            cache,
            nix,
            source,
        }
    }

    fn request(fixture: &Fixture, key: Option<&str>) -> ArtifactPullRequest {
        ArtifactPullRequest {
            source: ArtifactSource::new("iroh", "nod-iroh:v1:test").unwrap(),
            manifest: None,
            manifest_hash: Some(fixture.served.manifest_hash),
            idempotency_key: key.map(ToOwned::to_owned),
            cancellation: ArtifactCancellation::new(),
            progress: None,
        }
    }

    /// Builds a self-contained service for operation tests and returns a
    /// pre-exported artifact plus the tempdir that owns its cache.
    pub(crate) async fn operation_service() -> (ArtifactService, ServedArtifact, tempfile::TempDir)
    {
        let temp = tempfile::tempdir().unwrap();
        let key = NodeKeypair::from_secret_bytes([7; 32]);
        let cache = FakeCache::new(temp.path().join("ops"));
        let nix = FakeNix::new(b"0123456789abcdefghijklmnopqrstuvwxyz".to_vec(), metadata());
        let service = ArtifactService::new(cache.clone(), cache, nix)
            .with_signer(Arc::new(key))
            .with_limits(limits());
        let served = service
            .export_store_path(ROOT, Some("artifact-1".into()), true, None)
            .await
            .unwrap();
        (service, served, temp)
    }

    #[tokio::test]
    async fn export_manifest_is_signed_bounded_and_chunked() {
        let fixture = fixture().await;
        let manifest = &fixture.served.manifest;
        manifest.validate_with_limits(&limits()).unwrap();
        manifest.verify_signature().unwrap();
        assert_eq!(manifest.chunks.len(), 5);
        assert!(manifest.chunks.iter().all(|chunk| chunk.length <= 8));
        assert!(fixture
            .source_cache
            .allowlist
            .lock()
            .unwrap()
            .contains(&fixture.served.manifest_hash));
        for chunk in &manifest.chunks {
            assert!(fixture
                .source_cache
                .allowlist
                .lock()
                .unwrap()
                .contains(&chunk.hash));
        }
    }

    #[tokio::test]
    async fn pull_resumes_after_partial_failure_and_replays_idempotently() {
        let fixture = fixture().await;
        let target = target_fixture(&fixture, u64::MAX).await;
        let mut sorted_hashes: Vec<ArtifactHash> = fixture
            .served
            .chunks
            .iter()
            .map(|chunk| chunk.hash)
            .collect();
        sorted_hashes.sort();
        let first = sorted_hashes[0];
        let last = sorted_hashes[1];
        *target.source.fail_hash.lock().unwrap() = Some(last);
        let error = target
            .service
            .pull(request(&fixture, None))
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Artifact { .. }));
        assert!(target.cache.has(&first).await.unwrap());
        assert!(!target.cache.has(&last).await.unwrap());
        assert_eq!(target.cache.temp_files(), 0, "temp payload cleaned up");
        *target.source.fail_hash.lock().unwrap() = None;
        let report = target
            .service
            .pull(request(&fixture, Some("key-1")))
            .await
            .unwrap();
        assert!(report.chunks_deduplicated >= 1);
        assert_eq!(
            report.chunks_downloaded as usize + report.chunks_deduplicated as usize,
            fixture.served.chunks.len()
        );
        assert_eq!(report.imported_paths.len(), 2);
        assert_eq!(report.gc_root.as_deref(), Some("/tmp/gc-root"));
        assert_eq!(target.cache.temp_files(), 0);
        let calls = target.source.fetch_calls.load(Ordering::SeqCst);
        let replay = target
            .service
            .pull(request(&fixture, Some("key-1")))
            .await
            .unwrap();
        assert!(replay.idempotent_replay);
        assert_eq!(target.source.fetch_calls.load(Ordering::SeqCst), calls);
        // Reusing the key for a different request is a conflict.
        let mut other = request(&fixture, Some("key-1"));
        other.manifest_hash = Some(ArtifactHash::of_bytes(b"other"));
        let conflict = target.service.pull(other).await.unwrap_err();
        assert!(matches!(
            conflict,
            NodError::Artifact { ref code, .. } if code == "artifact.conflict"
        ));
    }

    #[tokio::test]
    async fn pull_rejects_untrusted_signature_bad_hash_closure_and_path_traversal() {
        let fixture = fixture().await;
        let target = target_fixture(&fixture, u64::MAX).await;
        // Untrusted serving node.
        let mut untrusted = target.service.clone();
        untrusted = untrusted.with_trust(ArtifactTrustPolicy {
            trusted_nodes: vec![NodeKeypair::from_secret_bytes([9; 32]).node_id()],
            trusted_nix_public_keys: Vec::new(),
            require_manifest_signature: true,
            require_nix_signatures: true,
        });
        let error = untrusted.pull(request(&fixture, None)).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.trust"
        ));
        // Tampered signature.
        let mut tampered = fixture.served.manifest.clone();
        tampered.manifest_signature = None;
        let error = target
            .service
            .pull(ArtifactPullRequest {
                manifest: Some(tampered),
                manifest_hash: None,
                ..request(&fixture, None)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.trust"
        ));
        // Content hash mismatch (re-signed manifest with wrong content hash).
        let mut wrong = fixture.served.manifest.clone();
        wrong.content_hash = ArtifactHash::of_bytes(b"different payload");
        wrong.sign(&fixture.source_key).unwrap();
        let error = target
            .service
            .pull(ArtifactPullRequest {
                manifest: Some(wrong),
                manifest_hash: None,
                ..request(&fixture, None)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.hash_mismatch"
        ));
        assert_eq!(target.cache.temp_files(), 0);
        // Closure incomplete.
        let mut incomplete = fixture.served.manifest.clone();
        incomplete.nix.as_mut().unwrap().paths[1].references =
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing".into()];
        incomplete.sign(&fixture.source_key).unwrap();
        let error = target
            .service
            .pull(ArtifactPullRequest {
                manifest: Some(incomplete),
                manifest_hash: None,
                ..request(&fixture, None)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.closure"
        ));
        // Path traversal.
        let mut traversal = fixture.served.manifest.clone();
        traversal.nix.as_mut().unwrap().paths[0].path = "/nix/store/../../etc/passwd".into();
        let error = target
            .service
            .pull(ArtifactPullRequest {
                manifest: Some(traversal),
                manifest_hash: None,
                ..request(&fixture, None)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.path"
        ));
        // Corrupted cached chunk is rejected and removed.
        let chunk = fixture.served.chunks[0].clone();
        target
            .cache
            .blobs
            .lock()
            .unwrap()
            .insert(chunk.hash, b"corrupt".to_vec());
        let error = target
            .service
            .pull(request(&fixture, None))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.hash_mismatch"
        ));
        assert!(!target.cache.has(&chunk.hash).await.unwrap());
        assert_eq!(target.cache.temp_files(), 0);
    }

    #[tokio::test]
    async fn pull_checks_disk_space_nix_signatures_and_cancellation_safe_points() {
        let fixture = fixture().await;
        // Disk-full preflight fails before any fetch.
        let full = target_fixture(&fixture, 0).await;
        let error = full
            .service
            .pull(request(&fixture, None))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.disk_space"
        ));
        let fetched = full.source.fetched.lock().unwrap().clone();
        assert_eq!(fetched, vec![fixture.served.manifest_hash]);

        // Non-content-addressed path without trusted signature fails trust.
        let mut signed = fixture.served.manifest.clone();
        signed.nix.as_mut().unwrap().paths[0].content_addressed = false;
        signed.sign(&fixture.source_key).unwrap();
        let target = target_fixture(&fixture, u64::MAX).await;
        let error = target
            .service
            .pull(ArtifactPullRequest {
                manifest: Some(signed),
                manifest_hash: None,
                ..request(&fixture, None)
            })
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.trust.nix"
        ));

        // Cancellation before work.
        let cancelled = request(&fixture, None);
        cancelled.cancellation.cancel();
        let error = target.service.pull(cancelled).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.cancelled"
        ));
        assert_eq!(target.source.fetch_calls.load(Ordering::SeqCst), 0);

        // Cancellation requested during fetch stops before import; partial
        // chunks stay cached and temp files are cleaned up.
        let target = target_fixture(&fixture, u64::MAX).await;
        let cancel = ArtifactCancellation::new();
        let cancel_for_progress = cancel.clone();
        let mut req = request(&fixture, None);
        req.cancellation = cancel.clone();
        req.progress = Some(Arc::new(move |event: ArtifactProgress| {
            if event.phase == "fetch" {
                cancel_for_progress.cancel();
            }
        }));
        let error = target.service.pull(req).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Artifact { ref code, .. } if code == "artifact.cancelled"
        ));
        assert!(target.nix.imported.lock().unwrap().is_empty());
        assert_eq!(target.cache.temp_files(), 0);
        let resumed = target.service.pull(request(&fixture, None)).await.unwrap();
        assert!(resumed.chunks_deduplicated >= 1);

        // Cancellation during the import critical section does not interrupt
        // the import; the operation reports its final state.
        let target = target_fixture(&fixture, u64::MAX).await;
        let cancel = ArtifactCancellation::new();
        let cancel_hook = cancel.clone();
        *target.nix.on_import.lock().unwrap() = Some(Arc::new(move || cancel_hook.cancel()));
        let mut req = request(&fixture, None);
        req.cancellation = cancel;
        let report = target.service.pull(req).await.unwrap();
        assert_eq!(report.imported_paths.len(), 2);
    }

    #[tokio::test]
    async fn verified_manifest_pull_verifies_without_importing_or_indexing() {
        let fixture = fixture().await;
        let target = target_fixture(&fixture, u64::MAX).await;
        assert!(!target
            .service
            .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
            .await
            .unwrap());
        let manifest = target
            .service
            .pull_verified_manifest(request(&fixture, None))
            .await
            .unwrap();
        assert_eq!(manifest.content_hash, fixture.served.content_hash);
        assert!(target.nix.imported.lock().unwrap().is_empty());
        assert_eq!(target.cache.temp_files(), 0);
        assert!(!target
            .service
            .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
            .await
            .unwrap());
        let report = target
            .service
            .pull(request(&fixture, Some("verify-then-pull")))
            .await
            .unwrap();
        assert_eq!(report.content_hash, fixture.served.content_hash);
        assert!(target
            .service
            .has_indexed_manifest("artifact-1", &fixture.served.manifest_hash)
            .await
            .unwrap());
        assert_eq!(target.nix.imported.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn cache_serve_requires_explicit_targets_and_allowlists_blobs() {
        let fixture = fixture().await;
        fixture.source_cache.allowlist.lock().unwrap().clear();
        let error = fixture
            .source_service
            .serve_cached(&[], &[])
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.invalid"));
        let (artifacts, hashes) = fixture
            .source_service
            .serve_cached(&["artifact-1".into()], &[])
            .await
            .unwrap();
        assert_eq!(artifacts.len(), 1);
        assert!(hashes.is_empty());
        let allowlist = fixture.source_cache.allowlist.lock().unwrap().clone();
        assert!(allowlist.contains(&fixture.served.manifest_hash));
        for chunk in &fixture.served.chunks {
            assert!(allowlist.contains(&chunk.hash));
        }
        let unknown = ArtifactHash::of_bytes(b"unknown");
        let error = fixture
            .source_service
            .serve_cached(&[], &[unknown])
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Artifact { ref code, .. } if code == "artifact.not_found")
        );
    }
}
