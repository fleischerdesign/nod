//! Domain ports for core store-path distribution.
//!
//! Application orchestration depends only on these traits; Nix CLI, filesystem
//! staging/state/locks, Iroh `store-path-v1` transport and serving adapters
//! live in the infrastructure layer.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;

use crate::artifact::ArtifactHash;
use crate::identity::NodeId;
use crate::store_path::closure::{StoreClosureEntry, StoreClosurePage, StoreClosurePageRequest};
use crate::store_path::error::StorePathError;
use crate::store_path::limits::{StorePathLimits, StoreTransferLimits};
use crate::store_path::manifest::{
    StorePathManifest, StorePathManifestChunkPage, StorePathManifestHeader, StorePathMetadata,
};
use crate::store_path::request::{
    ExportedNar, PublishedRoot, StoreClosurePullRequest, StoreClosureSummary, StorePathChunkData,
    StorePathChunkRequest, StorePathGcLease, StorePathImportOutcome, StorePathLockKind,
    StorePathManifestRequest, StorePathStageChunkNeed, StorePathStageLease, StorePathStageRelease,
    StorePathStageStats, StorePathValidity, StorePullReport,
};
use crate::store_path::StoreClosureRef;

/// Streaming sorted closure metadata reader (bounded batches).
#[async_trait]
pub trait StoreClosureStream: Send {
    /// Returns the next batch of entries sorted by path, or `None` at end.
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<StoreClosureEntry>>, StorePathError>;

    /// Releases temporary files/resources held by the stream.
    async fn close(&mut self) -> Result<(), StorePathError>;
}

/// Streaming sorted path string reader (used for requisites verification).
#[async_trait]
pub trait StorePathListStream: Send {
    /// Returns the next batch of sorted paths, or `None` at end.
    async fn next_batch(
        &mut self,
        max_entries: usize,
    ) -> Result<Option<Vec<String>>, StorePathError>;

    /// Releases temporary files/resources held by the stream.
    async fn close(&mut self) -> Result<(), StorePathError>;
}

/// Streaming manifest header + chunk descriptor pages.
#[async_trait]
pub trait StorePathManifestStream: Send {
    /// Header fields of the streamed manifest.
    fn header(&self) -> &StorePathManifestHeader;

    /// Returns the next descriptor page, or `None` after the complete page.
    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError>;

    /// Releases transport/temporary resources; must be called on every path.
    async fn close(&mut self) -> Result<(), StorePathError>;
}

/// Streaming verified raw chunk reader.
#[async_trait]
pub trait StorePathChunkStream: Send {
    /// Returns the next verified chunk, or `None` after a clean end.
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError>;

    /// Releases stream resources (temporary exports/leases/permits).
    async fn close(&mut self) -> Result<(), StorePathError>;

    /// Optional bandwidth cap in bytes/sec enforced by the transport sender.
    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        0
    }
}

/// Shared local Nix store adapter port for store-path distribution.
#[async_trait]
pub trait StorePathNixPort: Send + Sync {
    /// Queries metadata for a single store path from the local Nix DB.
    async fn query_path_metadata(&self, path: &str) -> Result<StorePathMetadata, StorePathError>;

    /// Streams the local reference closure metadata sorted by path, using
    /// bounded memory (streaming/spooled Nix CLI output).
    async fn query_closure(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StoreClosureStream>, StorePathError>;

    /// Streams exact local requisites of `root` sorted by path with bounded
    /// memory (`nix-store --query --requisites`).
    async fn query_requisites(
        &self,
        root: &str,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathListStream>, StorePathError>;

    /// Exports the raw NAR of `path` into `destination`, verifying its
    /// SHA-256/size against local store DB metadata and validating NAR syntax.
    async fn export_nar(
        &self,
        path: &str,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<ExportedNar, StorePathError>;

    /// Imports one verified raw NAR with full manifest metadata (path,
    /// references, deriver, Nix signatures, CA field) into the local store.
    async fn import_nar(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        limits: &StorePathLimits,
    ) -> Result<StorePathImportOutcome, StorePathError>;

    /// Strictly validates a raw NAR file under `limits` without importing it.
    async fn validate_nar_file(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError>;

    /// Validates a raw NAR file and returns the SHA-256 of the root regular
    /// file's raw contents (`None` when the root is not a regular file).
    async fn flat_nar_content_digest(
        &self,
        nar_path: &Path,
        limits: &StorePathLimits,
    ) -> Result<Option<crate::store_path::NixSha256>, StorePathError>;

    /// Chunks a raw NAR file deterministically with the shared FastCDC v1
    /// chunker (`fastcdc-v1` spec), returning contiguous descriptors.
    async fn chunk_nar_file(
        &self,
        nar_path: &Path,
        chunking: &crate::store_path::ChunkingSpec,
        limits: &StorePathLimits,
    ) -> Result<Vec<crate::store_path::NarChunk>, StorePathError>;

    /// Classifies a local path against expected closure entry metadata
    /// using store DB validity/metadata only (never re-hashes NARs).
    async fn path_validity(
        &self,
        path: &str,
        expected: &StoreClosureEntry,
    ) -> Result<StorePathValidity, StorePathError>;

    /// Classifies a bounded batch of closure entries in deterministic order.
    /// Implementations may batch the underlying Nix query; the default keeps
    /// per-path behavior for small/fake ports.
    async fn classify_paths_batch(
        &self,
        entries: &[StoreClosureEntry],
    ) -> Result<Vec<StorePathValidity>, StorePathError> {
        let mut outcomes = Vec::with_capacity(entries.len());
        for entry in entries {
            outcomes.push(self.path_validity(&entry.path, entry).await?);
        }
        Ok(outcomes)
    }

    /// Verifies that local recursive requisites equal `expected_paths`.
    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), StorePathError>;

    /// Free bytes available on the Nix store filesystem.
    async fn available_bytes(&self) -> Result<u64, StorePathError>;

    /// Nix store root path, when configured/custom (for state keys/diagnostics).
    fn store_root_label(&self) -> Option<String> {
        None
    }
}

/// Outbound `store-path-v1` peer source port.
#[async_trait]
pub trait StorePathSourcePort: Send + Sync {
    /// Fetches one signed closure page from `source`.
    async fn fetch_closure_page(
        &self,
        source: &crate::store_path::request::StorePathSource,
        request: &StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError>;

    /// Opens a manifest stream (header + descriptor pages) from `source`.
    async fn open_manifest_stream(
        &self,
        source: &crate::store_path::request::StorePathSource,
        request: &StorePathManifestRequest,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError>;

    /// Opens a verified chunk stream from `source`.
    async fn open_chunk_stream(
        &self,
        source: &crate::store_path::request::StorePathSource,
        request: &StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError>;
}

/// Inbound `store-path-v1` core serving port implemented by the application
/// service (and composed with cache scope by the daemon).
#[async_trait]
pub trait StorePathServePort: Send + Sync {
    /// Serves one signed closure page to an authenticated peer.
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError>;

    /// Serves a manifest header + descriptor pages for an authorized path.
    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError>;

    /// Serves verified chunks for an authorized manifest binding.
    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError>;
}

/// Core store-path distribution operations used by GitOps and build callers.
///
/// Implemented by `StoreDistributionService`; callers never manipulate store
/// registries, manifests or transport files directly.
#[async_trait]
pub trait StorePathDistributionPort: Send + Sync {
    /// Publishes a local closure root for serving and returns its pinned ref.
    async fn publish_closure(
        &self,
        root: &str,
        owner: &str,
        ttl_secs: Option<u64>,
    ) -> Result<StoreClosureRef, StorePathError>;

    /// Removes a published root registration (idempotent).
    async fn unpublish_closure(&self, root: &str) -> Result<(), StorePathError>;

    /// Pulls and verifies a pinned closure, importing only missing paths.
    async fn pull_closure(
        &self,
        request: StoreClosurePullRequest,
    ) -> Result<StorePullReport, StorePathError>;

    /// Streams closure pages/manifests/chunks from the reference source and
    /// verifies all signatures, hashes and the closure digest without
    /// importing anything; returns the root's canonical NAR digest.
    async fn verify_closure_digest(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<crate::build::model::CanonicalDigest, StorePathError>;

    /// Materializes a closure reference into the local store via delta pull.
    async fn materialize_closure(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<StorePullReport, StorePathError>;

    /// Scans and summarizes the local closure for `root`.
    async fn closure_summary(&self, root: &str) -> Result<StoreClosureSummary, StorePathError>;

    /// Configured default publication lifetime for internal publishers.
    fn publication_ttl_secs(&self) -> u64 {
        86_400
    }
}

/// Random-access temporary file used by disk-backed closure planners/spools.
pub trait StorePathScratchFile: std::io::Read + std::io::Write + Send + Sync {
    /// Positional read at `offset`.
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> std::io::Result<usize>;
    /// Positional write at `offset`.
    fn write_at(&self, buffer: &[u8], offset: u64) -> std::io::Result<usize>;
    /// Flushes file data to stable storage.
    fn sync_all(&self) -> std::io::Result<()>;
}

/// Filesystem adapter for bounded temporary closure plans/spools/lease logs.
pub trait StorePathScratchPort: Send + Sync {
    /// Creates or truncates a read/write scratch file.
    fn create(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>>;
    /// Opens an existing read/write scratch file.
    fn open_read_write(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>>;
    /// Opens an existing read-only scratch file.
    fn open_read(&self, path: &Path) -> std::io::Result<Box<dyn StorePathScratchFile>>;
    /// Removes a scratch file (missing files succeed idempotently).
    fn remove_file(&self, path: &Path) -> std::io::Result<()>;
}

/// Shared bounded staging engine port (core scope or cache namespace scope).
#[async_trait]
pub trait StorePathStagingPort: Send + Sync {
    /// Scratch-file adapter for bounded temporary plan/spool files in this
    /// staging namespace.
    fn scratch(&self) -> std::sync::Arc<dyn StorePathScratchPort>;

    /// Starts an operation, reserving quota for missing chunks and claiming
    /// already staged chunks present in `needs`.
    async fn acquire_operation(
        &self,
        scope: &str,
        owner: &str,
        needs: &[StorePathStageChunkNeed],
    ) -> Result<StorePathStageLease, StorePathError>;

    /// Stores one raw chunk, verifying hash/length and adding the operation
    /// reference. Existing identical chunks are shared without double count.
    async fn put_chunk(
        &self,
        lease: &StorePathStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), StorePathError>;

    /// Reads and verifies a staged raw chunk, returning `None` when absent.
    async fn get_chunk(
        &self,
        scope: &str,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Option<Vec<u8>>, StorePathError>;

    /// Reassembles and verifies a raw NAR into `destination` from staged
    /// chunks, checking every chunk and the manifest NAR hash/size.
    async fn assemble_chunks(
        &self,
        scope: &str,
        manifest: &StorePathManifest,
        destination: &Path,
        limits: &StorePathLimits,
    ) -> Result<(), StorePathError>;

    /// Releases an operation after successful import. Chunks referenced only
    /// by this operation and listed in `imported_hashes` are deleted.
    async fn finish_success(
        &self,
        lease: &StorePathStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<StorePathStageRelease, StorePathError>;

    /// Releases an operation after failure/cancel; verified partial chunks
    /// remain resumable until TTL cleanup.
    async fn finish_failure(&self, lease: &StorePathStageLease) -> Result<(), StorePathError>;

    /// Cleans expired operations and chunks according to the TTL.
    async fn cleanup_expired(&self) -> Result<(), StorePathError>;

    /// Current staging quota/accounting snapshot.
    async fn stats(&self) -> Result<StorePathStageStats, StorePathError>;

    /// Creates a unique temporary file path for NAR assembly/spooling/export.
    async fn create_temp_path(&self, prefix: &str) -> Result<PathBuf, StorePathError>;

    /// Removes a temporary file created by `create_temp_path`.
    async fn remove_temp_path(&self, path: &Path) -> Result<(), StorePathError>;

    /// Cleans orphan temporary files according to TTL/startup policy.
    async fn cleanup_temp(&self) -> Result<u64, StorePathError>;

    /// Free bytes available on the staging/state/temp filesystem.
    async fn available_bytes(&self) -> Result<u64, StorePathError>;
}

/// Shared GC-root lease/root management port.
#[async_trait]
pub trait StorePathGcLeasePort: Send + Sync {
    /// Registers a temporary export GC-root lease for one store path.
    async fn register_export_lease(
        &self,
        store_path: &str,
    ) -> Result<StorePathGcLease, StorePathError>;

    /// Registers temporary import GC-root pins for one or more store paths.
    async fn register_import_lease(
        &self,
        store_paths: &[String],
        owner: &str,
    ) -> Result<StorePathGcLease, StorePathError>;

    /// Releases a lease and removes its temporary root links (idempotent).
    async fn release_lease(&self, lease: &StorePathGcLease) -> Result<(), StorePathError>;

    /// Creates/replaces a persistent root link under `roots/`.
    async fn register_persistent_root(&self, root: &str) -> Result<String, StorePathError>;

    /// Removes stale temporary lease links left by a crash/restart.
    async fn cleanup_stale_leases(&self) -> Result<u64, StorePathError>;
}

/// Optional local identity lifecycle check for store source nodes (local
/// revocations/rotations applied through the daemon identity state).
pub trait StorePathSourceIdentityPort: Send + Sync {
    /// Verifies a source node is not revoked and not past a key rotation
    /// overlap at `now`. Sources absent from local lifecycle state are allowed
    /// to be authorized by `[store.trust].trusted_nodes`.
    fn verify_source_identity(
        &self,
        source: NodeId,
        now: crate::time::Timestamp,
    ) -> Result<(), StorePathError>;
}

/// Persistent state port for published root registrations.
#[async_trait]
pub trait StorePathStatePort: Send + Sync {
    /// Loads all validated published roots (expired/invalid may be filtered by
    /// the service on startup reload).
    async fn load_published_roots(&self) -> Result<Vec<PublishedRoot>, StorePathError>;

    /// Atomically replaces the published root registry.
    async fn save_published_roots(&self, roots: &[PublishedRoot]) -> Result<(), StorePathError>;

    /// Adds/replaces one published root atomically.
    async fn put_published_root(&self, root: &PublishedRoot) -> Result<(), StorePathError>;

    /// Removes a published root by root path (idempotent).
    async fn remove_published_root(&self, root: &str) -> Result<(), StorePathError>;
}

/// Guard returned by [`StorePathLockPort`]; dropping releases the lock.
pub trait StorePathLockGuard: Send + Sync {}

/// Cross-process + in-process lock port for root/path single-flight.
#[async_trait]
pub trait StorePathLockPort: Send + Sync {
    /// Acquires a root/path lock with bounded timeout (`store.busy` on
    /// timeout). Flock locks release automatically on process crash.
    async fn lock(
        &self,
        kind: StorePathLockKind,
        key: &str,
        timeout: Duration,
    ) -> Result<Box<dyn StorePathLockGuard>, StorePathError>;
}

/// Convenience bundle of core store-path application ports.
#[derive(Clone)]
pub struct StorePathPorts {
    /// Local Nix store adapter.
    pub nix: std::sync::Arc<dyn StorePathNixPort>,
    /// Outbound peer source adapter (optional for serve-only nodes).
    pub source: Option<std::sync::Arc<dyn StorePathSourcePort>>,
    /// Inbound serving adapter (composite core/cache in daemon).
    pub serve: Option<std::sync::Arc<dyn StorePathServePort>>,
    /// Shared bounded staging engine.
    pub staging: std::sync::Arc<dyn StorePathStagingPort>,
    /// Shared GC-root lease/root port.
    pub gc_leases: std::sync::Arc<dyn StorePathGcLeasePort>,
    /// Published root state port.
    pub state: std::sync::Arc<dyn StorePathStatePort>,
    /// Cross-process/in-process root/path lock port.
    pub locks: std::sync::Arc<dyn StorePathLockPort>,
}

/// Default transfer/limits helper used by service configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StorePathServiceLimits {
    /// Path/manifest/protocol bounds.
    pub paths: StorePathLimits,
    /// Transfer concurrency/timeouts/quarantine.
    pub transfer: StoreTransferLimits,
}
