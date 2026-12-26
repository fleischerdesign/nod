//! Peer-serving, Tier 1 staging and upstream read-through ports.

use std::path::Path;

use async_trait::async_trait;

use crate::artifact::ArtifactHash;
use crate::cache::build_through::{CacheBuildDispatchRequest, CacheBuildDispatchResult};
use crate::cache::model::{CacheLimits, CacheNamespace, StorePathManifest, StoredManifestEntry};
use crate::cache::nix::NarInfo;
use crate::cache::peer::{
    CacheAvailabilityRecord, CachePeerCacheCleanupReport, CachePeerCacheStats, CachePeerChunkData,
    CachePeerChunkQuery, CachePeerManifestData, CachePeerManifestQuery, CacheStageChunkNeed,
    CacheStageCleanupReport, CacheStageLease, CacheStageRelease, CacheStageStats,
};
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::node_config::HttpCacheConfig;
use crate::ports::cache::CachePeerCandidate;
use crate::time::Timestamp;

/// Bounded Tier 1 ephemeral staging port.
///
/// Implementations enforce a hard byte quota (preflight fail-closed),
/// reference-count shared chunks across concurrent pulls, persist only raw
/// chunk bytes in a namespace-scoped scratch area, clean up on startup/crash
/// and purge chunks referenced only by a successfully imported closure.
#[async_trait]
pub trait CacheStagingPort: Send + Sync {
    /// Starts an operation reserving room for missing chunks and claiming
    /// already staged chunks present in `needs`. Returns the chunks already
    /// available for resume.
    async fn acquire_operation(
        &self,
        namespace: &CacheNamespace,
        needs: &[CacheStageChunkNeed],
    ) -> Result<CacheStageLease, NodError>;

    /// Stores one raw chunk, verifying its hash/length and adding the
    /// operation reference. Existing identical chunks are shared without
    /// double accounting.
    async fn put_chunk(
        &self,
        lease: &CacheStageLease,
        content_hash: &ArtifactHash,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), NodError>;

    /// Reads and verifies a staged raw chunk.
    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        content_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Reassembles and verifies a complete raw NAR into `destination` from
    /// staged chunks, checking `nar_hash`/`nar_size`.
    async fn assemble_chunks(
        &self,
        namespace: &CacheNamespace,
        manifest: &StorePathManifest,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError>;

    /// Releases an operation after successful import. Chunks referenced only
    /// by this operation and listed in `imported_hashes` are deleted.
    async fn finish_success(
        &self,
        lease: &CacheStageLease,
        imported_hashes: &[ArtifactHash],
    ) -> Result<CacheStageRelease, NodError>;

    /// Releases an operation after failure/cancel. Reservations are dropped;
    /// partial staged chunks remain resumable until TTL cleanup.
    async fn finish_failure(&self, lease: &CacheStageLease) -> Result<(), NodError>;

    /// Cleans expired operations and chunks according to the TTL.
    async fn cleanup_expired(&self) -> Result<CacheStageCleanupReport, NodError>;

    /// Current staging quota/accounting snapshot.
    async fn stats(&self) -> Result<CacheStageStats, NodError>;
}

/// Streaming chunk response reader.
#[async_trait]
pub trait CachePeerChunkStream: Send {
    /// Returns the next chunk or `None` after a clean end.
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError>;

    /// Releases stream resources (temporary exports, leases, permits). Must
    /// be called on every terminal path.
    async fn close(&mut self) -> Result<(), NodError>;

    /// Optional bandwidth cap in bytes/sec applied by the transport sender
    /// (0 = unlimited).
    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        0
    }
}

/// Server-side authorization-gated cache peer protocol port.
#[async_trait]
pub trait CachePeerServePort: Send + Sync {
    /// Resolves an authorized manifest from Tier 2 or on-demand Tier 0.
    async fn peer_manifest(
        &self,
        peer: NodeId,
        query: CachePeerManifestQuery,
    ) -> Result<CachePeerManifestData, NodError>;

    /// Opens a bounded chunk stream for an authorized manifest.
    async fn peer_chunks(
        &self,
        peer: NodeId,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError>;
}

/// Outbound peer cache client (Iroh-native `nod-node/1` messages).
#[async_trait]
pub trait CachePeerClientPort: Send + Sync {
    /// Requests an authorized manifest from a configured peer.
    async fn fetch_manifest(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError>;

    /// Requests an authorized manifest with optional request metadata (a
    /// derivation hint that a policy-gated cache node may use for
    /// build-through on a miss). Default adapters ignore the hint.
    async fn fetch_manifest_with_hint(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
        deriver: Option<&str>,
    ) -> Result<CachePeerManifestData, NodError> {
        let _ = deriver;
        self.fetch_manifest(candidate, namespace, store_path).await
    }

    /// Opens a chunk stream to a configured peer for an authorized manifest.
    async fn open_chunk_stream(
        &self,
        candidate: &CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError>;
}

/// Explicit read-only upstream Nix HTTP binary-cache fallback.
#[async_trait]
pub trait CacheUpstreamHttpPort: Send + Sync {
    /// Fetches and parses an upstream `.narinfo` (None when 404).
    async fn fetch_narinfo(
        &self,
        config: &HttpCacheConfig,
        store_path: &str,
        limits: &CacheLimits,
    ) -> Result<Option<NarInfo>, NodError>;

    /// Downloads/decompresses the upstream NAR into `destination`, verifying
    /// file hash/size and raw NAR hash/size against `narinfo`.
    async fn download_nar(
        &self,
        config: &HttpCacheConfig,
        narinfo: &NarInfo,
        destination: &Path,
        limits: &CacheLimits,
    ) -> Result<(), NodError>;
}

/// Optional Tier 1b bounded, evictable peer-content cache (no pins).
///
/// Every admission is namespace-scoped and manifest-authorized; chunks are
/// content-addressed, verified against the manifest descriptor, evictable at
/// any time and never pinned. Eviction while a chunk is being read must be
/// safe (active reads are skipped or kept alive).
#[async_trait]
pub trait CachePeerCachePort: Send + Sync {
    /// Admits (or replaces) a manifest under a namespace. Manifest is metadata
    /// only; chunks are admitted individually and only when referenced by an
    /// admitted manifest.
    async fn put_manifest(
        &self,
        namespace: &CacheNamespace,
        manifest: StorePathManifest,
        manifest_hash: &ArtifactHash,
    ) -> Result<(), NodError>;

    /// Stores one raw chunk referenced by an admitted manifest, verifying its
    /// BLAKE3 hash and length, enforcing quota fail-closed and evicting old
    /// manifests deterministically when needed.
    async fn put_chunk(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        chunk_index: u32,
        data: &[u8],
        max_chunk_bytes: u64,
    ) -> Result<(), NodError>;

    /// Looks up the most recent manifest for a store path in a namespace.
    async fn get_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError>;

    /// Looks up a manifest by canonical manifest hash in a namespace.
    async fn get_manifest_by_hash(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<Option<(StorePathManifest, ArtifactHash)>, NodError>;

    /// Lists cached manifests in a namespace (tenant export/metering hook).
    async fn list_manifests(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<StoredManifestEntry>, NodError>;

    /// Exports cached manifests/chunks for a namespace to `destination`
    /// (tenant export/delete/rebuild hook). Returns bytes exported.
    async fn export_namespace(
        &self,
        namespace: &CacheNamespace,
        destination: &Path,
    ) -> Result<u64, NodError>;

    /// Reads and verifies one chunk for an authorized admitted manifest.
    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        chunk_index: u32,
        max_chunk_bytes: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Removes a store path's cached manifests (rollback to Tier 0 / cleanup);
    /// chunks referenced by no remaining manifest are deleted. Returns bytes
    /// reclaimed.
    async fn remove_store_path(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<u64, NodError>;

    /// Discards one manifest and its unreferenced chunks (failed admission or
    /// corruption). Returns bytes reclaimed.
    async fn discard_manifest(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<u64, NodError>;

    /// Tenant deletion hook: removes all Tier 1b data for a namespace.
    async fn clear_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError>;

    /// Index rebuild/verify hook: verifies manifests/chunks in a namespace,
    /// dropping corrupt or orphan entries.
    async fn rebuild_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError>;

    /// Cleans expired manifests/chunks.
    async fn cleanup_expired(&self) -> Result<CachePeerCacheCleanupReport, NodError>;

    /// Current quota/used/eviction/hit-ratio accounting snapshot.
    async fn stats(&self) -> Result<CachePeerCacheStats, NodError>;
}

/// Optional advisory availability hint source/publisher (for example an
/// I7 coordinator registry/presence snapshot). Hints never grant access: the
/// application checks explicit grants at request time and ignores unknown
/// peers, expired hints and hints for revoked/unconfigured peers.
#[async_trait]
pub trait CacheAvailabilityHintPort: Send + Sync {
    /// Returns TTL-bound availability hints for a namespace.
    async fn hints(
        &self,
        namespace: &CacheNamespace,
        now: Timestamp,
    ) -> Result<Vec<CacheAvailabilityRecord>, NodError>;

    /// Publishes a local availability hint (best-effort).
    async fn publish(&self, record: &CacheAvailabilityRecord) -> Result<(), NodError>;
}

/// Executes one build-through request on an explicitly configured trusted
/// builder through the existing `exec.build` capability contract.
#[async_trait]
pub trait CacheBuildExecutorPort: Send + Sync {
    /// Verifies the builder's advertised capabilities and performs the build.
    async fn execute_build(
        &self,
        request: &CacheBuildDispatchRequest,
    ) -> Result<CacheBuildDispatchResult, NodError>;
}
