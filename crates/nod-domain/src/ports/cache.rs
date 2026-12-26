//! Domain ports for the namespace-scoped cache engine.
//!
//! The application layer is zero-I/O: all filesystem, redb, Nix CLI, HTTP and
//! signing work happens behind these injectable traits. Self-hosted
//! deployments bind the local adapters; a hosted SaaS service can bind the
//! same ports to shared object stores, KMS signers and metering sinks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;

use crate::artifact::ArtifactHash;
use crate::cache::keys::CacheKeyState;
use crate::cache::model::{
    CacheBackupExport, CacheBackupExportOutcome, CacheCommitOutcome, CacheConflictRecord,
    CacheDeleteCommitOutcome, CacheDeleteCommitRequest, CacheGcCommitOutcome, CacheGcCommitRequest,
    CacheIndexRebuild, CacheIndexRebuildOutcome, CacheMetrics, CacheNamespace,
    CacheNamespaceRecord, CachePin, CacheTrustPolicy, CacheUploadCommit, CacheUsageEvent,
    CacheVerifyIssue, ChunkEncoding, ChunkPoolMode, ChunkRecord, ChunkingSpec, NarVariant,
    StorePathManifest, StorePathMetadata, StoredManifestEntry, UploadTransaction,
};
use crate::cache::nix::NixSha256;
use crate::cache::peer::{
    CacheGcRootLease, CacheImportOutcome, CacheNarScan, CachePeerGrant, CachePeerStatus, CacheTier,
};
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::time::{now, Timestamp};

/// Injectable clock used for lease/pin expiry and audit timestamps.
pub trait CacheClockPort: Send + Sync {
    /// Current UTC timestamp.
    fn now(&self) -> Timestamp;
}

/// Default wall-clock adapter (usable by CLI/tests without extra wiring).
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemCacheClock;

impl CacheClockPort for SystemCacheClock {
    fn now(&self) -> Timestamp {
        now()
    }
}

/// Optional trust-source port (self-hosted config/records or a signed hosted
/// policy service). When bound, the resolved policy overrides the namespace
/// record's stored trust policy.
pub trait CacheTrustSourcePort: Send + Sync {
    /// Resolves the active trust policy for a namespace, or `None` to use the
    /// namespace record from the metadata index.
    fn trust_policy(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Option<CacheTrustPolicy>, NodError>;
}

/// Configured or TTL-bounded peer/endpoint candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerCandidate {
    /// Explicit peer/name label from configuration.
    pub name: String,
    /// Peer node id.
    pub node_id: NodeId,
    /// Explicit configured endpoint/ticket (no public discovery).
    pub endpoint: String,
    /// Serve tier advertised by this candidate (Tier 0, Tier 1b or Tier 2).
    pub tier: CacheTier,
    /// Optional availability expiry (`None` = authoritative explicit config).
    pub expires_at: Option<Timestamp>,
    /// Per-peer concurrent request cap.
    pub max_concurrent_requests: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    pub max_bytes_per_sec: u64,
    /// Advisory rollout wave from a TTL-bound availability hint.
    pub rollout_wave: Option<u32>,
    /// Advisory marker for a retained previous-generation path.
    pub previous_generation: bool,
}

/// Injectable peer/provider directory port. It carries explicit configured
/// grants and TTL-bounded availability hints only; there is no public
/// discovery in core.
#[async_trait]
pub trait CachePeerDiscoveryPort: Send + Sync {
    /// Returns authorized candidate endpoints for a namespace/store path.
    async fn candidates(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Vec<CachePeerCandidate>, NodError>;

    /// Returns the explicit namespace grant for a peer, default deny.
    async fn authorize(
        &self,
        namespace: &CacheNamespace,
        peer: &NodeId,
    ) -> Result<Option<CachePeerGrant>, NodError>;

    /// Lists configured peers and their grants for operator status.
    async fn list_peers(
        &self,
        namespace: Option<&CacheNamespace>,
        now: Timestamp,
    ) -> Result<Vec<CachePeerStatus>, NodError>;
}

/// Usage/metering sink receiving exact byte/request/dedup/GC accounting with
/// correlation ids. Implementations may aggregate, sign or forward events.
pub trait CacheUsageSinkPort: Send + Sync {
    /// Records one usage event. Implementations must not block indefinitely;
    /// the default implementation drops events.
    fn record(&self, event: CacheUsageEvent);
}

/// Default no-op usage sink.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopCacheUsageSink;

impl CacheUsageSinkPort for NoopCacheUsageSink {
    fn record(&self, _event: CacheUsageEvent) {}
}

/// Generic Nix cache signer (file keys self-hosted; KMS/HSM hosted).
pub trait CacheNixSignerPort: Send + Sync {
    /// Signs a Nix store-path fingerprint with every active key, returning
    /// `Sig:` values to append/preserve on narinfo output.
    fn sign_fingerprint(&self, fingerprint: &str) -> Result<Vec<String>, NodError>;

    /// Public keys of active signing keys (`<name>:<base64>`).
    fn public_keys(&self) -> Vec<String>;

    /// Signs a fingerprint using only `key_names` in the supplied order.
    ///
    /// The default filters [`Self::sign_fingerprint`] by key name so external
    /// signer adapters keep working; adapters that can address keys directly
    /// (file default, KMS/HSM) should override it for exact lifecycle and
    /// missing-key enforcement.
    fn sign_fingerprint_for_keys(
        &self,
        fingerprint: &str,
        key_names: &[String],
    ) -> Result<Vec<String>, NodError> {
        if key_names.is_empty() {
            return Ok(Vec::new());
        }
        let allowed: std::collections::BTreeSet<&str> =
            key_names.iter().map(String::as_str).collect();
        let mut signatures = self.sign_fingerprint(fingerprint)?;
        signatures.retain(|signature| {
            signature
                .split_once(':')
                .is_some_and(|(name, _)| allowed.contains(name))
        });
        Ok(signatures)
    }
}

/// Persisted per-namespace key lifecycle and revocation state (public data
/// only; never secret key material).
pub trait CacheKeyStatePort: Send + Sync {
    /// Loads the persisted state, or `None` before initialization.
    fn load(&self, namespace: &CacheNamespace) -> Result<Option<CacheKeyState>, NodError>;

    /// Atomically replaces the persisted state for a namespace.
    fn save(&self, namespace: &CacheNamespace, state: &CacheKeyState) -> Result<(), NodError>;
}

/// Metadata index port (embedded ACID index in infrastructure).
#[async_trait]
pub trait CacheIndexPort: Send + Sync {
    /// Loads a namespace record.
    async fn get_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Option<CacheNamespaceRecord>, NodError>;

    /// Creates or updates the namespace record (policy/quota/config).
    async fn upsert_namespace(&self, record: &CacheNamespaceRecord) -> Result<(), NodError>;

    /// Lists all namespaces.
    async fn list_namespaces(&self) -> Result<Vec<CacheNamespaceRecord>, NodError>;

    /// Loads the active manifest for a store path.
    async fn get_store_path(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError>;

    /// Looks up the active manifest by 32-character store-path hash part.
    async fn get_store_path_by_hash(
        &self,
        namespace: &CacheNamespace,
        store_path_hash: &str,
    ) -> Result<Option<StoredManifestEntry>, NodError>;

    /// Lists all active manifests in a namespace.
    async fn list_manifests(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<StoredManifestEntry>, NodError>;

    /// Atomically commits an upload: heartbeat/quota check, conflict guard,
    /// manifest mapping, chunk metadata and metrics update.
    async fn commit_upload(
        &self,
        commit: CacheUploadCommit,
    ) -> Result<CacheCommitOutcome, NodError>;

    /// Records a conflict record (used when not committed through upload).
    async fn record_conflict(&self, record: &CacheConflictRecord) -> Result<(), NodError>;

    /// Lists conflict records for a namespace.
    async fn list_conflicts(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<CacheConflictRecord>, NodError>;

    /// Loads chunk metadata for a raw content hash.
    async fn get_chunk(
        &self,
        namespace: &CacheNamespace,
        content_hash: &ArtifactHash,
    ) -> Result<Option<ChunkRecord>, NodError>;

    /// Lists chunk metadata records in a namespace.
    async fn list_chunks(&self, namespace: &CacheNamespace) -> Result<Vec<ChunkRecord>, NodError>;

    /// Loads a cached variant by `(nar_hash, compression, level)`.
    async fn get_variant(
        &self,
        namespace: &CacheNamespace,
        nar_hash: &NixSha256,
        compression: crate::cache::model::CacheCompression,
        level: Option<i32>,
    ) -> Result<Option<NarVariant>, NodError>;

    /// Looks up a variant by its relative URL (`nar/<file>`).
    async fn get_variant_by_url(
        &self,
        namespace: &CacheNamespace,
        url: &str,
    ) -> Result<Option<NarVariant>, NodError>;

    /// Lists variants in a namespace.
    async fn list_variants(&self, namespace: &CacheNamespace) -> Result<Vec<NarVariant>, NodError>;

    /// Removes one variant metadata record and its URL mapping.
    async fn remove_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Result<bool, NodError>;

    /// Persists variant metadata and updates metric/used-byte counters.
    async fn put_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
        metrics_delta: &CacheMetrics,
    ) -> Result<(), NodError>;

    /// Creates a pending upload transaction, enforcing active-upload quota
    /// reservations atomically.
    async fn create_upload(&self, transaction: &UploadTransaction) -> Result<(), NodError>;

    /// Updates an upload transaction (staged chunks/encodings).
    async fn update_upload(&self, transaction: &UploadTransaction) -> Result<(), NodError>;

    /// Loads an upload transaction.
    async fn get_upload(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<UploadTransaction>, NodError>;

    /// Lists upload transactions in a namespace.
    async fn list_uploads(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<UploadTransaction>, NodError>;

    /// Removes an upload transaction, returning it when present.
    async fn remove_upload(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<UploadTransaction>, NodError>;

    /// Removes all expired upload transactions and returns them.
    async fn cleanup_expired_uploads(
        &self,
        now: Timestamp,
    ) -> Result<Vec<UploadTransaction>, NodError>;

    /// Creates a pin, enforcing the namespace pin quota.
    async fn create_pin(&self, pin: &CachePin) -> Result<(), NodError>;

    /// Lists pins (including expired ones; callers filter by time).
    async fn list_pins(&self, namespace: &CacheNamespace) -> Result<Vec<CachePin>, NodError>;

    /// Deletes a pin by id.
    async fn delete_pin(
        &self,
        namespace: &CacheNamespace,
        id: uuid::Uuid,
    ) -> Result<Option<CachePin>, NodError>;

    /// Atomically commits GC metadata before physical deletion. Re-checks
    /// active pins and shared-pool chunk references inside the transaction.
    async fn commit_gc(
        &self,
        request: CacheGcCommitRequest,
    ) -> Result<CacheGcCommitOutcome, NodError>;

    /// Atomically commits deletion/tombstones and returns objects to delete.
    async fn commit_delete(
        &self,
        request: CacheDeleteCommitRequest,
    ) -> Result<CacheDeleteCommitOutcome, NodError>;

    /// Lists tombstones for a namespace.
    async fn list_tombstones(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<crate::cache::model::CacheTombstone>, NodError>;

    /// Applies an index rebuild from storage-derived manifests/chunks.
    async fn rebuild_index(
        &self,
        rebuild: CacheIndexRebuild,
    ) -> Result<CacheIndexRebuildOutcome, NodError>;

    /// Adds additive usage metrics for a namespace.
    async fn add_metrics(
        &self,
        namespace: &CacheNamespace,
        delta: &CacheMetrics,
    ) -> Result<(), NodError>;

    /// Returns aggregate metrics/gauges for a namespace.
    async fn metrics(&self, namespace: &CacheNamespace) -> Result<CacheMetrics, NodError>;
}

/// Chunk/manifest object storage port (local sharded filesystem or optional
/// S3-compatible object backend).
#[async_trait]
pub trait CacheStoragePort: Send + Sync {
    /// Writes an encoded chunk object after verifying its BLAKE3 hash and
    /// length. Returns `true` when a new object was written, `false` when the
    /// identical object already existed.
    async fn put_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        data: &[u8],
    ) -> Result<bool, NodError>;

    /// Reads and verifies an encoded chunk object.
    async fn get_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Whether an encoded chunk object exists.
    async fn has_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError>;

    /// Deletes an encoded chunk object; returns whether a file was removed.
    async fn remove_encoded_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        encoding: &ChunkEncoding,
    ) -> Result<bool, NodError>;

    /// Stores a canonical manifest object.
    async fn put_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        bytes: &[u8],
    ) -> Result<(), NodError>;

    /// Reads a canonical manifest object, verifying its hash.
    async fn get_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Removes a manifest object.
    async fn remove_manifest_object(
        &self,
        namespace: &CacheNamespace,
        manifest_hash: &ArtifactHash,
    ) -> Result<bool, NodError>;

    /// Optional local filesystem path of a stored HTTP variant (local
    /// filesystem backend only). Remote backends return `None` and serve via
    /// [`Self::read_variant_range`].
    fn variant_local_path(
        &self,
        namespace: &CacheNamespace,
        variant: &crate::cache::model::NarVariant,
    ) -> Option<PathBuf> {
        let _ = (namespace, variant);
        None
    }

    /// Returns the stored size of a variant object, or `None` when missing.
    async fn variant_size(
        &self,
        namespace: &CacheNamespace,
        variant: &crate::cache::model::NarVariant,
    ) -> Result<Option<u64>, NodError>;

    /// Reads a byte range of a stored variant object.
    async fn read_variant_range(
        &self,
        namespace: &CacheNamespace,
        variant: &crate::cache::model::NarVariant,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Lists manifest object hashes stored for a namespace.
    async fn list_manifest_objects(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<ArtifactHash>, NodError>;

    /// Scans stored chunks for index rebuild, verifying encoded and raw
    /// hashes and returning recovered chunk records.
    async fn scan_chunks(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        limits: &crate::cache::model::CacheLimits,
    ) -> Result<Vec<ChunkRecord>, NodError>;

    /// Available filesystem bytes for disk-space preflight.
    async fn available_bytes(&self) -> Result<u64, NodError>;

    /// Reads a byte range from a temporary file created by this adapter.
    async fn read_temp_range(
        &self,
        path: &Path,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, NodError>;

    /// Writes a byte range into a temporary file created by
    /// `create_temp_file` (used by verified streaming assembly).
    async fn write_temp_range(&self, path: &Path, offset: u64, data: &[u8])
        -> Result<(), NodError>;

    /// Cleans temporary/staging files older than their TTL or all on startup.
    async fn cleanup_tmp(&self) -> Result<(), NodError>;

    /// Creates a unique temporary file path for staging/exporting (owned by
    /// the cache storage adapter).
    async fn create_temp_file(&self, prefix: &str) -> Result<PathBuf, NodError>;

    /// Removes a temporary file created by `create_temp_file`.
    async fn remove_temp_file(&self, path: &Path) -> Result<(), NodError>;
}

/// Input for NAR ingest into a cache namespace.
#[derive(Debug, Clone)]
pub struct CacheNarIngestRequest {
    /// Namespace target.
    pub namespace: CacheNamespace,
    /// Chunk pool scope.
    pub pool: ChunkPoolMode,
    /// Staged source file (compressed or raw depending on `source_compression`).
    pub source_path: PathBuf,
    /// Compression of the source file.
    pub source_compression: crate::cache::model::CacheCompression,
    /// Expected SHA-256 of the source file, when known.
    pub source_file_hash: Option<NixSha256>,
    /// Expected source file size, when known.
    pub source_file_size: Option<u64>,
    /// Expected raw NAR hash, when known.
    pub expected_nar_hash: Option<NixSha256>,
    /// Expected raw NAR size, when known.
    pub expected_nar_size: Option<u64>,
    /// Versioned chunking parameters.
    pub chunking: crate::cache::model::ChunkingSpec,
    /// At-rest chunk compression.
    pub store_compression: crate::cache::model::CacheCompression,
    /// At-rest zstd level.
    pub store_level: Option<i32>,
    /// Cache limits.
    pub limits: crate::cache::model::CacheLimits,
    /// Upload transaction id.
    pub transaction_id: uuid::Uuid,
}

/// NAR ingest, variant and integrity port implemented by the local storage
/// adapter.
#[async_trait]
pub trait CacheDataPort: Send + Sync {
    /// Decompresses (when needed), verifies hashes/size and NAR syntax,
    /// chunks the raw NAR with FastCDC v1, encodes chunks and writes objects.
    async fn ingest_nar(
        &self,
        request: CacheNarIngestRequest,
    ) -> Result<crate::cache::model::CacheIngestResult, NodError>;

    /// Lazily generates a seekable HTTP variant under singleflight and returns
    /// its metadata. Does not mutate the metadata index.
    #[allow(clippy::too_many_arguments)]
    async fn ensure_variant(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        manifest: &StorePathManifest,
        chunk_records: &[ChunkRecord],
        compression: crate::cache::model::CacheCompression,
        level: Option<i32>,
        limits: &crate::cache::model::CacheLimits,
    ) -> Result<NarVariant, NodError>;

    /// Deletes a variant file from storage.
    async fn remove_variant(
        &self,
        namespace: &CacheNamespace,
        variant: &NarVariant,
    ) -> Result<bool, NodError>;

    /// Verifies one stored chunk encoding (encoded hash, decode, raw hash and
    /// length).
    async fn verify_chunk(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &ChunkRecord,
        encoding: &ChunkEncoding,
    ) -> Result<(), NodError>;

    /// Reconstructs the raw NAR from stored chunks and verifies `nar_hash` and
    /// `nar_size`; returns issues rather than failing on the first corruption.
    async fn verify_manifest(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        manifest: &StorePathManifest,
        records: &[ChunkRecord],
    ) -> Vec<CacheVerifyIssue>;

    /// Verifies a stored variant file hash/size.
    async fn verify_variant(&self, namespace: &CacheNamespace, variant: &NarVariant) -> bool;

    /// Scans/chunks a raw NAR file deterministically without storing chunks
    /// (Tier 0 manifest parity check and upstream verification).
    async fn scan_nar_file(
        &self,
        path: &Path,
        chunking: ChunkingSpec,
        limits: &crate::cache::model::CacheLimits,
        expected_nar_hash: Option<NixSha256>,
        expected_nar_size: Option<u64>,
    ) -> Result<CacheNarScan, NodError>;

    /// Reads and verifies one stored chunk as raw bytes, decoding its stored
    /// encoding when needed.
    async fn read_chunk_raw(
        &self,
        namespace: &CacheNamespace,
        pool: ChunkPoolMode,
        record: &ChunkRecord,
    ) -> Result<Vec<u8>, NodError>;

    /// Writes export metadata and copies selected objects to a destination
    /// directory.
    async fn export_objects(
        &self,
        request: CacheBackupExport,
    ) -> Result<CacheBackupExportOutcome, NodError>;
}

/// Local Nix store NAR export port used by native `cache push`.
#[async_trait]
pub trait CacheNixExportPort: Send + Sync {
    /// Queries metadata for a store path and optionally its reference closure.
    async fn query_paths(
        &self,
        root: &str,
        closure: bool,
    ) -> Result<Vec<StorePathMetadata>, NodError>;

    /// Exports the raw NAR of a store path to `destination` and verifies it
    /// against the metadata returned by `query_paths`.
    async fn export_nar(
        &self,
        metadata: &StorePathMetadata,
        destination: &Path,
        limits: &crate::cache::model::CacheLimits,
    ) -> Result<(), NodError>;

    /// Acquires a temporary Nix GC root/lease for a store path.
    async fn acquire_gc_root(&self, store_path: &str) -> Result<CacheGcRootLease, NodError>;

    /// Releases a temporary GC-root lease and removes its root link.
    async fn release_gc_root(&self, lease: &CacheGcRootLease) -> Result<(), NodError>;

    /// Removes stale temporary GC-root leases left by a crash/restart.
    async fn cleanup_stale_gc_roots(&self) -> Result<u64, NodError>;

    /// Whether a store path is present and valid in the local Nix store.
    async fn has_store_path(&self, store_path: &str) -> Result<bool, NodError>;

    /// Imports one raw NAR manifest into the local Nix store, verifies trust,
    /// registers a GC root and reports idempotent presence.
    async fn import_nar_manifest(
        &self,
        nar_path: &Path,
        manifest: &StorePathManifest,
        trust: &CacheTrustPolicy,
        limits: &crate::cache::model::CacheLimits,
    ) -> Result<CacheImportOutcome, NodError>;

    /// Verifies the local Nix closure of `root` matches `expected_paths`.
    async fn verify_closure_complete(
        &self,
        root: &str,
        expected_paths: &[String],
    ) -> Result<(), NodError>;

    /// Free bytes available on the Nix store filesystem.
    async fn available_bytes(&self) -> Result<u64, NodError>;
}

/// Convenience bundle of the core cache ports used by runtime wiring.
#[derive(Clone)]
pub struct CachePorts {
    /// Metadata index.
    pub index: Arc<dyn CacheIndexPort>,
    /// Object storage.
    pub storage: Arc<dyn CacheStoragePort>,
    /// NAR ingest/variant/integrity adapter.
    pub data: Arc<dyn CacheDataPort>,
    /// Optional Nix store NAR export adapter for `cache push`.
    pub nix_export: Option<Arc<dyn CacheNixExportPort>>,
    /// Optional signer.
    pub signer: Option<Arc<dyn CacheNixSignerPort>>,
    /// Key lifecycle/revocation state store.
    pub key_state: Option<Arc<dyn CacheKeyStatePort>>,
    /// Clock.
    pub clock: Arc<dyn CacheClockPort>,
    /// Usage sink.
    pub usage: Arc<dyn CacheUsageSinkPort>,
    /// Optional external/signed trust source.
    pub trust_source: Option<Arc<dyn CacheTrustSourcePort>>,
    /// Optional peer discovery hints for configured Tier 0/Tier 1b/Tier 2 peers.
    pub peer_discovery: Option<Arc<dyn CachePeerDiscoveryPort>>,
}
