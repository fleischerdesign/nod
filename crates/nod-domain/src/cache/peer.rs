//! Peer cache serving, bounded staging and multi-source fetch types (I10b1).
//!
//! Pure domain value objects shared by the cache engine, the `nod-node/1`
//! cache-peer protocol and the source-selection pipeline. No filesystem,
//! transport or Nix CLI work happens here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::artifact::{ArtifactError, ArtifactHash};
use crate::cache::errors::validate_nix_store_path;
use crate::cache::model::{
    CacheLimits, CacheMetrics, CacheNamespace, CacheQuota, NarChunk, StorePathManifest,
};
use crate::cache::nix::{NarInfo, NixSha256};
use crate::identity::NodeId;
use crate::time::Timestamp;

/// Maximum entries in the bounded availability hint table.
pub const DEFAULT_AVAILABILITY_MAX_ENTRIES: u32 = 1024;

/// Storage/serving tier involved in an operation.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CacheTier {
    /// Tier 0: on-demand serving from the local Nix store (zero extra
    /// persistent bytes).
    Tier0,
    /// Tier 1: bounded ephemeral staging for in-flight/resumable pulls.
    Tier1,
    /// Tier 1b: optional bounded, evictable peer-cache role (no pins).
    Tier1b,
    /// Tier 2: retained namespace cache node (pins/GC/quota).
    Tier2,
    /// Explicitly configured upstream HTTP binary cache read-through.
    Upstream,
}

impl CacheTier {
    /// Stable label used in audit/metrics/events.
    pub fn as_str(self) -> &'static str {
        match self {
            CacheTier::Tier0 => "tier0",
            CacheTier::Tier1 => "tier1",
            CacheTier::Tier1b => "tier1b",
            CacheTier::Tier2 => "tier2",
            CacheTier::Upstream => "upstream",
        }
    }

    /// Whether a peer candidate can advertise this tier for peer serving.
    pub fn is_peer_servable(self) -> bool {
        matches!(
            self,
            CacheTier::Tier0 | CacheTier::Tier1b | CacheTier::Tier2
        )
    }
}

/// Peer cache metrics nested in [`CacheMetrics`] (additive counters).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerMetrics {
    /// Tier 0 on-demand NAR exports performed for serving.
    #[serde(default)]
    pub tier0_exports: u64,
    /// Tier 0 served bytes.
    #[serde(default)]
    pub tier0_served_bytes: u64,
    /// Tier 0 served chunks.
    #[serde(default)]
    pub tier0_served_chunks: u64,
    /// Tier 0 export/serve failures.
    #[serde(default)]
    pub tier0_failures: u64,
    /// Tier 0 requests denied by authorization/policy.
    #[serde(default)]
    pub tier0_denied: u64,
    /// Authorized peer manifest requests served.
    #[serde(default)]
    pub peer_manifest_requests: u64,
    /// Authorized peer chunk requests served.
    #[serde(default)]
    pub peer_chunk_requests: u64,
    /// Peer requests denied by authorization/policy.
    #[serde(default)]
    pub peer_denied: u64,
    /// Peer fetch failures (timeouts, protocol, offline).
    #[serde(default)]
    pub peer_failures: u64,
    /// Fallbacks from one source to the next.
    #[serde(default)]
    pub peer_fallbacks: u64,
    /// Corrupt/wrong chunks rejected from a peer/upstream.
    #[serde(default)]
    pub corrupt_chunks: u64,
    /// Sources placed in quarantine/backoff.
    #[serde(default)]
    pub quarantined_chunks: u64,
    /// Upstream HTTP narinfo/NAR requests.
    #[serde(default)]
    pub upstream_http_requests: u64,
    /// Upstream HTTP failures.
    #[serde(default)]
    pub upstream_http_failures: u64,
    /// Completed fetch operations.
    #[serde(default)]
    pub fetches: u64,
    /// Failed fetch operations.
    #[serde(default)]
    pub fetch_failures: u64,
    /// Paths imported via cache fetch.
    #[serde(default)]
    pub imports: u64,
    /// Total imported paths (closure included).
    #[serde(default)]
    pub imported_paths: u64,
    /// Paths skipped because verified present in the local Nix store.
    #[serde(default)]
    pub local_store_skips: u64,
    /// Bytes skipped because present in the local Nix store.
    #[serde(default)]
    pub local_store_bytes_skipped: u64,
    /// Bytes/chunks fetched from Tier 0 peers.
    #[serde(default)]
    pub source_tier0_bytes: u64,
    /// Chunks fetched from Tier 0 peers.
    #[serde(default)]
    pub source_tier0_chunks: u64,
    /// Bytes resumed from local Tier 1 staging.
    #[serde(default)]
    pub source_tier1_bytes: u64,
    /// Chunks resumed from local Tier 1 staging.
    #[serde(default)]
    pub source_tier1_chunks: u64,
    /// Bytes fetched from Tier 1b peer-cache nodes.
    #[serde(default)]
    pub source_tier1b_bytes: u64,
    /// Chunks fetched from Tier 1b peer-cache nodes.
    #[serde(default)]
    pub source_tier1b_chunks: u64,
    /// Bytes fetched from Tier 2 cache nodes.
    #[serde(default)]
    pub source_tier2_bytes: u64,
    /// Chunks fetched from Tier 2 cache nodes.
    #[serde(default)]
    pub source_tier2_chunks: u64,
    /// Bytes fetched from upstream HTTP caches.
    #[serde(default)]
    pub source_upstream_bytes: u64,
    /// Chunks fetched from upstream HTTP caches.
    #[serde(default)]
    pub source_upstream_chunks: u64,
    /// Bytes served to peers from Tier 2 storage.
    #[serde(default)]
    pub tier2_served_bytes: u64,
    /// Chunks served to peers from Tier 2 storage.
    #[serde(default)]
    pub tier2_served_chunks: u64,
    /// Bytes served to peers from Tier 1b peer cache.
    #[serde(default)]
    pub tier1b_served_bytes: u64,
    /// Chunks served to peers from Tier 1b peer cache.
    #[serde(default)]
    pub tier1b_served_chunks: u64,
    /// Tier 1b manifests admitted.
    #[serde(default)]
    pub tier1b_admissions: u64,
    /// Tier 1b manifest evictions.
    #[serde(default)]
    pub tier1b_evictions: u64,
    /// Tier 1b bytes evicted.
    #[serde(default)]
    pub tier1b_evicted_bytes: u64,
    /// Tier 1b quota rejections.
    #[serde(default)]
    pub tier1b_quota_rejects: u64,
    /// Tier 1b manifest hits.
    #[serde(default)]
    pub tier1b_hits: u64,
    /// Tier 1b manifest/chunk misses.
    #[serde(default)]
    pub tier1b_misses: u64,
    /// Per-peer rate-limited cache requests.
    #[serde(default)]
    pub peer_rate_limited: u64,
    /// Per-peer concurrent cache request rejections.
    #[serde(default)]
    pub peer_busy: u64,
    /// Chunks fetched from preferred earlier-wave sources.
    #[serde(default)]
    pub wave_seeding_hits: u64,
    /// Chunks fetched from fallback sources while wave seeding was active.
    #[serde(default)]
    pub wave_seeding_misses: u64,
    /// Counter of fallback reasons keyed by safe fixed reason labels.
    #[serde(default)]
    pub fallback_reasons: BTreeMap<String, u64>,
    /// Prefetch runs.
    #[serde(default)]
    pub prefetch_runs: u64,
    /// Store paths prefetched.
    #[serde(default)]
    pub prefetch_paths: u64,
    /// Chunks fetched/admitted by prefetch.
    #[serde(default)]
    pub prefetch_chunks: u64,
    /// Bytes fetched/admitted by prefetch.
    #[serde(default)]
    pub prefetch_bytes: u64,
    /// Prefetch failures.
    #[serde(default)]
    pub prefetch_failures: u64,
}

impl CachePeerMetrics {
    /// Adds additive counters with saturation.
    pub fn merge(&mut self, delta: &CachePeerMetrics) {
        macro_rules! add {
            ($($field:ident),+ $(,)?) => {
                $(self.$field = self.$field.saturating_add(delta.$field);)+
            };
        }
        add!(
            tier0_exports,
            tier0_served_bytes,
            tier0_served_chunks,
            tier0_failures,
            tier0_denied,
            peer_manifest_requests,
            peer_chunk_requests,
            peer_denied,
            peer_failures,
            peer_fallbacks,
            corrupt_chunks,
            quarantined_chunks,
            upstream_http_requests,
            upstream_http_failures,
            fetches,
            fetch_failures,
            imports,
            imported_paths,
            local_store_skips,
            local_store_bytes_skipped,
            source_tier0_bytes,
            source_tier0_chunks,
            source_tier1_bytes,
            source_tier1_chunks,
            source_tier1b_bytes,
            source_tier1b_chunks,
            source_tier2_bytes,
            source_tier2_chunks,
            source_upstream_bytes,
            source_upstream_chunks,
            tier2_served_bytes,
            tier2_served_chunks,
            tier1b_served_bytes,
            tier1b_served_chunks,
            tier1b_admissions,
            tier1b_evictions,
            tier1b_evicted_bytes,
            tier1b_quota_rejects,
            tier1b_hits,
            tier1b_misses,
            peer_rate_limited,
            peer_busy,
            wave_seeding_hits,
            wave_seeding_misses,
            prefetch_runs,
            prefetch_paths,
            prefetch_chunks,
            prefetch_bytes,
            prefetch_failures,
        );
        for (reason, count) in &delta.fallback_reasons {
            let entry = self.fallback_reasons.entry(reason.clone()).or_insert(0);
            *entry = entry.saturating_add(*count);
        }
    }
}

/// Deterministic Tier 1b eviction policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CachePeerCacheEvictionPolicy {
    /// Evict least-recently-accessed manifests first.
    #[default]
    Lru,
    /// Evict oldest-admitted manifests first.
    Fifo,
}

impl CachePeerCacheEvictionPolicy {
    /// Stable label used in audit/metrics/events.
    pub fn as_str(self) -> &'static str {
        match self {
            CachePeerCacheEvictionPolicy::Lru => "lru",
            CachePeerCacheEvictionPolicy::Fifo => "fifo",
        }
    }
}

/// Runtime snapshot of the optional Tier 1b bounded peer cache (no pins).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerCacheStats {
    /// Whether the Tier 1b peer cache role is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces allowed to be cached/served (default-deny when empty).
    #[serde(default)]
    pub namespaces: Vec<CacheNamespace>,
    /// Configured hard byte quota.
    #[serde(default)]
    pub max_bytes: u64,
    /// Optional filesystem percentage cap.
    #[serde(default)]
    pub max_disk_percent: Option<u8>,
    /// Effective hard quota after applying the percentage cap.
    #[serde(default)]
    pub effective_max_bytes: u64,
    /// Bytes currently used (chunks + manifest metadata).
    #[serde(default)]
    pub used_bytes: u64,
    /// Distinct cached chunks.
    #[serde(default)]
    pub chunks: u64,
    /// Cached manifests.
    #[serde(default)]
    pub manifests: u64,
    /// Eviction policy.
    #[serde(default)]
    pub policy: CachePeerCacheEvictionPolicy,
    /// Per-peer concurrent request cap.
    #[serde(default)]
    pub max_concurrent_requests: u32,
    /// Per-peer request rate cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Per-peer bandwidth cap (0 = unlimited).
    #[serde(default)]
    pub max_bytes_per_sec: u64,
    /// Entry TTL in seconds.
    #[serde(default)]
    pub ttl_secs: u64,
    /// Maximum cached manifests.
    #[serde(default)]
    pub max_manifests: u32,
    /// Manifests admitted.
    #[serde(default)]
    pub admissions: u64,
    /// Manifests evicted (TTL, quota or corruption).
    #[serde(default)]
    pub evictions: u64,
    /// Bytes reclaimed by evictions.
    #[serde(default)]
    pub evicted_bytes: u64,
    /// Quota rejections (fail-closed).
    #[serde(default)]
    pub quota_rejects: u64,
    /// Manifest hit count.
    #[serde(default)]
    pub hits: u64,
    /// Manifest/chunk miss count.
    #[serde(default)]
    pub misses: u64,
    /// Chunks currently being read (eviction skips these).
    #[serde(default)]
    pub active_reads: u64,
    /// Cleanup passes performed.
    #[serde(default)]
    pub cleanup_runs: u64,
    /// Corrupt files detected/quarantined.
    #[serde(default)]
    pub corruptions: u64,
    /// Peak used bytes observed.
    #[serde(default)]
    pub peak_bytes: u64,
}

/// Result of a Tier 1b startup/cleanup/rebuild pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerCacheCleanupReport {
    /// Manifests removed.
    #[serde(default)]
    pub manifests_removed: u64,
    /// Chunks removed.
    #[serde(default)]
    pub chunks_removed: u64,
    /// Bytes reclaimed.
    #[serde(default)]
    pub bytes_reclaimed: u64,
    /// Expired manifests removed by TTL.
    #[serde(default)]
    pub expired_manifests: u64,
    /// Corrupt files quarantined/removed.
    #[serde(default)]
    pub corruptions: u64,
}

/// Per-peer bounded load accounting (safe node-id labels only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerLoadStatus {
    /// Peer node id.
    pub node_id: NodeId,
    /// Active authorized requests at snapshot time.
    #[serde(default)]
    pub active_requests: u32,
    /// Effective per-peer concurrent request cap.
    #[serde(default)]
    pub max_concurrent_requests: u32,
    /// Requests rejected by per-peer rate limiting.
    #[serde(default)]
    pub rate_limited: u64,
    /// Requests rejected by per-peer concurrency caps.
    #[serde(default)]
    pub busy: u64,
    /// Authorized requests served.
    #[serde(default)]
    pub requests_served: u64,
    /// Bytes served to this peer.
    #[serde(default)]
    pub bytes_served: u64,
    /// Request failures.
    #[serde(default)]
    pub failures: u64,
}

/// Rollout/seeding state surfaced by status/peers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheSeedingStatus {
    /// Whether earlier-wave source preference is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Configured rollout wave of this node, when any.
    #[serde(default)]
    pub rollout_wave: Option<u32>,
    /// Whether rollback previous-generation preference is active.
    #[serde(default)]
    pub rollback: bool,
    /// Whether earlier-wave preference is enabled.
    #[serde(default)]
    pub wave_preference: bool,
    /// Max chunks assigned to one peer per fetch round.
    #[serde(default)]
    pub max_chunks_per_peer: u32,
    /// Max concurrent chunk streams per peer.
    #[serde(default)]
    pub max_parallel_chunks_per_peer: u32,
    /// Active availability hints loaded at snapshot time.
    #[serde(default)]
    pub availability_hints: u64,
    /// Availability hint TTL in seconds.
    #[serde(default)]
    pub availability_ttl_secs: u64,
    /// Chunks fetched from preferred earlier-wave sources.
    #[serde(default)]
    pub wave_seeding_hits: u64,
    /// Chunks fetched from fallback sources while wave seeding applied.
    #[serde(default)]
    pub wave_seeding_misses: u64,
    /// Hit ratio in basis points when there were any wave-seeding decisions.
    #[serde(default)]
    pub wave_seeding_hit_ratio_bps: Option<u32>,
    /// Whether explicit prefetch policy is enabled.
    #[serde(default)]
    pub prefetch_enabled: bool,
    /// Prefetch-enabled namespaces.
    #[serde(default)]
    pub prefetch_namespaces: Vec<CacheNamespace>,
    /// Whether prefetch may import into the local Nix store.
    #[serde(default)]
    pub prefetch_allow_store: bool,
    /// Whether prefetch may fill the Tier 1b peer cache.
    #[serde(default)]
    pub prefetch_allow_tier1b: bool,
}

/// Prefetch destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CachePrefetchTarget {
    /// Fetch and import into the local Nix store (seed/cache node).
    Store,
    /// Fetch chunks into the bounded Tier 1b peer cache without importing.
    Tier1b,
}

impl CachePrefetchTarget {
    /// Stable label.
    pub fn as_str(self) -> &'static str {
        match self {
            CachePrefetchTarget::Store => "store",
            CachePrefetchTarget::Tier1b => "tier1b",
        }
    }

    /// Parses a CLI/catalog target string.
    pub fn parse(value: &str) -> Result<Self, ArtifactError> {
        match value {
            "store" => Ok(CachePrefetchTarget::Store),
            "tier1b" | "peer-cache" | "peer_cache" => Ok(CachePrefetchTarget::Tier1b),
            other => Err(ArtifactError::InvalidInput(format!(
                "unknown cache prefetch target `{other}` (expected store or tier1b)"
            ))),
        }
    }
}

/// Result of an explicit policy-gated cache prefetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePrefetchReport {
    /// Namespace prefetched.
    pub namespace: CacheNamespace,
    /// Prefetch target.
    pub target: CachePrefetchTarget,
    /// Requested root store paths.
    pub store_paths: Vec<String>,
    /// Manifests resolved/admitted.
    #[serde(default)]
    pub manifests: u64,
    /// Store paths skipped because already verified locally/staged.
    #[serde(default)]
    pub skipped_local: u64,
    /// Chunks fetched from remote/upstream sources.
    #[serde(default)]
    pub chunks_fetched: u64,
    /// Bytes fetched from remote/upstream sources.
    #[serde(default)]
    pub bytes_fetched: u64,
    /// Chunks admitted to the target (Tier 1b).
    #[serde(default)]
    pub chunks_admitted: u64,
    /// Bytes admitted to the target (Tier 1b).
    #[serde(default)]
    pub bytes_admitted: u64,
    /// Paths imported into the local Nix store (store target).
    #[serde(default)]
    pub imported_paths: Vec<String>,
    /// Whether the requested root paths were already present.
    #[serde(default)]
    pub already_present: bool,
    /// Tier 1b evictions triggered during admission.
    #[serde(default)]
    pub evictions: u64,
    /// Staging bytes reclaimed after successful admission/import.
    #[serde(default)]
    pub staging_bytes_reclaimed: u64,
    /// Per-source breakdown.
    #[serde(default)]
    pub sources: Vec<CacheSourceUsage>,
}

/// Runtime status of the Tier 0 local-store serving policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheTier0Status {
    /// Whether Tier 0 on-demand serving is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces allowed to be served from the local store.
    #[serde(default)]
    pub namespaces: Vec<CacheNamespace>,
    /// Whether any local store path in an allowed namespace may be served.
    #[serde(default)]
    pub allow_all_paths: bool,
    /// Configured count of explicitly allowed store paths.
    #[serde(default)]
    pub allowed_store_paths: u64,
    /// Maximum concurrent on-demand NAR exports.
    #[serde(default)]
    pub max_concurrent_exports: u32,
    /// Active exports at snapshot time.
    #[serde(default)]
    pub active_exports: u32,
    /// Per-peer request rate cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    #[serde(default)]
    pub max_bandwidth_bytes_per_sec: u64,
    /// Bounded manifest metadata cache capacity.
    #[serde(default)]
    pub manifest_cache_entries: u32,
    /// Cached manifest metadata entries at snapshot time.
    #[serde(default)]
    pub cached_manifests: u64,
    /// Active temporary GC-root leases.
    #[serde(default)]
    pub gc_root_leases_active: u64,
}

/// Runtime snapshot of the bounded Tier 1 staging cache.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStageStats {
    /// Configured hard byte quota.
    #[serde(default)]
    pub max_bytes: u64,
    /// Optional filesystem percentage cap applied on top of `max_bytes`.
    #[serde(default)]
    pub max_disk_percent: Option<u8>,
    /// Effective hard quota after applying the percentage cap.
    #[serde(default)]
    pub effective_max_bytes: u64,
    /// Staged bytes currently on disk.
    #[serde(default)]
    pub used_bytes: u64,
    /// Bytes reserved for missing chunks of in-flight operations.
    #[serde(default)]
    pub reserved_bytes: u64,
    /// Distinct staged raw chunks.
    #[serde(default)]
    pub chunks: u64,
    /// Active staging operations.
    #[serde(default)]
    pub active_operations: u64,
    /// Maximum concurrent staging transfers allowed.
    #[serde(default)]
    pub max_concurrent_transfers: u32,
    /// Staging entry TTL in seconds.
    #[serde(default)]
    pub ttl_secs: u64,
    /// Periodic cleanup interval in seconds.
    #[serde(default)]
    pub cleanup_interval_secs: u64,
    /// Peak used+reserved bytes observed by this adapter instance.
    #[serde(default)]
    pub peak_bytes: u64,
    /// Cleanup passes performed.
    #[serde(default)]
    pub cleanup_runs: u64,
    /// Chunks removed by TTL cleanup or success purge.
    #[serde(default)]
    pub evicted_chunks: u64,
    /// Bytes removed by TTL cleanup or success purge.
    #[serde(default)]
    pub bytes_evicted: u64,
}

/// Result of a staging cleanup pass.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStageCleanupReport {
    /// Chunks removed.
    pub chunks_removed: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Expired operations released.
    pub expired_operations: u64,
}

/// Result of releasing a successful staging operation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStageRelease {
    /// Chunks removed because only this imported closure referenced them.
    pub chunks_reclaimed: u64,
    /// Bytes reclaimed.
    pub bytes_reclaimed: u64,
    /// Remaining staged bytes across all operations.
    pub remaining_used_bytes: u64,
}

/// One missing raw chunk requirement passed to staging acquisition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheStageChunkNeed {
    /// Raw content hash (BLAKE3-256).
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
}

impl CacheStageChunkNeed {
    /// Validates the chunk need.
    pub fn validate(&self, max_chunk_bytes: u64) -> Result<(), ArtifactError> {
        if self.raw_len == 0 || self.raw_len > max_chunk_bytes {
            return Err(ArtifactError::LimitExceeded(format!(
                "staging chunk length {} is outside 1..={max_chunk_bytes}",
                self.raw_len
            )));
        }
        Ok(())
    }
}

/// Active Tier 1 staging operation lease returned by the staging port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheStageLease {
    /// Operation/lease id.
    pub id: Uuid,
    /// Namespace scope.
    pub namespace: CacheNamespace,
    /// Lease expiry.
    pub expires_at: Timestamp,
    /// Chunks already present in staging and claimed by this operation.
    pub available_chunks: Vec<ArtifactHash>,
    /// Bytes reserved for chunks not yet staged.
    pub reserved_bytes: u64,
}

/// Lease representing a temporary Nix GC root held for an export/import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheGcRootLease {
    /// Unique lease id.
    pub lease_id: Uuid,
    /// Store path protected by the root.
    pub store_path: String,
    /// Symlink path under the adapter-owned GC-root lease directory.
    pub link_path: PathBuf,
    /// Acquisition time.
    pub acquired_at: Timestamp,
}

/// Result of scanning/chunking an uncompressed NAR file without storing chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheNarScan {
    /// SHA-256 of the raw NAR.
    pub nar_hash: NixSha256,
    /// Size of the raw NAR.
    pub nar_size: u64,
    /// Deterministic chunks in order.
    pub chunks: Vec<NarChunk>,
}

/// Outcome of importing one cache manifest's raw NAR into the local Nix store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheImportOutcome {
    /// Imported store path.
    pub root: String,
    /// Paths imported or verified present.
    pub imported_paths: Vec<String>,
    /// Persistent GC root registered for the imported path.
    pub gc_root: String,
    /// Whether the path was already present with matching NAR hash/size.
    pub already_present: bool,
}

/// Configured peer grant and status exposed by the peer directory port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerStatus {
    /// Operator-configured peer name.
    pub name: String,
    /// Peer node id.
    pub node_id: NodeId,
    /// Explicit endpoint/ticket, when configured.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Cache tiers this peer is expected to serve.
    #[serde(default)]
    pub tiers: Vec<CacheTier>,
    /// Explicitly granted cache namespaces.
    #[serde(default)]
    pub namespaces: Vec<CacheNamespace>,
    /// Whether configuration is authoritative (not a TTL hint).
    #[serde(default)]
    pub authoritative: bool,
    /// Whether an explicit endpoint is configured and the entry is usable.
    #[serde(default)]
    pub available: bool,
    /// Per-peer concurrent request cap.
    #[serde(default)]
    pub max_concurrent_requests: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    #[serde(default)]
    pub max_bytes_per_sec: u64,
}

/// Explicit per-peer authorization grant for serving a namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerGrant {
    /// Authorized peer node id.
    pub node_id: NodeId,
    /// Per-peer concurrent request cap.
    pub max_concurrent_requests: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    pub max_bytes_per_sec: u64,
}

/// TTL-bound availability / manifest hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheAvailabilityRecord {
    /// Node advertising availability.
    pub node_id: NodeId,
    /// Namespace scope.
    pub namespace: CacheNamespace,
    /// Store path the hint applies to, when known.
    #[serde(default)]
    pub store_path: Option<String>,
    /// Manifest hash the hint applies to.
    pub manifest_hash: ArtifactHash,
    /// Tier available at the node.
    pub tier: CacheTier,
    /// Expiry time (fail-closed at `now >= expires_at`).
    pub expires_at: Timestamp,
    /// Optional remaining capacity hint in bytes.
    #[serde(default)]
    pub capacity_hint: Option<u64>,
    /// Whether the hint comes from explicit authoritative configuration.
    #[serde(default)]
    pub authoritative: bool,
    /// Advisory rollout wave of the publishing node.
    #[serde(default)]
    pub rollout_wave: Option<u32>,
    /// Advisory marker for a retained previous-generation path (rollback).
    #[serde(default)]
    pub previous_generation: bool,
}

impl CacheAvailabilityRecord {
    /// Validates identifiers and store path, if present.
    pub fn validate(&self) -> Result<(), ArtifactError> {
        self.namespace.validate()?;
        if let Some(path) = &self.store_path {
            validate_nix_store_path(path)?;
        }
        if !self.tier.is_peer_servable() {
            return Err(ArtifactError::InvalidInput(
                "availability tier must be Tier 0, Tier 1b or Tier 2".into(),
            ));
        }
        Ok(())
    }

    /// Whether the record expired at `now`.
    pub fn is_expired(&self, now: Timestamp) -> bool {
        now >= self.expires_at
    }
}

/// Bounded TTL table of availability/manifest hints.
///
/// Explicitly configured peers are modeled as authoritative; observed hints
/// expire fail-closed. Entries are deterministic and bounded by entry count.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheAvailabilityTable {
    max_entries: usize,
    records: Vec<CacheAvailabilityRecord>,
}

impl CacheAvailabilityTable {
    /// Builds a bounded table.
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            records: Vec::new(),
        }
    }

    /// Number of table slots currently used.
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the table is empty.
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Records/replaces a hint, pruning expired entries and evicting the
    /// soonest-expiring entry when the bound would be exceeded.
    pub fn record(
        &mut self,
        record: CacheAvailabilityRecord,
        now: Timestamp,
    ) -> Result<(), ArtifactError> {
        record.validate()?;
        if record.is_expired(now) {
            return Err(ArtifactError::InvalidInput(
                "availability record must not already be expired".into(),
            ));
        }
        self.expire(now);
        let key = (
            record.node_id,
            record.namespace.clone(),
            record.tier,
            record.store_path.clone(),
            record.manifest_hash,
        );
        self.records.retain(|existing| {
            (
                existing.node_id,
                existing.namespace.clone(),
                existing.tier,
                existing.store_path.clone(),
                existing.manifest_hash,
            ) != key
        });
        while self.records.len() >= self.max_entries {
            let Some((index, _)) =
                self.records
                    .iter()
                    .enumerate()
                    .min_by(|(_, left), (_, right)| {
                        left.expires_at
                            .cmp(&right.expires_at)
                            .then_with(|| left.node_id.cmp(&right.node_id))
                            .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
                    })
            else {
                break;
            };
            self.records.swap_remove(index);
        }
        self.records.push(record);
        self.sort();
        Ok(())
    }

    /// Removes expired entries and returns how many were removed.
    pub fn expire(&mut self, now: Timestamp) -> usize {
        let before = self.records.len();
        self.records.retain(|record| !record.is_expired(now));
        before.saturating_sub(self.records.len())
    }

    /// Lists active entries, optionally filtered by namespace/store path.
    pub fn list(
        &mut self,
        now: Timestamp,
        namespace: Option<&CacheNamespace>,
        store_path: Option<&str>,
    ) -> Vec<CacheAvailabilityRecord> {
        self.expire(now);
        self.records
            .iter()
            .filter(|record| {
                namespace.is_none_or(|namespace| &record.namespace == namespace)
                    && store_path.is_none_or(|path| record.store_path.as_deref() == Some(path))
            })
            .cloned()
            .collect()
    }

    /// Records an advisory hint with fail-closed TTL clamping: already
    /// expired hints are rejected and hints claiming an expiry beyond
    /// `max_ttl_secs` from local `now` are clamped (clock-skew safety).
    pub fn record_clamped(
        &mut self,
        mut record: CacheAvailabilityRecord,
        now: Timestamp,
        max_ttl_secs: u64,
    ) -> Result<(), ArtifactError> {
        record.validate()?;
        if record.is_expired(now) {
            return Err(ArtifactError::InvalidInput(
                "availability record must not already be expired".into(),
            ));
        }
        let max_ttl = i64::try_from(max_ttl_secs).unwrap_or(i64::MAX);
        if max_ttl <= 0 {
            return Err(ArtifactError::InvalidInput(
                "availability max TTL must be greater than zero".into(),
            ));
        }
        let cap = now + chrono::Duration::seconds(max_ttl);
        if record.expires_at > cap {
            record.expires_at = cap;
        }
        self.record(record, now)
    }

    /// Merges an advisory hint batch, skipping invalid/expired records instead
    /// of failing the whole fetch. Returns the number accepted.
    pub fn merge_hints(
        &mut self,
        hints: &[CacheAvailabilityRecord],
        now: Timestamp,
        max_ttl_secs: u64,
    ) -> usize {
        let mut accepted = 0;
        for hint in hints {
            if self.record_clamped(hint.clone(), now, max_ttl_secs).is_ok() {
                accepted += 1;
            }
        }
        accepted
    }

    /// Removes every hint for a node (revocation / offline fail-closed).
    pub fn purge_node(&mut self, node_id: &NodeId) -> usize {
        let before = self.records.len();
        self.records.retain(|record| &record.node_id != node_id);
        before.saturating_sub(self.records.len())
    }

    fn sort(&mut self) {
        self.records.sort_by(|left, right| {
            left.namespace
                .cmp(&right.namespace)
                .then_with(|| left.store_path.cmp(&right.store_path))
                .then_with(|| left.tier.cmp(&right.tier))
                .then_with(|| left.node_id.cmp(&right.node_id))
                .then_with(|| left.manifest_hash.cmp(&right.manifest_hash))
                .then_with(|| left.expires_at.cmp(&right.expires_at))
        });
    }
}

/// Cache peer manifest query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerManifestQuery {
    /// Request identifier.
    pub request_id: String,
    /// Namespace requested.
    pub namespace: CacheNamespace,
    /// Store path requested.
    pub store_path: String,
    /// Optional derivation store path hint for policy-gated build-through on
    /// a cache miss.
    pub deriver: Option<String>,
}

/// Authorized response for a peer manifest query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerManifestData {
    /// Request identifier echoed from the query.
    pub request_id: String,
    /// Namespace of the manifest.
    pub namespace: CacheNamespace,
    /// Store path of the manifest.
    pub store_path: String,
    /// Canonical manifest.
    pub manifest: StorePathManifest,
    /// Canonical manifest bytes hash.
    pub manifest_hash: ArtifactHash,
    /// Tier that served the manifest.
    pub tier: CacheTier,
}

/// Cache peer chunk query for indices of an authorized manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerChunkQuery {
    /// Request identifier.
    pub request_id: String,
    /// Namespace requested.
    pub namespace: CacheNamespace,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Requested chunk indices; empty requests all chunks.
    pub chunks: Vec<u32>,
}

/// One raw chunk returned by a peer/server stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerChunkData {
    /// Request identifier.
    pub request_id: String,
    /// Namespace of the authorized manifest.
    pub namespace: CacheNamespace,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Chunk index in the manifest.
    pub chunk_index: u32,
    /// Raw chunk BLAKE3 content hash.
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
    /// Raw chunk bytes.
    pub data: Vec<u8>,
}

/// Terminal marker for a chunk stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePeerChunkEndData {
    /// Request identifier.
    pub request_id: String,
    /// Chunks sent.
    pub chunks_sent: u32,
    /// Raw bytes sent.
    pub bytes_sent: u64,
}

/// One source used while fetching a closure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheSourceUsage {
    /// Tier/source class.
    pub tier: CacheTier,
    /// Peer node id when the source was a peer.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Chunks fetched from this source.
    pub chunks: u64,
    /// Bytes fetched from this source.
    pub bytes: u64,
}

/// Result of a client-side cache fetch/import.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheFetchReport {
    /// Namespace fetched.
    pub namespace: CacheNamespace,
    /// Root store path requested.
    pub store_path: String,
    /// Resolved manifest hash, when a manifest was required/resolved.
    #[serde(default)]
    pub manifest_hash: Option<ArtifactHash>,
    /// Root NAR SHA-256.
    pub nar_hash: NixSha256,
    /// Root NAR size.
    pub nar_size: u64,
    /// Complete closure paths resolved for the request.
    #[serde(default)]
    pub closure_paths: Vec<String>,
    /// Whether the root was already verified present in the local store.
    pub already_present: bool,
    /// Unique chunks across imported manifests.
    pub chunks_total: u64,
    /// Chunks resumed from local Tier 1 staging.
    pub chunks_from_staging: u64,
    /// Bytes resumed from local Tier 1 staging.
    pub bytes_from_staging: u64,
    /// Chunks fetched from remote/upstream sources.
    pub chunks_fetched: u64,
    /// Bytes fetched from remote/upstream sources.
    pub bytes_fetched: u64,
    /// Paths skipped because verified present locally.
    pub local_store_skips: u64,
    /// Bytes skipped because verified present locally.
    pub bytes_skipped_local: u64,
    /// Paths imported into the local Nix store.
    pub imported_paths: Vec<String>,
    /// GC root path for the imported root, when imported.
    #[serde(default)]
    pub gc_root: Option<String>,
    /// Tier 1 bytes reclaimed after successful import.
    pub staging_bytes_reclaimed: u64,
    /// Chunks reclaimed after successful import.
    pub staging_chunks_reclaimed: u64,
    /// Per-source fetch breakdown.
    #[serde(default)]
    pub sources: Vec<CacheSourceUsage>,
}

/// Status listing for peers, tiers, quotas and source metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeersReport {
    /// Namespace scope.
    pub namespace: CacheNamespace,
    /// Configured trusted peers and grants.
    #[serde(default)]
    pub peers: Vec<CachePeerStatus>,
    /// Active TTL-bound availability/manifest hints.
    #[serde(default)]
    pub availability: Vec<CacheAvailabilityRecord>,
    /// Tier 0 runtime status.
    #[serde(default)]
    pub tier0: CacheTier0Status,
    /// Tier 1 runtime status.
    #[serde(default)]
    pub staging: CacheStageStats,
    /// Tier 1b bounded peer-cache runtime status.
    #[serde(default)]
    pub tier1b: CachePeerCacheStats,
    /// Rollout/seeding state.
    #[serde(default)]
    pub seeding: CacheSeedingStatus,
    /// Per-peer bounded load status.
    #[serde(default)]
    pub load: Vec<CachePeerLoadStatus>,
    /// Namespace quota.
    pub quota: CacheQuota,
    /// Namespace metrics including peer/tier counters.
    #[serde(default)]
    pub metrics: CacheMetrics,
}

/// Validation helper for a manifest hash in a peer request.
pub fn validate_manifest_hash(value: &ArtifactHash) -> Result<(), ArtifactError> {
    let _ = value.as_bytes();
    Ok(())
}

/// Validates a peer manifest query shape.
pub fn validate_peer_manifest_query(query: &CachePeerManifestQuery) -> Result<(), ArtifactError> {
    validate_label("request_id", &query.request_id)?;
    query.namespace.validate()?;
    validate_nix_store_path(&query.store_path)?;
    if let Some(deriver) = &query.deriver {
        crate::cache::keys::validate_derivation_path(deriver)?;
    }
    Ok(())
}

/// Validates a peer chunk query shape and bounds.
pub fn validate_peer_chunk_query(query: &CachePeerChunkQuery) -> Result<(), ArtifactError> {
    validate_label("request_id", &query.request_id)?;
    query.namespace.validate()?;
    validate_nix_store_path(&query.store_path)?;
    validate_manifest_hash(&query.manifest_hash)?;
    if query.chunks.len() > 100_000 {
        return Err(ArtifactError::LimitExceeded(
            "peer chunk query exceeds 100000 indices".into(),
        ));
    }
    Ok(())
}

/// Validates a peer chunk payload against the manifest chunk metadata.
pub fn validate_peer_chunk_data(
    data: &CachePeerChunkData,
    max_chunk_bytes: u64,
) -> Result<(), ArtifactError> {
    validate_label("request_id", &data.request_id)?;
    data.namespace.validate()?;
    validate_nix_store_path(&data.store_path)?;
    validate_manifest_hash(&data.manifest_hash)?;
    if data.raw_len == 0 || data.raw_len > max_chunk_bytes {
        return Err(ArtifactError::LimitExceeded(format!(
            "peer chunk raw_len {} is outside 1..={max_chunk_bytes}",
            data.raw_len
        )));
    }
    if data.data.len() as u64 != data.raw_len {
        return Err(ArtifactError::HashMismatch {
            expected: format!("{} bytes", data.raw_len),
            actual: format!("{} bytes", data.data.len()),
        });
    }
    let actual = ArtifactHash::of_bytes(&data.data);
    if actual != data.content_hash {
        return Err(ArtifactError::HashMismatch {
            expected: data.content_hash.to_hex(),
            actual: actual.to_hex(),
        });
    }
    Ok(())
}

/// Validates a label used in audit/event/metrics details.
pub fn validate_label(field: &str, value: &str) -> Result<(), ArtifactError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(ArtifactError::InvalidInput(format!(
            "{field} must be a bounded token without whitespace"
        )));
    }
    Ok(())
}

/// Ensures a chunk returned by a peer matches the manifest chunk descriptor.
pub fn verify_chunk_against_manifest(
    chunk: &NarChunk,
    index: u32,
    data: &CachePeerChunkData,
    max_chunk_bytes: u64,
) -> Result<(), ArtifactError> {
    validate_peer_chunk_data(data, max_chunk_bytes)?;
    if data.chunk_index != index {
        return Err(ArtifactError::InvalidInput(format!(
            "peer chunk index {} does not match requested index {index}",
            data.chunk_index
        )));
    }
    if data.content_hash != chunk.content_hash || data.raw_len != chunk.raw_len {
        return Err(ArtifactError::HashMismatch {
            expected: format!("{} / {} bytes", chunk.content_hash, chunk.raw_len),
            actual: format!("{} / {} bytes", data.content_hash, data.raw_len),
        });
    }
    Ok(())
}

/// Validates a parsed upstream narinfo against a loaded manifest.
pub fn validate_upstream_narinfo(
    info: &NarInfo,
    manifest: &StorePathManifest,
    limits: &CacheLimits,
) -> Result<(), ArtifactError> {
    info.validate(limits)?;
    if info.store_path != manifest.store_path {
        return Err(ArtifactError::InvalidInput(
            "upstream narinfo store path mismatch".into(),
        ));
    }
    if info.nar_hash != manifest.nar_hash || info.nar_size != manifest.nar_size {
        return Err(ArtifactError::HashMismatch {
            expected: format!("{} / {} bytes", manifest.nar_hash, manifest.nar_size),
            actual: format!("{} / {} bytes", info.nar_hash, info.nar_size),
        });
    }
    let references: Vec<String> = manifest.reference_basenames()?;
    if info.references != references {
        return Err(ArtifactError::InvalidInput(
            "upstream narinfo references do not match manifest".into(),
        ));
    }
    if info.deriver != manifest.deriver_basename()? {
        return Err(ArtifactError::InvalidInput(
            "upstream narinfo deriver does not match manifest".into(),
        ));
    }
    if info.ca != manifest.ca {
        return Err(ArtifactError::InvalidInput(
            "upstream narinfo CA field does not match manifest".into(),
        ));
    }
    Ok(())
}

/// Builds a manifest from a scanned NAR and metadata, without signing it.
#[allow(clippy::too_many_arguments)]
pub fn manifest_from_nar_scan(
    store_path: String,
    scan: &CacheNarScan,
    chunking: &str,
    references: Vec<String>,
    deriver: Option<String>,
    ca: Option<String>,
    sigs: Vec<String>,
    provenance: crate::store_path::StorePathProvenance,
    serving_node_id: Option<NodeId>,
    created_at: Timestamp,
) -> StorePathManifest {
    let mut manifest = crate::cache::model::new_cache_manifest(
        store_path,
        scan.nar_hash,
        scan.nar_size,
        crate::cache::model::ChunkingSpec::parse(chunking).unwrap_or_default(),
        scan.chunks.clone(),
        references,
        deriver,
        ca,
        sigs,
        provenance,
        serving_node_id,
        created_at,
    );
    manifest.chunking = chunking.to_string();
    manifest
}

/// Normalizes a unique chunk need list for staging acquisition.
pub fn unique_stage_needs(
    manifests: &[&StorePathManifest],
) -> Result<Vec<CacheStageChunkNeed>, ArtifactError> {
    let mut map: BTreeMap<ArtifactHash, u64> = BTreeMap::new();
    for manifest in manifests {
        for chunk in &manifest.chunks {
            if let Some(existing) = map.get(&chunk.content_hash) {
                if *existing != chunk.raw_len {
                    return Err(ArtifactError::InvalidInput(
                        "same chunk hash has conflicting raw lengths".into(),
                    ));
                }
            } else {
                map.insert(chunk.content_hash, chunk.raw_len);
            }
        }
    }
    Ok(map
        .into_iter()
        .map(|(content_hash, raw_len)| CacheStageChunkNeed {
            content_hash,
            raw_len,
        })
        .collect())
}

/// Consumes a manifest's chunk map into a sorted unique hash set.
pub fn manifest_chunk_hashes(manifest: &StorePathManifest) -> BTreeSet<ArtifactHash> {
    manifest
        .chunks
        .iter()
        .map(|chunk| chunk.content_hash)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn node_id(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    fn record(node: u8, path: &str, tier: CacheTier, expires: u64) -> CacheAvailabilityRecord {
        CacheAvailabilityRecord {
            node_id: node_id(node),
            namespace: CacheNamespace::default(),
            store_path: Some(path.to_string()),
            manifest_hash: ArtifactHash::of_bytes(&[node]),
            tier,
            expires_at: from_unix_secs(expires),
            capacity_hint: None,
            authoritative: false,
            rollout_wave: None,
            previous_generation: false,
        }
    }

    #[test]
    fn availability_table_is_ttl_bounded_and_deterministic() {
        let mut table = CacheAvailabilityTable::new(2);
        let now = from_unix_secs(100);
        let path_a = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-a";
        let path_b = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-b";
        let path_c = "/nix/store/2123456789abcdfghijklmnpqrsvwxyz-c";
        table
            .record(record(1, path_a, CacheTier::Tier0, 200), now)
            .unwrap();
        table
            .record(record(2, path_b, CacheTier::Tier2, 300), now)
            .unwrap();
        assert_eq!(table.len(), 2);
        // Third record evicts the soonest-expiring entry.
        table
            .record(record(3, path_c, CacheTier::Tier0, 400), now)
            .unwrap();
        assert_eq!(table.len(), 2);
        assert!(table.list(now, None, Some(path_a)).is_empty());
        assert_eq!(table.list(now, None, None).len(), 2);
        // Expiry is fail-closed at the exact timestamp.
        assert_eq!(table.expire(from_unix_secs(300)), 1);
        assert!(table.list(from_unix_secs(500), None, None).is_empty());
        // Already-expired records are rejected.
        assert!(table
            .record(record(4, path_a, CacheTier::Tier0, 50), now)
            .is_err());
        // Tier 1 internal staging is not advertisement-servable.
        assert!(table
            .record(record(5, path_a, CacheTier::Tier1, 500), now)
            .is_err());
    }

    #[test]
    fn availability_accepts_tier1b_and_clamps_clock_skew() {
        let mut table = CacheAvailabilityTable::new(8);
        let now = from_unix_secs(100);
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let mut hint = record(1, path, CacheTier::Tier1b, 100_000);
        hint.rollout_wave = Some(1);
        table.record_clamped(hint, now, 300).unwrap();
        let listed = table.list(now, None, Some(path));
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].tier, CacheTier::Tier1b);
        assert_eq!(listed[0].rollout_wave, Some(1));
        // The far-future expiry was clamped fail-closed to now + 300.
        assert_eq!(listed[0].expires_at, from_unix_secs(400));
        assert!(table.list(from_unix_secs(400), None, None).is_empty());
        // Already expired hints are rejected.
        assert!(table
            .record_clamped(record(2, path, CacheTier::Tier0, 50), now, 300)
            .is_err());
        // Revocation/offline purge removes only that node's hints.
        table
            .record_clamped(record(1, path, CacheTier::Tier0, 200), now, 300)
            .unwrap();
        table
            .record_clamped(record(2, path, CacheTier::Tier0, 200), now, 300)
            .unwrap();
        let node1 = node_id(1);
        assert_eq!(table.purge_node(&node1), 1);
        assert_eq!(table.len(), 1);
    }

    #[test]
    fn chunk_validation_rejects_wrong_hash_length_and_index() {
        let data = b"payload";
        let hash = ArtifactHash::of_bytes(data);
        let chunk = NarChunk {
            content_hash: hash,
            offset: 0,
            raw_len: data.len() as u64,
        };
        let valid = CachePeerChunkData {
            request_id: "req".into(),
            namespace: CacheNamespace::default(),
            store_path: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            manifest_hash: ArtifactHash::of_bytes(b"manifest"),
            chunk_index: 0,
            content_hash: hash,
            raw_len: data.len() as u64,
            data: data.to_vec(),
        };
        verify_chunk_against_manifest(&chunk, 0, &valid, 1024).unwrap();
        let mut wrong_hash = valid.clone();
        wrong_hash.content_hash = ArtifactHash::of_bytes(b"other");
        assert!(verify_chunk_against_manifest(&chunk, 0, &wrong_hash, 1024).is_err());
        let mut wrong_index = valid.clone();
        wrong_index.chunk_index = 1;
        assert!(verify_chunk_against_manifest(&chunk, 0, &wrong_index, 1024).is_err());
        let mut too_big = valid;
        too_big.raw_len = 2048;
        assert!(verify_chunk_against_manifest(&chunk, 0, &too_big, 1024).is_err());
    }

    #[test]
    fn peer_metrics_merge_is_saturating_and_flat() {
        let mut left = CachePeerMetrics {
            tier0_served_bytes: u64::MAX - 1,
            ..Default::default()
        };
        let right = CachePeerMetrics {
            tier0_served_bytes: 10,
            fetch_failures: 2,
            ..Default::default()
        };
        left.merge(&right);
        assert_eq!(left.tier0_served_bytes, u64::MAX);
        assert_eq!(left.fetch_failures, 2);
    }
}
