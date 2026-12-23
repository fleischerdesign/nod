//! Peer-serving, Tier 1 staging and upstream read-through ports.

use std::path::Path;

use async_trait::async_trait;

use crate::artifact::ArtifactHash;
use crate::cache::model::{CacheLimits, CacheManifest, CacheNamespace};
use crate::cache::nix::NarInfo;
use crate::cache::peer::{
    CachePeerChunkData, CachePeerChunkQuery, CachePeerManifestData, CachePeerManifestQuery,
    CacheStageChunkNeed, CacheStageCleanupReport, CacheStageLease, CacheStageRelease,
    CacheStageStats,
};
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::node_config::HttpCacheConfig;
use crate::ports::cache::CachePeerCandidate;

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
        manifest: &CacheManifest,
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
