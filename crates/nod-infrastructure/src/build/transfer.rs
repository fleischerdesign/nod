//! Shared-state local build artifact/graph store and GC-root lease bridge.
//!
//! Building blocks stored here are content-addressed and verified on read;
//! production Nix transfers can compose this port with the artifact plane and
//! `LocalNixStoreAdapter` for GC-root acquisition/release.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use async_trait::async_trait;

use crate::artifacts::nix::LocalNixStoreAdapter;
use nod_domain::artifact::ArtifactHash;
use nod_domain::build::error::BuildError;
use nod_domain::build::model::{ArtifactRef, BuildGraph, BuildOutputEvidence};
use nod_domain::errors::NodError;
use nod_domain::ports::artifact::{GcRootLease, GcRootLeasePort, NixStorePort};
use nod_domain::ports::build::BuildArtifactTransferPort;

/// Filesystem content-addressed build graph/artifact transfer adapter.
#[derive(Debug, Clone)]
pub struct LocalBuildArtifactTransfer {
    root: PathBuf,
    store: Option<std::sync::Arc<LocalNixStoreAdapter>>,
}

impl LocalBuildArtifactTransfer {
    /// Creates a transfer store rooted at `root` (usually shared build state).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            store: None,
        }
    }

    /// Attaches a local Nix store adapter for store-path presence and GC-root
    /// lease acquisition/release.
    pub fn with_nix_store(mut self, store: std::sync::Arc<LocalNixStoreAdapter>) -> Self {
        self.store = Some(store);
        self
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
impl BuildArtifactTransferPort for LocalBuildArtifactTransfer {
    async fn available_bytes(&self) -> Result<u64, NodError> {
        match &self.store {
            Some(store) => store.available_bytes().await,
            None => Ok(u64::MAX),
        }
    }

    async fn has_artifact(&self, artifact: &ArtifactRef) -> Result<bool, NodError> {
        if let Some(store) = &self.store {
            if let Some(locator) = &artifact.native_locator {
                if store.has_store_path(locator).await? {
                    return Ok(true);
                }
            }
        }
        Ok(self.blob_path(&artifact.content_hash).is_file())
    }

    async fn fetch_input(&self, artifact: &ArtifactRef) -> Result<u64, NodError> {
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

    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError> {
        evidence.validate()?;
        if let Some(store) = &self.store {
            if let Some(locator) = &evidence.artifact.native_locator {
                if store.has_store_path(locator).await? {
                    return Ok(evidence.artifact.size_bytes);
                }
            }
        }
        if !self.blob_path(&evidence.artifact.content_hash).is_file() {
            return Err(NodError::build(BuildError::OutputCorrupt(format!(
                "output artifact {} for `{}` was not exported",
                evidence.artifact.content_hash, evidence.output
            ))));
        }
        Ok(evidence.artifact.size_bytes)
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
