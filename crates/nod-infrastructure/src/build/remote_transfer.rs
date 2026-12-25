//! Build artifact transfer over the existing artifact plane.
//!
//! Wraps [`LocalBuildArtifactTransfer`] with optional `ArtifactService`
//! transfer: graph documents and external inputs are exported as signed
//! artifacts and served over Iroh, while builder outputs and input artifacts
//! are pulled into the local Nix store through `ArtifactService::pull`.
//! Nothing is served implicitly: every artifact must be published/allowlisted
//! and pinned by manifest hash + content hash.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;

use nod_application::artifacts::{ArtifactPullRequest, ArtifactService};
use nod_domain::artifact::{
    validate_artifact_id, validate_nix_store_path, ArtifactCancellation, ArtifactHash,
    ArtifactSource,
};
use nod_domain::build::error::BuildError;
use nod_domain::build::model::{ArtifactRef, BuildGraph, BuildOutputEvidence, CanonicalDigest};
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::GcRootLease;
use nod_domain::ports::build::BuildArtifactTransferPort;

use crate::build::nix::canonical_nar_digest_from_path_info;
use crate::build::transfer::LocalBuildArtifactTransfer;

/// Build artifact transfer adapter with artifact-plane remote support.
pub struct RemoteBuildArtifactTransfer {
    inner: LocalBuildArtifactTransfer,
    artifacts: Option<Arc<ArtifactService>>,
    graphs: tokio::sync::Mutex<BTreeMap<String, ArtifactRef>>,
    inputs: tokio::sync::Mutex<BTreeMap<String, ArtifactRef>>,
}

impl RemoteBuildArtifactTransfer {
    /// Wraps a local transfer adapter.
    pub fn new(inner: LocalBuildArtifactTransfer) -> Self {
        Self {
            inner,
            artifacts: None,
            graphs: tokio::sync::Mutex::new(BTreeMap::new()),
            inputs: tokio::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Attaches the local artifact service used for remote transfer.
    pub fn with_artifacts(mut self, artifacts: Arc<ArtifactService>) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    /// Local transfer adapter.
    pub fn local(&self) -> &LocalBuildArtifactTransfer {
        &self.inner
    }

    fn manifest_hash(reference: &ArtifactRef) -> Result<Option<ArtifactHash>, NodError> {
        match &reference.manifest_hash {
            Some(value) => Ok(Some(ArtifactHash::parse_hex(value).map_err(|error| {
                NodError::build(BuildError::InputUntrusted(format!(
                    "artifact manifest hash is invalid: {error}"
                )))
            })?)),
            None => Ok(None),
        }
    }

    async fn locally_indexed_remote(&self, reference: &ArtifactRef) -> Result<bool, NodError> {
        let Some(service) = &self.artifacts else {
            return Ok(false);
        };
        if reference.manifest_hash.is_none() || reference.source_ticket.is_none() {
            return Ok(false);
        }
        let Some(manifest_hash) = Self::manifest_hash(reference)? else {
            return Ok(false);
        };
        let Some(artifact_id) = reference.artifact_id.as_deref() else {
            return Ok(false);
        };
        service
            .has_indexed_manifest(artifact_id, &manifest_hash)
            .await
    }

    async fn pull_reference(&self, reference: &ArtifactRef) -> Result<u64, NodError> {
        let Some(service) = &self.artifacts else {
            return Err(NodError::build(BuildError::InputUnavailable(
                "remote artifact transfer is not configured with an artifact service".into(),
            )));
        };
        let Some(manifest_hash) = Self::manifest_hash(reference)? else {
            return Err(NodError::build(BuildError::InputUnavailable(
                "artifact reference has no manifest hash for remote transfer".into(),
            )));
        };
        let Some(ticket) = reference.source_ticket.as_deref() else {
            return Err(NodError::build(BuildError::InputUnavailable(
                "artifact reference has no source ticket for remote transfer".into(),
            )));
        };
        let source = ArtifactSource::new("iroh", ticket)
            .map_err(|error| NodError::build(BuildError::InputUntrusted(error.to_string())))?;
        let report = service
            .pull(ArtifactPullRequest {
                source,
                manifest: None,
                manifest_hash: Some(manifest_hash),
                idempotency_key: None,
                cancellation: ArtifactCancellation::new(),
                progress: None,
            })
            .await
            .map_err(|error| {
                NodError::build(BuildError::InputUnavailable(format!(
                    "cannot pull build artifact {}: {error}",
                    reference.content_hash
                )))
            })?;
        if report.content_hash != reference.content_hash {
            return Err(NodError::build(BuildError::InputUntrusted(format!(
                "pulled artifact content hash {} does not match expected {}",
                report.content_hash, reference.content_hash
            ))));
        }
        Ok(report.bytes_downloaded)
    }
}

fn input_artifact_id(locator: &str) -> Result<String, NodError> {
    validate_nix_store_path(locator)?;
    let rest = locator.strip_prefix("/nix/store/").unwrap_or(locator);
    let mut sanitized = String::from("build-input-");
    for character in rest.chars() {
        let mapped = if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            character
        } else {
            '_'
        };
        if sanitized.len() >= 120 {
            break;
        }
        sanitized.push(mapped);
    }
    validate_artifact_id(&sanitized)?;
    Ok(sanitized)
}

#[async_trait]
impl BuildArtifactTransferPort for RemoteBuildArtifactTransfer {
    async fn available_bytes(&self) -> Result<u64, NodError> {
        self.inner.available_bytes().await
    }

    async fn has_artifact(&self, artifact: &ArtifactRef) -> Result<bool, NodError> {
        if self.artifacts.is_some()
            && artifact.manifest_hash.is_some()
            && artifact.source_ticket.is_some()
            && !self.locally_indexed_remote(artifact).await?
        {
            return Ok(false);
        }
        self.inner.has_artifact(artifact).await
    }

    async fn fetch_input(&self, artifact: &ArtifactRef) -> Result<u64, NodError> {
        if artifact.manifest_hash.is_some() && artifact.source_ticket.is_some() {
            if self.locally_indexed_remote(artifact).await?
                && self.inner.has_artifact(artifact).await?
            {
                return self.inner.fetch_input(artifact).await;
            }
            let bytes = self.pull_reference(artifact).await?;
            if let Some(locator) = &artifact.native_locator {
                if !self.inner.has_store_path(locator).await? {
                    return Err(NodError::build(BuildError::InputUnavailable(format!(
                        "input artifact {} did not materialize `{locator}` in the local store",
                        artifact.content_hash
                    ))));
                }
            }
            return Ok(bytes);
        }
        if self.inner.has_artifact(artifact).await? {
            return self.inner.fetch_input(artifact).await;
        }
        self.inner.fetch_input(artifact).await
    }

    async fn verify_artifact_digest(
        &self,
        artifact: &ArtifactRef,
    ) -> Result<Option<CanonicalDigest>, NodError> {
        let Some(manifest_hash) = Self::manifest_hash(artifact)? else {
            return Ok(None);
        };
        let Some(ticket) = artifact.source_ticket.as_deref() else {
            return Ok(None);
        };
        let Some(locator) = artifact.native_locator.as_deref() else {
            return Ok(None);
        };
        let Some(service) = &self.artifacts else {
            return Ok(None);
        };
        let source = ArtifactSource::new("iroh", ticket)
            .map_err(|error| NodError::build(BuildError::InputUntrusted(error.to_string())))?;
        let manifest = service
            .pull_verified_manifest(ArtifactPullRequest {
                source,
                manifest: None,
                manifest_hash: Some(manifest_hash),
                idempotency_key: None,
                cancellation: ArtifactCancellation::new(),
                progress: None,
            })
            .await
            .map_err(|error| {
                NodError::build(BuildError::VerificationFailed(format!(
                    "cannot verify artifact {}: {error}",
                    artifact.content_hash
                )))
            })?;
        let manifest_bytes = manifest.canonical_bytes().map_err(|error| {
            NodError::build(BuildError::VerificationFailed(format!(
                "cannot canonicalize verified artifact manifest: {error}"
            )))
        })?;
        if ArtifactHash::of_bytes(&manifest_bytes) != manifest_hash {
            return Err(NodError::build(BuildError::VerificationFailed(
                "verified artifact manifest hash does not match reference".into(),
            )));
        }
        if manifest.content_hash != artifact.content_hash {
            return Err(NodError::build(BuildError::VerificationFailed(format!(
                "artifact {} content hash does not match verified payload {}",
                artifact.content_hash, manifest.content_hash
            ))));
        }
        if let Some(expected_id) = &artifact.artifact_id {
            if &manifest.artifact_id != expected_id {
                return Err(NodError::build(BuildError::VerificationFailed(
                    "verified artifact id does not match reference".into(),
                )));
            }
        }
        let nix = manifest.nix.as_ref().ok_or_else(|| {
            NodError::build(BuildError::VerificationFailed(
                "verified artifact has no Nix closure metadata".into(),
            ))
        })?;
        if nix.root != locator {
            return Err(NodError::build(BuildError::VerificationFailed(format!(
                "verified artifact root `{}` does not match expected `{locator}`",
                nix.root
            ))));
        }
        let entry = nix.path(locator).ok_or_else(|| {
            NodError::build(BuildError::VerificationFailed(format!(
                "verified artifact manifest is missing root `{locator}`"
            )))
        })?;
        let nar_hash = entry.nar_hash.as_deref().ok_or_else(|| {
            NodError::build(BuildError::VerificationFailed(format!(
                "verified artifact root `{locator}` has no NAR hash"
            )))
        })?;
        let digest = canonical_nar_digest_from_path_info(nar_hash)?;
        Ok(Some(digest))
    }

    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError> {
        self.inner.publish_output(evidence).await
    }

    async fn put_graph(&self, graph: &BuildGraph) -> Result<ArtifactRef, NodError> {
        let mut reference = self.inner.put_graph(graph).await?;
        let Some(service) = &self.artifacts else {
            return Ok(reference);
        };
        {
            let cached = self.graphs.lock().await;
            if let Some(existing) = cached.get(graph.digest.as_str()) {
                return Ok(existing.clone());
            }
        }
        let artifact_id = reference.artifact_id.clone().ok_or_else(|| {
            NodError::build(BuildError::GraphInvalid(
                "graph artifact reference has no artifact id".into(),
            ))
        })?;
        let bytes = serde_json::to_vec(graph).map_err(|error| {
            NodError::build(BuildError::GraphInvalid(format!(
                "cannot serialize build graph: {error}"
            )))
        })?;
        let served = service.export_bytes(artifact_id, &bytes).await?;
        if served.content_hash != reference.content_hash {
            return Err(NodError::build(BuildError::StateInconsistent(
                "graph artifact content hash does not match stored graph bytes".into(),
            )));
        }
        reference.artifact_id = Some(served.artifact_id);
        reference.manifest_hash = Some(served.manifest_hash.to_hex());
        reference.source_ticket = service.local_ticket().map(ToOwned::to_owned);
        self.graphs
            .lock()
            .await
            .insert(graph.digest.as_str().to_string(), reference.clone());
        Ok(reference)
    }

    async fn prepare_external_input(&self, locator: &str) -> Result<Option<ArtifactRef>, NodError> {
        let Some(service) = &self.artifacts else {
            return Ok(None);
        };
        if !locator.starts_with("/nix/store/") {
            return Ok(None);
        }
        if let Some(cached) = self.inputs.lock().await.get(locator) {
            return Ok(Some(cached.clone()));
        }
        if !self.inner.has_store_path(locator).await? {
            return Ok(None);
        }
        let artifact_id = input_artifact_id(locator)?;
        let served = service
            .export_store_path(locator, Some(artifact_id), true, None)
            .await?;
        let reference = ArtifactRef {
            content_hash: served.content_hash,
            size_bytes: served.size_bytes,
            artifact_id: Some(served.artifact_id),
            native_locator: Some(locator.to_string()),
            manifest_hash: Some(served.manifest_hash.to_hex()),
            source_ticket: service.local_ticket().map(ToOwned::to_owned),
            signatures: Vec::new(),
        };
        reference.validate().map_err(NodError::from)?;
        self.inputs
            .lock()
            .await
            .insert(locator.to_string(), reference.clone());
        Ok(Some(reference))
    }

    async fn fetch_graph(
        &self,
        digest: &nod_domain::build::GraphDigest,
        reference: Option<&ArtifactRef>,
    ) -> Result<BuildGraph, NodError> {
        if let Ok(graph) = self.inner.fetch_graph(digest, reference).await {
            return Ok(graph);
        }
        let Some(reference) = reference else {
            return self.inner.fetch_graph(digest, None).await;
        };
        if reference.manifest_hash.is_none() || reference.source_ticket.is_none() {
            return self.inner.fetch_graph(digest, Some(reference)).await;
        }
        let bytes_pulled = self.pull_reference(reference).await?;
        let _ = bytes_pulled;
        let Some(service) = &self.artifacts else {
            return self.inner.fetch_graph(digest, Some(reference)).await;
        };
        let artifact_id = reference.artifact_id.as_deref().ok_or_else(|| {
            NodError::build(BuildError::InputUntrusted(
                "graph artifact reference has no artifact id".into(),
            ))
        })?;
        let manifest_hash = Self::manifest_hash(reference)?;
        let bytes = service
            .read_artifact_bytes(artifact_id, manifest_hash.as_ref())
            .await?;
        if ArtifactHash::of_bytes(&bytes) != reference.content_hash {
            return Err(NodError::build(BuildError::InputUntrusted(
                "build graph bytes do not match artifact content hash".into(),
            )));
        }
        let graph: BuildGraph = serde_json::from_slice(&bytes).map_err(|error| {
            NodError::build(BuildError::GraphInvalid(format!(
                "corrupt build graph document: {error}"
            )))
        })?;
        graph.validate().map_err(NodError::from)?;
        if &graph.digest != digest {
            return Err(NodError::build(BuildError::GraphInvalid(
                "build graph document digest mismatch".into(),
            )));
        }
        let _ = self.inner.put_graph(&graph).await?;
        Ok(graph)
    }

    async fn acquire_gc_roots(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError> {
        self.inner.acquire_gc_roots(lease_id, store_paths).await
    }

    async fn release_gc_roots(&self, lease: &GcRootLease) -> Result<(), NodError> {
        self.inner.release_gc_roots(lease).await
    }

    async fn has_gc_roots(&self, lease: &GcRootLease) -> Result<bool, NodError> {
        self.inner.has_gc_roots(lease).await
    }
}
