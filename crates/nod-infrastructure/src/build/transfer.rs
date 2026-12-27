//! Shared-state local build artifact/graph store and GC-root lease bridge.
//!
//! Building blocks stored here are content-addressed and verified on read;
//! production Nix transfers can compose this port with the artifact plane and
//! `LocalNixStoreAdapter` for GC-root acquisition/release.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::build::nix_store::LocalNixStoreAdapter;
use nod_application::store_path::StoreDistributionService;
use nod_domain::artifact::ArtifactHash;
use nod_domain::build::descriptor::VerificationMode;
use nod_domain::build::error::BuildError;
use nod_domain::build::model::{
    ArtifactRef, BuildContentRef, BuildGraph, BuildOutputEvidence, CanonicalDigest,
};
use nod_domain::build::plan::BuildTrustPolicy;
use nod_domain::build::scheduler::CachedOutputPresence;
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::{GcRootLease, GcRootLeasePort};
use nod_domain::ports::build::BuildContentTransferPort;
use nod_domain::ports::store_path::StorePathDistributionPort;
use serde::{Deserialize, Serialize};

/// Filesystem content-addressed build graph/artifact transfer adapter.
#[derive(Debug, Clone)]
pub struct LocalBuildArtifactTransfer {
    root: PathBuf,
    store: Option<std::sync::Arc<LocalNixStoreAdapter>>,
    store_distribution: Option<std::sync::Arc<StoreDistributionService>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedOutputRecord {
    root: String,
    closure_digest: String,
    /// Full builder-signed output evidence; trust is derived from its
    /// signature, content binding and the active plan trust policy, never
    /// from the unsigned record fields alone.
    evidence: BuildOutputEvidence,
}

impl LocalBuildArtifactTransfer {
    /// Creates a transfer store rooted at `root` (usually shared build state).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            store: None,
            store_distribution: None,
        }
    }

    /// Attaches a local Nix store adapter for store-path presence and GC-root
    /// lease acquisition/release.
    pub fn with_nix_store(mut self, store: std::sync::Arc<LocalNixStoreAdapter>) -> Self {
        self.store = Some(store);
        self
    }

    /// Attaches the core store distribution service used for store-closure
    /// inputs/outputs/cached presence and external input publication.
    pub fn with_store_distribution(
        mut self,
        service: std::sync::Arc<StoreDistributionService>,
    ) -> Self {
        self.store_distribution = Some(service);
        self
    }

    fn store_distribution(&self) -> Result<std::sync::Arc<StoreDistributionService>, NodError> {
        self.store_distribution.clone().ok_or_else(|| {
            NodError::store_path(
                "store.unavailable",
                "build transfer has no store-path distribution service configured",
            )
        })
    }

    fn verified_dir(&self) -> PathBuf {
        self.root.join("verified")
    }

    fn verified_record_path(&self, root: &str, closure_digest: &str) -> PathBuf {
        let key = ArtifactHash::of_bytes(format!("{root}\0{closure_digest}").as_bytes()).to_hex();
        self.verified_dir().join(format!("{key}.json"))
    }

    async fn write_verified_record(&self, record: &CachedOutputRecord) -> Result<(), NodError> {
        tokio::fs::create_dir_all(self.verified_dir())
            .await
            .map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot prepare verified-output metadata store: {error}"
                )))
            })?;
        let path = self.verified_record_path(&record.root, &record.closure_digest);
        let bytes = serde_json::to_vec(record).map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot serialize verified-output metadata: {error}"
            )))
        })?;
        tokio::fs::write(&path, bytes).await.map_err(|error| {
            NodError::build(BuildError::StateInconsistent(format!(
                "cannot persist verified-output metadata: {error}"
            )))
        })
    }

    async fn read_verified_record(
        &self,
        root: &str,
        closure_digest: &str,
    ) -> Option<CachedOutputRecord> {
        let path = self.verified_record_path(root, closure_digest);
        let bytes = tokio::fs::read(path).await.ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    fn graph_dir(&self) -> PathBuf {
        self.root.join("graphs")
    }

    fn blob_path(&self, hash: &ArtifactHash) -> PathBuf {
        self.blobs_dir().join(hash.to_hex())
    }

    fn graph_path(&self, digest: &str) -> PathBuf {
        let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
        self.graph_dir().join(format!("{hex}.json"))
    }

    /// Stores raw bytes in the content-addressed store and returns its ref.
    pub async fn put_blob(&self, bytes: &[u8]) -> Result<ArtifactRef, NodError> {
        let hash = ArtifactHash::of_bytes(bytes);
        tokio::fs::create_dir_all(self.blobs_dir())
            .await
            .map_err(|error| {
                NodError::build(BuildError::InputUnavailable(format!(
                    "cannot prepare build artifact store: {error}"
                )))
            })?;
        let path = self.blob_path(&hash);
        if !path.exists() {
            let temp = path.with_extension(format!("tmp-{}", std::process::id()));
            tokio::fs::write(&temp, bytes).await.map_err(|error| {
                NodError::build(BuildError::InputUnavailable(format!(
                    "cannot write build artifact: {error}"
                )))
            })?;
            tokio::fs::rename(&temp, &path).await.map_err(|error| {
                NodError::build(BuildError::InputUnavailable(format!(
                    "cannot commit build artifact: {error}"
                )))
            })?;
        }
        Ok(ArtifactRef {
            content_hash: hash,
            size_bytes: bytes.len() as u64,
            artifact_id: None,
            native_locator: None,
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        })
    }

    /// Whether the attached local Nix store already contains `path`.
    pub async fn has_store_path(&self, path: &str) -> Result<bool, NodError> {
        match &self.store {
            Some(store) => store.has_store_path(path).await,
            None => Ok(false),
        }
    }

    /// Reads and verifies a stored blob by content hash.
    pub async fn get_blob(&self, hash: &ArtifactHash) -> Result<Vec<u8>, NodError> {
        let path = self.blob_path(hash);
        let bytes = tokio::fs::read(&path).await.map_err(|_| {
            NodError::build(BuildError::InputUnavailable(format!(
                "build artifact {hash} is not present"
            )))
        })?;
        if &ArtifactHash::of_bytes(&bytes) != hash {
            return Err(NodError::build(BuildError::OutputCorrupt(format!(
                "build artifact {hash} failed content verification"
            ))));
        }
        Ok(bytes)
    }
}

#[async_trait]
impl BuildContentTransferPort for LocalBuildArtifactTransfer {
    async fn available_bytes(&self) -> Result<u64, NodError> {
        match &self.store {
            Some(store) => store.available_bytes().await,
            None => Ok(u64::MAX),
        }
    }

    async fn has_reference(&self, reference: &BuildContentRef) -> Result<bool, NodError> {
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                closure
                    .validate()
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                let service = self.store_distribution()?;
                match service.closure_summary(&closure.root).await {
                    Ok(summary) => Ok(summary.closure_digest == closure.closure_digest),
                    Err(nod_domain::store_path::StorePathError::NotFound(_)) => Ok(false),
                    Err(error) => Err(NodError::store_path(error.code(), error.to_string())),
                }
            }
            BuildContentRef::Artifact(artifact) => {
                if let Some(store) = &self.store {
                    if let Some(locator) = &artifact.native_locator {
                        if store.has_store_path(locator).await? {
                            return Ok(true);
                        }
                    }
                }
                Ok(self.blob_path(&artifact.content_hash).is_file())
            }
        }
    }

    async fn materialize_reference(&self, reference: &BuildContentRef) -> Result<u64, NodError> {
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                let service = self.store_distribution()?;
                let report =
                    nod_domain::ports::store_path::StorePathDistributionPort::materialize_closure(
                        &*service, closure,
                    )
                    .await
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                Ok(report.bytes_downloaded)
            }
            BuildContentRef::Artifact(artifact) => {
                if let Some(store) = &self.store {
                    if let Some(locator) = &artifact.native_locator {
                        if store.has_store_path(locator).await? {
                            return Ok(0);
                        }
                    }
                }
                let bytes = self.get_blob(&artifact.content_hash).await?;
                Ok(bytes.len() as u64)
            }
        }
    }

    async fn verify_reference_digest(
        &self,
        reference: &BuildContentRef,
    ) -> Result<Option<CanonicalDigest>, NodError> {
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                let service = self.store_distribution()?;
                let digest = nod_domain::ports::store_path::StorePathDistributionPort::verify_closure_digest(
                    &*service, closure,
                )
                .await
                .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                Ok(Some(digest))
            }
            BuildContentRef::Artifact(_) => Ok(None),
        }
    }

    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError> {
        evidence.validate()?;
        evidence
            .verify_signature()
            .map_err(|error| NodError::build(BuildError::VerificationFailed(error.to_string())))?;
        match &evidence.reference {
            BuildContentRef::StoreClosure(closure) => {
                closure
                    .validate()
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                let service = self.store_distribution()?;
                let owner = format!(
                    "build-output-{}",
                    &ArtifactHash::of_bytes(
                        format!(
                            "{}\0{}\0{}\0{}",
                            evidence.provenance.step_id,
                            evidence.provenance.graph_digest,
                            evidence.output,
                            evidence
                                .provenance
                                .lease_id
                                .as_ref()
                                .map(|lease| lease.as_str())
                                .unwrap_or("none")
                        )
                        .as_bytes()
                    )
                    .to_hex()[..32]
                );
                let published = service
                    .publish_closure(
                        &closure.root,
                        &owner,
                        Some(service.options().cleanup.published_root_ttl_secs),
                    )
                    .await
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                if published.closure_digest != closure.closure_digest {
                    return Err(NodError::build(BuildError::OutputCorrupt(format!(
                        "published closure digest {} does not match output reference {}",
                        published.closure_digest, closure.closure_digest
                    ))));
                }
                if published.source_node_id != closure.source_node_id {
                    return Err(NodError::build(BuildError::OutputCorrupt(format!(
                        "published closure signer {} does not match output reference {}",
                        published.source_node_id, closure.source_node_id
                    ))));
                }
                let summary = service
                    .closure_summary(&closure.root)
                    .await
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                self.write_verified_record(&CachedOutputRecord {
                    root: closure.root.clone(),
                    closure_digest: closure.closure_digest.to_hex(),
                    evidence: evidence.clone(),
                })
                .await?;
                Ok(summary.total_nar_bytes)
            }
            BuildContentRef::Artifact(artifact) => {
                if let Some(store) = &self.store {
                    if let Some(locator) = &artifact.native_locator {
                        if store.has_store_path(locator).await? {
                            return Ok(artifact.size_bytes);
                        }
                    }
                }
                if !self.blob_path(&artifact.content_hash).is_file() {
                    return Err(NodError::build(BuildError::OutputCorrupt(format!(
                        "output artifact {} for `{}` was not exported",
                        artifact.content_hash, evidence.output
                    ))));
                }
                Ok(artifact.size_bytes)
            }
        }
    }

    async fn release_reference(&self, reference: &BuildContentRef) -> Result<(), NodError> {
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                if let Some(service) = &self.store_distribution {
                    service
                        .unpublish_closure(&closure.root)
                        .await
                        .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                }
                Ok(())
            }
            BuildContentRef::Artifact(_) => Ok(()),
        }
    }

    async fn put_graph(&self, graph: &BuildGraph) -> Result<ArtifactRef, NodError> {
        graph.validate()?;
        let bytes = serde_json::to_vec(graph).map_err(|error| {
            NodError::build(BuildError::GraphInvalid(format!(
                "cannot serialize build graph: {error}"
            )))
        })?;
        tokio::fs::create_dir_all(self.graph_dir())
            .await
            .map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot prepare graph store: {error}"
                )))
            })?;
        let path = self.graph_path(graph.digest.as_str());
        if !path.exists() {
            let temp = path.with_extension(format!("tmp-{}", std::process::id()));
            tokio::fs::write(&temp, &bytes).await.map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot write graph document: {error}"
                )))
            })?;
            tokio::fs::rename(&temp, &path).await.map_err(|error| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "cannot commit graph document: {error}"
                )))
            })?;
        }
        Ok(ArtifactRef {
            content_hash: ArtifactHash::of_bytes(&bytes),
            size_bytes: bytes.len() as u64,
            artifact_id: Some(format!(
                "build-graph-{}",
                graph
                    .digest
                    .as_str()
                    .trim_start_matches("sha256:")
                    .chars()
                    .take(32)
                    .collect::<String>()
            )),
            native_locator: None,
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        })
    }

    async fn prepare_external_input(
        &self,
        locator: &str,
    ) -> Result<Option<BuildContentRef>, NodError> {
        if !locator.starts_with("/nix/store/") {
            return Ok(None);
        }
        let Some(service) = &self.store_distribution else {
            return Ok(None);
        };
        if service.closure_summary(locator).await.is_err() {
            return Ok(None);
        }
        let owner = format!(
            "build-external-input-{}",
            &ArtifactHash::of_bytes(locator.as_bytes()).to_hex()[..32]
        );
        let reference = service
            .publish_closure(
                locator,
                &owner,
                Some(service.options().cleanup.published_root_ttl_secs),
            )
            .await
            .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
        Ok(Some(BuildContentRef::StoreClosure(reference)))
    }

    async fn fetch_graph(
        &self,
        digest: &nod_domain::build::GraphDigest,
        reference: Option<&ArtifactRef>,
    ) -> Result<BuildGraph, NodError> {
        let _ = reference;
        let path = self.graph_path(digest.as_str());
        let bytes = tokio::fs::read(&path).await.map_err(|_| {
            NodError::build(BuildError::InputUnavailable(format!(
                "build graph {digest} is not present"
            )))
        })?;
        let graph: BuildGraph = serde_json::from_slice(&bytes).map_err(|error| {
            NodError::build(BuildError::GraphInvalid(format!(
                "corrupt build graph document: {error}"
            )))
        })?;
        graph.validate()?;
        if &graph.digest != digest {
            return Err(NodError::build(BuildError::GraphInvalid(
                "build graph document digest mismatch".into(),
            )));
        }
        Ok(graph)
    }

    async fn acquire_gc_roots(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError> {
        match &self.store {
            Some(store) => store.acquire_gc_root_lease(lease_id, store_paths).await,
            None => {
                let mut entries = Vec::new();
                for path in store_paths {
                    entries.push(nod_domain::ports::artifact::GcRootLeaseEntry {
                        store_path: path.clone(),
                        root_link: format!("{}#{}", lease_id, path),
                    });
                }
                Ok(GcRootLease {
                    lease_id: lease_id.to_string(),
                    entries,
                })
            }
        }
    }

    async fn release_gc_roots(&self, lease: &GcRootLease) -> Result<(), NodError> {
        match &self.store {
            Some(store) => store.release_gc_root_lease(lease).await,
            None => Ok(()),
        }
    }

    async fn has_gc_roots(&self, lease: &GcRootLease) -> Result<bool, NodError> {
        match &self.store {
            Some(store) => store.has_gc_root_lease(lease).await,
            None => Ok(lease
                .entries
                .iter()
                .all(|entry| !entry.root_link.contains("missing"))),
        }
    }

    async fn cached_outputs(
        &self,
        step: &nod_domain::build::BuildStep,
        verification: VerificationMode,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        self.cached_outputs_internal(step, verification, None).await
    }

    async fn cached_outputs_with_trust(
        &self,
        step: &nod_domain::build::BuildStep,
        verification: VerificationMode,
        trust: &BuildTrustPolicy,
        local_node_id: nod_domain::identity::NodeId,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        self.cached_outputs_internal(step, verification, Some((trust, local_node_id)))
            .await
    }

    fn remote_transfer_available(&self) -> bool {
        false
    }
}

impl LocalBuildArtifactTransfer {
    async fn cached_outputs_internal(
        &self,
        step: &nod_domain::build::BuildStep,
        _verification: VerificationMode,
        trust: Option<(&BuildTrustPolicy, nod_domain::identity::NodeId)>,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        let (Some(service), Some(store)) = (&self.store_distribution, &self.store) else {
            return Ok(Vec::new());
        };
        let payload = match crate::build::nix::parse_nix_action_payload(step) {
            Ok(payload) => payload,
            Err(_) => return Ok(Vec::new()),
        };
        let action_digest = step.action.action_digest().ok();
        let mut presence = Vec::with_capacity(step.outputs.len());
        for spec in &step.outputs {
            let Some(output) = payload
                .outputs
                .iter()
                .find(|output| output.name == spec.name.as_str())
            else {
                continue;
            };
            let owner = format!(
                "build-cache-{}",
                &ArtifactHash::of_bytes(output.path.as_bytes()).to_hex()[..32]
            );
            let reference = match service
                .publish_closure(
                    &output.path,
                    &owner,
                    Some(service.options().cleanup.published_root_ttl_secs),
                )
                .await
            {
                Ok(reference) => reference,
                Err(_) => {
                    presence.push(CachedOutputPresence {
                        output: spec.name.clone(),
                        present: false,
                        canonical_digest: None,
                        reference: None,
                        trusted: false,
                        verification: None,
                    });
                    continue;
                }
            };
            let canonical_digest =
                match crate::build::nix::canonical_nar_digest(store, &output.path).await {
                    Ok(digest) => digest,
                    Err(_) => {
                        presence.push(CachedOutputPresence {
                            output: spec.name.clone(),
                            present: false,
                            canonical_digest: None,
                            reference: None,
                            trusted: false,
                            verification: None,
                        });
                        continue;
                    }
                };
            let record = self
                .read_verified_record(&reference.root, &reference.closure_digest.to_hex())
                .await;
            let (trusted, verification) =
                match record {
                    Some(record)
                        if record.root == reference.root
                            && record.closure_digest == reference.closure_digest.to_hex()
                            && record.evidence.validate().is_ok()
                            && record.evidence.verify_signature().is_ok()
                            && record.evidence.output == spec.name
                            && record.evidence.provenance.step_id == step.id
                            && action_digest.as_ref()
                                == Some(&record.evidence.provenance.action_digest)
                            && record.evidence.canonical_digest == canonical_digest
                            && record.evidence.reference.as_store_closure().is_some_and(
                                |cached| {
                                    cached.root == reference.root
                                        && cached.closure_digest == reference.closure_digest
                                },
                            ) =>
                    {
                        let builder = record.evidence.provenance.builder_node_id;
                        let trust_ok = match trust {
                            None => true,
                            Some((policy, local_node_id)) => {
                                policy.trusted_builder_node_ids.contains(&builder)
                                    || (policy.trust_local && builder == local_node_id)
                            }
                        };
                        if trust_ok {
                            (true, Some(record.evidence.verification))
                        } else {
                            (false, None)
                        }
                    }
                    _ => (false, None),
                };
            presence.push(CachedOutputPresence {
                output: spec.name.clone(),
                present: true,
                canonical_digest: Some(canonical_digest),
                reference: Some(BuildContentRef::StoreClosure(reference)),
                trusted,
                verification,
            });
        }
        Ok(presence)
    }
}

/// Convenience: supported local roots for tests/status.
pub fn distinct_store_paths(paths: &[String]) -> Vec<String> {
    let set: BTreeSet<String> = paths.iter().cloned().collect();
    set.into_iter().collect()
}

/// Root directory helper for tests.
pub fn build_artifacts_root(state_dir: &Path) -> PathBuf {
    state_dir.join("shared").join("build-artifacts")
}
