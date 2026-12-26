//! Build content transfer over the existing artifact plane and core store-path
//! distribution.
//!
//! Wraps [`LocalBuildArtifactTransfer`] with optional `ArtifactService`
//! transfer for opaque content and graph documents: graphs and external
//! non-store content are exported as signed artifacts and served over Iroh,
//! while native Nix store closures are always transferred by the core store
//! distribution service (delta pull/publish). Store paths never use artifact
//! export/import manifests.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;

use nod_application::artifacts::{ArtifactPullRequest, ArtifactService};
use nod_application::store_path::StoreDistributionService;
use nod_domain::artifact::{ArtifactCancellation, ArtifactHash, ArtifactSource};
use nod_domain::build::descriptor::VerificationMode;
use nod_domain::build::error::BuildError;
use nod_domain::build::model::{
    ArtifactRef, BuildContentRef, BuildGraph, BuildOutputEvidence, CanonicalDigest,
};
use nod_domain::build::scheduler::CachedOutputPresence;
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::GcRootLease;
use nod_domain::ports::build::BuildContentTransferPort;

use crate::build::nix::canonical_nar_digest_from_path_info;
use crate::build::transfer::LocalBuildArtifactTransfer;

/// Build content transfer adapter with artifact-plane remote support for
/// opaque content and store-path distribution for native closures.
pub struct RemoteBuildArtifactTransfer {
    inner: LocalBuildArtifactTransfer,
    artifacts: Option<Arc<ArtifactService>>,
    graphs: tokio::sync::Mutex<BTreeMap<String, ArtifactRef>>,
}

impl RemoteBuildArtifactTransfer {
    /// Wraps a local transfer adapter.
    pub fn new(inner: LocalBuildArtifactTransfer) -> Self {
        Self {
            inner,
            artifacts: None,
            graphs: tokio::sync::Mutex::new(BTreeMap::new()),
        }
    }

    /// Attaches the local artifact service used for opaque remote transfer
    /// (graph documents and non-store content only).
    pub fn with_artifacts(mut self, artifacts: Arc<ArtifactService>) -> Self {
        self.artifacts = Some(artifacts);
        self
    }

    /// Attaches the core store-path distribution service used for native Nix
    /// closure transfer.
    pub fn with_store_distribution(mut self, service: Arc<StoreDistributionService>) -> Self {
        self.inner = self.inner.with_store_distribution(service);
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
            return Err(NodError::artifact(
                "artifact.unavailable",
                "remote artifact transfer requires [artifacts] enabled",
            ));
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

    async fn verify_artifact_reference_digest(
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
}

#[async_trait]
impl BuildContentTransferPort for RemoteBuildArtifactTransfer {
    async fn available_bytes(&self) -> Result<u64, NodError> {
        self.inner.available_bytes().await
    }

    async fn has_reference(&self, reference: &BuildContentRef) -> Result<bool, NodError> {
        match reference {
            BuildContentRef::StoreClosure(_) => self.inner.has_reference(reference).await,
            BuildContentRef::Artifact(artifact) => {
                if self.artifacts.is_some()
                    && artifact.manifest_hash.is_some()
                    && artifact.source_ticket.is_some()
                    && !self.locally_indexed_remote(artifact).await?
                {
                    return Ok(false);
                }
                self.inner.has_reference(reference).await
            }
        }
    }

    async fn materialize_reference(&self, reference: &BuildContentRef) -> Result<u64, NodError> {
        match reference {
            BuildContentRef::StoreClosure(_) => self.inner.materialize_reference(reference).await,
            BuildContentRef::Artifact(artifact) => {
                if artifact.manifest_hash.is_some() && artifact.source_ticket.is_some() {
                    if self.locally_indexed_remote(artifact).await?
                        && self.inner.has_reference(reference).await?
                    {
                        return self.inner.materialize_reference(reference).await;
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
                self.inner.materialize_reference(reference).await
            }
        }
    }

    async fn verify_reference_digest(
        &self,
        reference: &BuildContentRef,
    ) -> Result<Option<CanonicalDigest>, NodError> {
        match reference {
            BuildContentRef::StoreClosure(_) => self.inner.verify_reference_digest(reference).await,
            BuildContentRef::Artifact(artifact) => {
                self.verify_artifact_reference_digest(artifact).await
            }
        }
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

    async fn prepare_external_input(
        &self,
        locator: &str,
    ) -> Result<Option<BuildContentRef>, NodError> {
        if locator.starts_with("/nix/store/") {
            return self.inner.prepare_external_input(locator).await;
        }
        Ok(None)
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
        let Some(service) = &self.artifacts else {
            return Err(NodError::artifact(
                "artifact.unavailable",
                "cross-node build graph transfer requires [artifacts] enabled",
            ));
        };
        let bytes_pulled = self.pull_reference(reference).await?;
        let _ = bytes_pulled;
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

    async fn cached_outputs(
        &self,
        step: &nod_domain::build::BuildStep,
        verification: VerificationMode,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        self.inner.cached_outputs(step, verification).await
    }
}
