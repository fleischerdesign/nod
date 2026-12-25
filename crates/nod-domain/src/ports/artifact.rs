//! Transport-neutral artifact/blob, content-addressed cache and Nix store ports.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::artifact::{
    ArtifactCancellation, ArtifactChunk, ArtifactChunking, ArtifactFetchOutcome,
    ArtifactFetchReport, ArtifactHash, ArtifactImportReport, ArtifactLimits, ArtifactManifest,
    ArtifactNixMetadata, ArtifactProgressCallback, ArtifactSource, ArtifactTrustPolicy,
};
use crate::errors::NodError;
use crate::identity::NodeId;

/// Local content-addressed blob cache.
///
/// Implementations store blobs by their BLAKE3 hash, verify hashes on write
/// and read, and deduplicate identical content.
#[async_trait]
pub trait ArtifactCachePort: Send + Sync {
    /// Stores bytes under their BLAKE3 hash.
    async fn put_bytes(&self, hash: &ArtifactHash, data: &[u8]) -> Result<(), NodError>;

    /// Reads a complete blob, rejecting blobs larger than `max_bytes`.
    async fn get_bytes(&self, hash: &ArtifactHash, max_bytes: u64) -> Result<Vec<u8>, NodError>;

    /// Whether a complete blob is present locally.
    async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError>;

    /// Removes a cached blob when supported.
    async fn remove(&self, hash: &ArtifactHash) -> Result<(), NodError>;

    /// Lists locally cached blob hashes.
    async fn list(&self) -> Result<Vec<ArtifactHash>, NodError>;

    /// Marks a blob as explicitly servable to trusted peers (default-deny).
    async fn allow_serving(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        let _ = hash;
        Ok(())
    }
}

/// Local workspace operations used to assemble/import payloads and index
/// manifests without leaking filesystem details into application use cases.
#[async_trait]
pub trait ArtifactWorkspacePort: Send + Sync {
    /// Creates a unique temporary file path for an artifact payload.
    async fn create_temp(&self, prefix: &str) -> Result<PathBuf, NodError>;

    /// Removes a temporary payload file if it exists.
    async fn remove_temp(&self, path: &Path) -> Result<(), NodError>;

    /// Streams a file into bounded chunks, storing each chunk in the cache and
    /// returning the complete payload hash and chunk descriptors.
    async fn store_file_chunked(
        &self,
        path: &Path,
        chunk_size: u64,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactChunking, NodError>;

    /// Reassembles chunks from the cache into `destination`, verifying every
    /// chunk hash and returning `(size_bytes, content_hash)`.
    async fn assemble_file(
        &self,
        chunks: &[ArtifactChunk],
        destination: &Path,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<(u64, ArtifactHash), NodError>;

    /// Persists a manifest index entry (keyed by artifact id) for later cache
    /// serving; the manifest blob itself is stored through the cache port.
    async fn index_manifest(
        &self,
        manifest: &ArtifactManifest,
        manifest_hash: &ArtifactHash,
    ) -> Result<(), NodError>;

    /// Loads a previously indexed manifest by artifact id.
    async fn load_manifest(
        &self,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactManifest, ArtifactHash)>, NodError>;
}

/// Remote artifact data plane (Iroh blobs, optional HTTP cache).
///
/// Implementations fetch content-addressed blobs into the local cache. Iroh
/// implementations use `iroh-blobs` verified streaming and keep partial data
/// for resume; HTTP implementations perform bounded GET requests.
#[async_trait]
pub trait ArtifactSourcePort: Send + Sync {
    /// Transport name handled by this adapter (`iroh` or `http`).
    fn transport(&self) -> &'static str;

    /// Authenticated source node identity, when the transport exposes one.
    fn source_node_id(&self, source: &ArtifactSource) -> Result<Option<NodeId>, NodError> {
        let _ = source;
        Ok(None)
    }

    /// Fetches one blob into the local cache.
    async fn fetch_blob(
        &self,
        source: &ArtifactSource,
        hash: &ArtifactHash,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, NodError>;

    /// Fetches multiple blobs with bounded concurrency, skipping blobs already
    /// complete locally. Implementations must preserve partial data on error
    /// so a later call can resume.
    #[allow(clippy::too_many_arguments)]
    async fn fetch_blobs(
        &self,
        source: &ArtifactSource,
        hashes: &[ArtifactHash],
        concurrency: usize,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
        cancel: &ArtifactCancellation,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, NodError>;
}

/// One GC-root link created for a leased store path.
#[derive(
    Debug, Clone, PartialEq, Eq, schemars::JsonSchema, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GcRootLeaseEntry {
    /// Leased store path.
    pub store_path: String,
    /// GC-root link path created for the store path.
    pub root_link: String,
}

/// Explicit GC-root lease for build campaign inputs/outputs.
#[derive(
    Debug, Clone, PartialEq, Eq, schemars::JsonSchema, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GcRootLease {
    /// Stable lease identifier (bounded token).
    pub lease_id: String,
    /// Root links acquired for the lease.
    pub entries: Vec<GcRootLeaseEntry>,
}

impl GcRootLease {
    /// Validates bounded lease fields.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.lease_id.trim().is_empty()
            || self.lease_id.trim() != self.lease_id
            || self.lease_id.len() > 128
            || self.lease_id.chars().any(char::is_control)
        {
            return Err(NodError::artifact(
                "artifact.gc_root",
                "GC root lease_id must be 1..=128 trimmed characters without control characters",
            ));
        }
        if self.entries.len() > 4096 {
            return Err(NodError::artifact(
                "artifact.gc_root",
                "GC root lease exceeds 4096 entries",
            ));
        }
        for entry in &self.entries {
            crate::artifact::validate_nix_store_path(&entry.store_path)?;
            if entry.root_link.trim().is_empty()
                || entry.root_link.len() > 4096
                || entry.root_link.chars().any(char::is_control)
            {
                return Err(NodError::artifact(
                    "artifact.gc_root",
                    "GC root link path is invalid",
                ));
            }
        }
        Ok(())
    }
}

/// Explicit GC-root lease/release port for build inputs/outputs.
///
/// Keeps verified store outputs alive for the campaign and releases roots on
/// success, failure, cancellation or campaign cleanup.
#[async_trait]
pub trait GcRootLeasePort: Send + Sync {
    /// Acquires GC-root links for `store_paths` under `lease_id`; calling it
    /// again with the same lease/paths is idempotent.
    async fn acquire_gc_root_lease(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError>;

    /// Releases all GC-root links in `lease`; missing links are ignored
    /// (idempotent).
    async fn release_gc_root_lease(&self, lease: &GcRootLease) -> Result<(), NodError>;

    /// Whether every root link in `lease` currently exists.
    async fn has_gc_root_lease(&self, lease: &GcRootLease) -> Result<bool, NodError>;
}

/// Local Nix store export/import adapter.
#[async_trait]
pub trait NixStorePort: Send + Sync {
    /// Exports the complete closure of `root` as a Nix export stream into
    /// `destination` and returns its closure metadata.
    async fn export_closure(
        &self,
        root: &str,
        destination: &Path,
        limits: &ArtifactLimits,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactNixMetadata, NodError>;

    /// Verifies a Nix export stream against `manifest` and the trust policy,
    /// imports it into the local Nix store, verifies closure completeness and
    /// creates a GC root for the closure root.
    async fn import_closure(
        &self,
        payload: &Path,
        manifest: &ArtifactManifest,
        trust: &ArtifactTrustPolicy,
        limits: &ArtifactLimits,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactImportReport, NodError>;

    /// Verifies a Nix export stream against `manifest`, metadata and trust
    /// policy without importing it into the local store. Used by independent
    /// rebuild verification to authenticate remote output bytes even when the
    /// same store path is already materialized locally.
    async fn verify_closure_export(
        &self,
        payload: &Path,
        manifest: &ArtifactManifest,
        trust: &ArtifactTrustPolicy,
        limits: &ArtifactLimits,
    ) -> Result<(), NodError>;

    /// Whether a store path is already present in the local store.
    async fn has_store_path(&self, path: &str) -> Result<bool, NodError>;

    /// Verifies that the store closure rooted at `root` contains exactly the
    /// expected closure paths (or at least every expected path and no missing
    /// reference).
    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), NodError>;

    /// Free bytes available on the store filesystem.
    async fn available_bytes(&self) -> Result<u64, NodError>;
}
