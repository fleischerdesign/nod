//! Strict `[cache]` section of the node configuration (`node.toml` / NixOS
//! module). Defaults are safe: the cache is disabled and the HTTP listener is
//! off by default.

use std::collections::BTreeSet;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::{parse_nix_public_key, validate_nix_store_path};
use crate::cache::keys::{validate_derivation_path, validate_key_name};
use crate::cache::model::{
    CacheCompression, CacheLimits, CacheNamespace, CacheNamespaceRecord, CacheQuota,
    CacheTrustPolicy, ChunkPoolMode, ChunkingSpec, ConflictPolicy, ProofOfPossessionPolicy,
    DEFAULT_MAX_CACHE_CHUNKS, DEFAULT_MAX_CACHE_CHUNK_BYTES, DEFAULT_MAX_CACHE_CLOSURE_PATHS,
    DEFAULT_MAX_CACHE_MANIFEST_BYTES, DEFAULT_MAX_NARINFO_BYTES, DEFAULT_MAX_NAR_BYTES,
};
use crate::cache::peer::CachePeerCacheEvictionPolicy;
use crate::cache::storage::CacheStorageConfig;
use crate::capability::NodeCapabilityId;
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::node_config::{HttpCacheConfig, StateConfig};
use crate::time::Timestamp;

/// Default upload transaction TTL (1 hour).
pub const DEFAULT_CACHE_UPLOAD_TXN_TTL_SECS: u64 = 3600;
/// Default GC grace period (24 hours).
pub const DEFAULT_CACHE_GC_GRACE_SECS: u64 = 24 * 60 * 60;
/// Default quota bytes (10 GiB).
pub const DEFAULT_CACHE_QUOTA_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// Default Tier 1 staging byte quota (256 MiB).
pub const DEFAULT_CACHE_STAGE_MAX_BYTES: u64 = 256 * 1024 * 1024;
/// Default Tier 1 staging TTL (1 hour).
pub const DEFAULT_CACHE_STAGE_TTL_SECS: u64 = 3600;
/// Default Tier 1 periodic cleanup interval (30 seconds).
pub const DEFAULT_CACHE_STAGE_CLEANUP_SECS: u64 = 30;
/// Default parallel chunk requests per fetch source.
pub const DEFAULT_CACHE_FETCH_PARALLEL_CHUNKS: u32 = 8;
/// Default parallel source/hedge budget for one fetch.
pub const DEFAULT_CACHE_FETCH_PARALLEL_SOURCES: u32 = 2;
/// Default availability/manifest hint TTL (5 minutes).
pub const DEFAULT_CACHE_AVAILABILITY_TTL_SECS: u64 = 300;
/// Default peer/upstream request timeout.
pub const DEFAULT_CACHE_REQUEST_TIMEOUT_SECS: u64 = 30;
/// Default failed-source quarantine backoff.
pub const DEFAULT_CACHE_QUARANTINE_SECS: u64 = 60;
/// Default per-peer concurrent request cap when not overridden.
pub const DEFAULT_CACHE_PEER_CONCURRENCY: u32 = 8;
/// Default Tier 1b peer-cache hard byte quota (1 GiB).
pub const DEFAULT_CACHE_PEER_CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Default Tier 1b entry TTL (24 hours).
pub const DEFAULT_CACHE_PEER_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
/// Default Tier 1b manifest bound.
pub const DEFAULT_CACHE_PEER_CACHE_MAX_MANIFESTS: u32 = 4096;
/// Default Tier 1b per-peer concurrent request cap.
pub const DEFAULT_CACHE_PEER_CACHE_CONCURRENCY: u32 = 8;
/// Default seeding chunks assigned to one peer per round.
pub const DEFAULT_CACHE_SEEDING_MAX_CHUNKS_PER_PEER: u32 = 64;
/// Default seeding concurrent chunk streams per peer.
pub const DEFAULT_CACHE_SEEDING_PARALLEL_CHUNKS_PER_PEER: u32 = 4;
/// Default prefetch root path bound per run.
pub const DEFAULT_CACHE_PREFETCH_MAX_PATHS: u32 = 256;
/// Default build-through concurrent build cap.
pub const DEFAULT_CACHE_BUILD_THROUGH_MAX_CONCURRENCY: u32 = 2;
/// Default build-through timeout (10 minutes).
pub const DEFAULT_CACHE_BUILD_THROUGH_TIMEOUT_SECS: u64 = 600;
/// Default build-through negative-cache TTL (60 seconds).
pub const DEFAULT_CACHE_BUILD_THROUGH_NEGATIVE_TTL_SECS: u64 = 60;
/// Default build-through negative-cache entry bound.
pub const DEFAULT_CACHE_BUILD_THROUGH_NEGATIVE_MAX_ENTRIES: u32 = 256;
/// Default build-through closure traversal recursion budget.
pub const DEFAULT_CACHE_BUILD_THROUGH_RECURSION_BUDGET: u32 = 32;

/// Strict `[cache]` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Whether the cache engine and its capabilities are enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Namespace served/used by default.
    #[serde(default = "default_namespace")]
    pub namespace: String,
    /// Cache storage root (defaults to `<state.shared>/cache`).
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// Chunk pool isolation (`isolated` default, `shared` opt-in).
    #[serde(default)]
    pub chunk_pool: ChunkPoolMode,
    /// At-rest chunk compression (`zstd` default, `none`).
    #[serde(default)]
    pub compression: CacheCompression,
    /// Zstd level for chunks (1..=22; default 3).
    #[serde(default = "default_compression_level")]
    pub compression_level: Option<i32>,
    /// Default HTTP NAR variant compression (`zstd` default, `none`).
    #[serde(default)]
    pub default_compression: CacheCompression,
    /// Pending upload transaction TTL in seconds.
    #[serde(default = "default_upload_ttl")]
    pub upload_txn_ttl_secs: u64,
    /// GC grace period in seconds.
    #[serde(default = "default_gc_grace")]
    pub gc_grace_secs: u64,
    /// Bounded Tier 1 ephemeral staging configuration.
    #[serde(default)]
    pub stage: CacheStageConfig,
    /// Client-side peer/upstream fetch configuration.
    #[serde(default)]
    pub fetch: CacheFetchConfig,
    /// Optional Tier 1b bounded peer-cache role (`[cache.peer]`).
    #[serde(default)]
    pub peer: CachePeerCacheConfig,
    /// Rollout-aware peer seeding preference hints (`[cache.seeding]`).
    #[serde(default)]
    pub seeding: CacheSeedingConfig,
    /// Explicit policy-gated prefetch destination rules (`[cache.prefetch]`).
    #[serde(default)]
    pub prefetch: CachePrefetchConfig,
    /// Active Nix signing key file paths (mode 0600; required for server-side
    /// signing).
    #[serde(default)]
    pub signing_key_paths: Vec<PathBuf>,
    /// Primary/overlap key selection for server-side signing rotation.
    #[serde(default)]
    pub signing: CacheSigningConfig,
    /// Optional policy-gated build-through on cache misses (`[cache.build_through]`).
    #[serde(default)]
    pub build_through: CacheBuildThroughConfig,
    /// Optional explicit upstream HTTP binary cache base URLs for read-through.
    #[serde(default)]
    pub upstream_http_caches: Vec<HttpCacheConfig>,
    /// FastCDC chunking parameters.
    #[serde(default)]
    pub chunking: CacheChunkingConfig,
    /// Namespace quota.
    #[serde(default)]
    pub quota: CacheQuotaConfig,
    /// Validation/storage bounds.
    #[serde(default)]
    pub limits: CacheLimitsConfig,
    /// Namespace trust/conflict/proof-of-possession policy.
    #[serde(default)]
    pub trust: CacheTrustConfig,
    /// Opt-in HTTP binary-cache listener.
    #[serde(default)]
    pub http: CacheHttpConfig,
    /// Object-storage backend selection (`local` default, optional `s3`).
    #[serde(default)]
    pub storage: CacheStorageConfig,
    /// Periodic scrub/self-heal schedule.
    #[serde(default)]
    pub scrub: CacheScrubConfig,
}

fn default_namespace() -> String {
    crate::cache::model::DEFAULT_CACHE_NAMESPACE.to_string()
}

fn default_compression_level() -> Option<i32> {
    Some(3)
}

fn default_upload_ttl() -> u64 {
    DEFAULT_CACHE_UPLOAD_TXN_TTL_SECS
}

fn default_gc_grace() -> u64 {
    DEFAULT_CACHE_GC_GRACE_SECS
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            namespace: default_namespace(),
            cache_dir: None,
            chunk_pool: ChunkPoolMode::Isolated,
            compression: CacheCompression::Zstd,
            compression_level: default_compression_level(),
            default_compression: CacheCompression::Zstd,
            upload_txn_ttl_secs: DEFAULT_CACHE_UPLOAD_TXN_TTL_SECS,
            gc_grace_secs: DEFAULT_CACHE_GC_GRACE_SECS,
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig::default(),
            peer: CachePeerCacheConfig::default(),
            seeding: CacheSeedingConfig::default(),
            prefetch: CachePrefetchConfig::default(),
            signing_key_paths: Vec::new(),
            signing: CacheSigningConfig::default(),
            build_through: CacheBuildThroughConfig::default(),
            upstream_http_caches: Vec::new(),
            chunking: CacheChunkingConfig::default(),
            quota: CacheQuotaConfig::default(),
            limits: CacheLimitsConfig::default(),
            trust: CacheTrustConfig::default(),
            http: CacheHttpConfig::default(),
            storage: CacheStorageConfig::default(),
            scrub: CacheScrubConfig::default(),
        }
    }
}

impl CacheConfig {
    /// Validates every field and cross-field constraint.
    pub fn validate(&self) -> Result<(), NodError> {
        let _ = self.parsed_namespace()?;
        if let Some(path) = &self.cache_dir {
            validate_absolute_path("cache.cache_dir", path)?;
        }
        if let Some(level) = self.compression_level {
            if !(1..=22).contains(&level) {
                return Err(NodError::config("cache.compression_level must be 1..=22"));
            }
        }
        if self.compression == CacheCompression::None && self.compression_level.is_some() {
            return Err(NodError::config(
                "cache.compression_level must be unset when cache.compression = \"none\"",
            ));
        }
        if self.upload_txn_ttl_secs == 0 {
            return Err(NodError::config(
                "cache.upload_txn_ttl_secs must be greater than zero",
            ));
        }
        let mut key_paths = BTreeSet::new();
        for path in &self.signing_key_paths {
            validate_absolute_path("cache.signing_key_paths", path)?;
            if !key_paths.insert(path.as_path()) {
                return Err(NodError::config(
                    "cache.signing_key_paths contains duplicate paths",
                ));
            }
        }
        let mut upstream_urls = BTreeSet::new();
        for cache in &self.upstream_http_caches {
            cache.validate()?;
            if !upstream_urls.insert(cache.base_url.as_str()) {
                return Err(NodError::config(
                    "cache.upstream_http_caches contains duplicate base_url",
                ));
            }
        }
        let chunking = self.chunking_spec()?;
        let limits = self.limits()?;
        if chunking.max as u64 > limits.max_chunk_bytes {
            return Err(NodError::config(
                "cache.chunking.max must not exceed cache.limits.max_chunk_bytes",
            ));
        }
        self.quota()?;
        self.trust_policy()?;
        self.stage.validate()?;
        self.fetch.validate()?;
        self.peer.validate()?;
        self.seeding.validate()?;
        self.prefetch.validate()?;
        self.signing.validate()?;
        self.build_through.validate()?;
        self.http.validate()?;
        self.storage.validate()?;
        self.scrub.validate()?;
        Ok(())
    }

    /// Parsed namespace identifier.
    pub fn parsed_namespace(&self) -> Result<CacheNamespace, NodError> {
        CacheNamespace::parse(&self.namespace)
            .map_err(|error| NodError::config(format!("cache.namespace: {error}")))
    }

    /// Effective chunking parameters.
    pub fn chunking_spec(&self) -> Result<ChunkingSpec, NodError> {
        let spec = ChunkingSpec {
            min: self.chunking.min,
            avg: self.chunking.avg,
            max: self.chunking.max,
        };
        spec.validate()
            .map_err(|error| NodError::config(format!("cache.chunking: {error}")))?;
        Ok(spec)
    }

    /// Effective storage/validation limits.
    pub fn limits(&self) -> Result<CacheLimits, NodError> {
        let limits = CacheLimits {
            max_nar_bytes: self.limits.max_nar_bytes,
            max_chunk_bytes: self.limits.max_chunk_bytes,
            max_chunks: self.limits.max_chunks as usize,
            max_manifest_bytes: self.limits.max_manifest_bytes as usize,
            max_narinfo_bytes: self.limits.max_narinfo_bytes as usize,
            max_closure_paths: self.limits.max_closure_paths as usize,
        };
        limits
            .validate()
            .map_err(|error| NodError::config(format!("cache.limits: {error}")))?;
        Ok(limits)
    }

    /// Effective namespace quota.
    pub fn quota(&self) -> Result<CacheQuota, NodError> {
        let quota = CacheQuota {
            max_bytes: self.quota.max_bytes,
            max_manifests: self.quota.max_manifests,
            max_chunks: self.quota.max_chunks,
            max_pins: self.quota.max_pins,
        };
        quota
            .validate()
            .map_err(|error| NodError::config(format!("cache.quota: {error}")))?;
        Ok(quota)
    }

    /// Effective namespace trust policy.
    pub fn trust_policy(&self) -> Result<CacheTrustPolicy, NodError> {
        let mut key_names = BTreeSet::new();
        for key in &self.trust.trusted_nix_keys {
            let (name, _) = parse_nix_public_key(key).map_err(|error| {
                NodError::config(format!("cache.trust.trusted_nix_keys: {error}"))
            })?;
            if !key_names.insert(name.clone()) {
                return Err(NodError::config(format!(
                    "cache.trust.trusted_nix_keys contains duplicate key `{name}`"
                )));
            }
        }
        let mut builders = Vec::new();
        for builder in &self.trust.trusted_builders {
            let node_id = NodeId::parse_hex(builder).map_err(|error| {
                NodError::config(format!("cache.trust.trusted_builders: {error}"))
            })?;
            if builders.contains(&node_id) {
                return Err(NodError::config(
                    "cache.trust.trusted_builders contains duplicates",
                ));
            }
            builders.push(node_id);
        }
        let policy = CacheTrustPolicy {
            trusted_nix_keys: self.trust.trusted_nix_keys.clone(),
            trusted_builders: builders,
            require_manifest_signature: self.trust.require_manifest_signature,
            require_nix_signatures: self.trust.require_nix_signatures,
            allow_unsigned: self.trust.allow_unsigned,
            conflict_policy: self.trust.conflict_policy,
            proof_of_possession: self.trust.proof_of_possession,
            require_closure_complete: self.trust.require_closure_complete,
        };
        policy
            .validate()
            .map_err(|error| NodError::config(format!("cache.trust: {error}")))?;
        Ok(policy)
    }

    /// Builds the namespace record persisted in the index.
    pub fn namespace_record(&self, now: Timestamp) -> Result<CacheNamespaceRecord, NodError> {
        let record = CacheNamespaceRecord {
            namespace: self.parsed_namespace()?,
            chunk_pool: self.chunk_pool,
            quota: self.quota()?,
            trust: self.trust_policy()?,
            default_compression: self.default_compression,
            compression_level: self.compression_level,
            created_at: now,
        };
        record
            .validate()
            .map_err(|error| NodError::config(format!("cache namespace: {error}")))?;
        Ok(record)
    }

    /// Resolved cache directory for a state configuration.
    pub fn resolved_cache_dir(&self, state: &StateConfig) -> PathBuf {
        self.cache_dir.clone().unwrap_or_else(|| {
            state
                .shared_dir
                .clone()
                .unwrap_or_else(|| state.root.join("shared"))
                .join("cache")
        })
    }
}

/// `[cache.chunking]` parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheChunkingConfig {
    /// Minimum chunk size.
    #[serde(default = "default_chunk_min")]
    pub min: u32,
    /// Average chunk size (power of two).
    #[serde(default = "default_chunk_avg")]
    pub avg: u32,
    /// Maximum chunk size.
    #[serde(default = "default_chunk_max")]
    pub max: u32,
}

fn default_chunk_min() -> u32 {
    64 * 1024
}

fn default_chunk_avg() -> u32 {
    256 * 1024
}

fn default_chunk_max() -> u32 {
    1024 * 1024
}

impl Default for CacheChunkingConfig {
    fn default() -> Self {
        Self {
            min: default_chunk_min(),
            avg: default_chunk_avg(),
            max: default_chunk_max(),
        }
    }
}

/// `[cache.quota]` hard limits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheQuotaConfig {
    /// Maximum stored bytes.
    #[serde(default = "default_quota_bytes")]
    pub max_bytes: u64,
    /// Maximum active manifests.
    #[serde(default = "default_quota_manifests")]
    pub max_manifests: u64,
    /// Maximum distinct chunks.
    #[serde(default = "default_quota_chunks")]
    pub max_chunks: u64,
    /// Maximum pins.
    #[serde(default = "default_quota_pins")]
    pub max_pins: u64,
}

fn default_quota_bytes() -> u64 {
    DEFAULT_CACHE_QUOTA_BYTES
}

fn default_quota_manifests() -> u64 {
    100_000
}

fn default_quota_chunks() -> u64 {
    1_000_000
}

fn default_quota_pins() -> u64 {
    10_000
}

impl Default for CacheQuotaConfig {
    fn default() -> Self {
        Self {
            max_bytes: default_quota_bytes(),
            max_manifests: default_quota_manifests(),
            max_chunks: default_quota_chunks(),
            max_pins: default_quota_pins(),
        }
    }
}

/// `[cache.limits]` bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheLimitsConfig {
    /// Maximum raw NAR size.
    #[serde(default = "default_max_nar")]
    pub max_nar_bytes: u64,
    /// Maximum chunk size.
    #[serde(default = "default_max_chunk")]
    pub max_chunk_bytes: u64,
    /// Maximum chunks per manifest.
    #[serde(default = "default_max_chunks")]
    pub max_chunks: u32,
    /// Maximum canonical manifest size.
    #[serde(default = "default_max_manifest")]
    pub max_manifest_bytes: u32,
    /// Maximum narinfo document size.
    #[serde(default = "default_max_narinfo")]
    pub max_narinfo_bytes: u32,
    /// Maximum closure references.
    #[serde(default = "default_max_closure")]
    pub max_closure_paths: u32,
}

fn default_max_nar() -> u64 {
    DEFAULT_MAX_NAR_BYTES
}

fn default_max_chunk() -> u64 {
    DEFAULT_MAX_CACHE_CHUNK_BYTES
}

fn default_max_chunks() -> u32 {
    DEFAULT_MAX_CACHE_CHUNKS as u32
}

fn default_max_manifest() -> u32 {
    DEFAULT_MAX_CACHE_MANIFEST_BYTES as u32
}

fn default_max_narinfo() -> u32 {
    DEFAULT_MAX_NARINFO_BYTES as u32
}

fn default_max_closure() -> u32 {
    DEFAULT_MAX_CACHE_CLOSURE_PATHS as u32
}

impl Default for CacheLimitsConfig {
    fn default() -> Self {
        Self {
            max_nar_bytes: default_max_nar(),
            max_chunk_bytes: default_max_chunk(),
            max_chunks: default_max_chunks(),
            max_manifest_bytes: default_max_manifest(),
            max_narinfo_bytes: default_max_narinfo(),
            max_closure_paths: default_max_closure(),
        }
    }
}

/// `[cache.trust]` policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheTrustConfig {
    /// Trusted Nix public keys (`<name>:<base64>`).
    #[serde(default)]
    pub trusted_nix_keys: Vec<String>,
    /// Trusted builder node ids (64 lowercase hex).
    #[serde(default)]
    pub trusted_builders: Vec<String>,
    /// Require a valid node/manifest signature.
    #[serde(default = "default_true")]
    pub require_manifest_signature: bool,
    /// Require a trusted Nix signature on non-CA paths.
    #[serde(default = "default_true")]
    pub require_nix_signatures: bool,
    /// Explicit development-mode bypass for unsigned content.
    #[serde(default)]
    pub allow_unsigned: bool,
    /// Same-path different-NAR conflict policy.
    #[serde(default)]
    pub conflict_policy: ConflictPolicy,
    /// Proof-of-possession policy.
    #[serde(default)]
    pub proof_of_possession: ProofOfPossessionPolicy,
    /// Require references to already exist in the namespace.
    #[serde(default = "default_true")]
    pub require_closure_complete: bool,
}

fn default_true() -> bool {
    true
}

impl Default for CacheTrustConfig {
    fn default() -> Self {
        let policy = CacheTrustPolicy::default();
        Self {
            trusted_nix_keys: Vec::new(),
            trusted_builders: Vec::new(),
            require_manifest_signature: policy.require_manifest_signature,
            require_nix_signatures: policy.require_nix_signatures,
            allow_unsigned: policy.allow_unsigned,
            conflict_policy: policy.conflict_policy,
            proof_of_possession: policy.proof_of_possession,
            require_closure_complete: policy.require_closure_complete,
        }
    }
}

/// `[store.serve]` Tier 0 on-demand serving from the local Nix store.
///
/// Disabled by default and default-deny: peers need explicit namespace grants
/// under `[peers.<name>]` and the namespace must be enabled here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreServeConfig {
    /// Enable Tier 0 on-demand serving from the local Nix store.
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces this node may serve from Tier 0 (required when enabled).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Optional explicit store-path allowlist; empty allows any valid local
    /// store path in an enabled namespace (still authorization-gated).
    #[serde(default)]
    pub allow_store_paths: Vec<String>,
    /// Maximum concurrent on-demand NAR exports/chunk streams.
    #[serde(default = "default_serve_concurrency")]
    pub max_concurrent_exports: u32,
    /// Per-peer request rate cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    #[serde(default)]
    pub max_bandwidth_bytes_per_sec: u64,
    /// Bounded in-memory Tier 0 manifest metadata cache entries.
    #[serde(default = "default_manifest_cache_entries")]
    pub manifest_cache_entries: u32,
    /// Optional absolute temporary directory for Tier 0 export files.
    #[serde(default)]
    pub temp_dir: Option<PathBuf>,
}

fn default_serve_concurrency() -> u32 {
    4
}

fn default_manifest_cache_entries() -> u32 {
    256
}

impl Default for StoreServeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            namespaces: Vec::new(),
            allow_store_paths: Vec::new(),
            max_concurrent_exports: default_serve_concurrency(),
            max_requests_per_sec: 0,
            max_bandwidth_bytes_per_sec: 0,
            manifest_cache_entries: default_manifest_cache_entries(),
            temp_dir: None,
        }
    }
}

impl StoreServeConfig {
    /// Validates Tier 0 serving configuration.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut namespaces = BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = CacheNamespace::parse(namespace)
                .map_err(|error| NodError::config(format!("store.serve.namespaces: {error}")))?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(
                    "store.serve.namespaces contains duplicates",
                ));
            }
        }
        if self.enabled && self.namespaces.is_empty() {
            return Err(NodError::config(
                "store.serve.namespaces must not be empty when store.serve.enabled = true",
            ));
        }
        let mut paths = BTreeSet::new();
        for path in &self.allow_store_paths {
            validate_nix_store_path(path).map_err(|error| {
                NodError::config(format!("store.serve.allow_store_paths: {error}"))
            })?;
            if !paths.insert(path.as_str()) {
                return Err(NodError::config(
                    "store.serve.allow_store_paths contains duplicates",
                ));
            }
        }
        if self.max_concurrent_exports == 0 || self.max_concurrent_exports > 64 {
            return Err(NodError::config(
                "store.serve.max_concurrent_exports must be 1..=64",
            ));
        }
        if self.manifest_cache_entries == 0 || self.manifest_cache_entries > 4096 {
            return Err(NodError::config(
                "store.serve.manifest_cache_entries must be 1..=4096",
            ));
        }
        if let Some(path) = &self.temp_dir {
            validate_absolute_path("store.serve.temp_dir", path)?;
        }
        Ok(())
    }

    /// Parsed enabled namespaces.
    pub fn parsed_namespaces(&self) -> Result<BTreeSet<CacheNamespace>, NodError> {
        self.namespaces
            .iter()
            .map(|value| {
                CacheNamespace::parse(value)
                    .map_err(|error| NodError::config(format!("store.serve.namespaces: {error}")))
            })
            .collect()
    }
}

/// `[cache.stage]` bounded Tier 1 ephemeral staging configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheStageConfig {
    /// Hard staging byte quota.
    #[serde(default = "default_stage_max_bytes")]
    pub max_bytes: u64,
    /// Optional filesystem percentage cap (1..=90) applied on top of bytes.
    #[serde(default)]
    pub max_disk_percent: Option<u8>,
    /// Staging entry TTL in seconds.
    #[serde(default = "default_stage_ttl")]
    pub ttl_secs: u64,
    /// Maximum concurrent staging transfers.
    #[serde(default = "default_stage_concurrency")]
    pub max_concurrent_transfers: u32,
    /// Periodic cleanup interval in seconds.
    #[serde(default = "default_stage_cleanup")]
    pub cleanup_interval_secs: u64,
}

fn default_stage_max_bytes() -> u64 {
    DEFAULT_CACHE_STAGE_MAX_BYTES
}

fn default_stage_ttl() -> u64 {
    DEFAULT_CACHE_STAGE_TTL_SECS
}

fn default_stage_concurrency() -> u32 {
    4
}

fn default_stage_cleanup() -> u64 {
    DEFAULT_CACHE_STAGE_CLEANUP_SECS
}

impl Default for CacheStageConfig {
    fn default() -> Self {
        Self {
            max_bytes: default_stage_max_bytes(),
            max_disk_percent: None,
            ttl_secs: default_stage_ttl(),
            max_concurrent_transfers: default_stage_concurrency(),
            cleanup_interval_secs: default_stage_cleanup(),
        }
    }
}

impl CacheStageConfig {
    /// Validates staging bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.max_bytes == 0 {
            return Err(NodError::config(
                "cache.stage.max_bytes must be greater than zero",
            ));
        }
        if let Some(percent) = self.max_disk_percent {
            if percent == 0 || percent > 90 {
                return Err(NodError::config(
                    "cache.stage.max_disk_percent must be 1..=90",
                ));
            }
        }
        if self.ttl_secs == 0 {
            return Err(NodError::config(
                "cache.stage.ttl_secs must be greater than zero",
            ));
        }
        if self.max_concurrent_transfers == 0 || self.max_concurrent_transfers > 64 {
            return Err(NodError::config(
                "cache.stage.max_concurrent_transfers must be 1..=64",
            ));
        }
        if self.cleanup_interval_secs == 0 {
            return Err(NodError::config(
                "cache.stage.cleanup_interval_secs must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// `[cache.fetch]` client-side peer/upstream fetch and source-selection bounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheFetchConfig {
    /// Maximum concurrent chunk streams per source.
    #[serde(default = "default_fetch_parallel_chunks")]
    pub max_parallel_chunks: u32,
    /// Maximum concurrent sources (hedge budget) for one fetch.
    #[serde(default = "default_fetch_parallel_sources")]
    pub max_parallel_sources: u32,
    /// TTL for availability/manifest hints in seconds.
    #[serde(default = "default_availability_ttl")]
    pub availability_ttl_secs: u64,
    /// Maximum availability hints retained in memory.
    #[serde(default = "default_availability_entries")]
    pub availability_max_entries: u32,
    /// Per-request timeout for peer/upstream manifest/chunk operations.
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
    /// Failed-source quarantine/backoff in seconds.
    #[serde(default = "default_quarantine_secs")]
    pub quarantine_secs: u64,
}

fn default_fetch_parallel_chunks() -> u32 {
    DEFAULT_CACHE_FETCH_PARALLEL_CHUNKS
}

fn default_fetch_parallel_sources() -> u32 {
    DEFAULT_CACHE_FETCH_PARALLEL_SOURCES
}

fn default_availability_ttl() -> u64 {
    DEFAULT_CACHE_AVAILABILITY_TTL_SECS
}

fn default_availability_entries() -> u32 {
    crate::cache::peer::DEFAULT_AVAILABILITY_MAX_ENTRIES
}

fn default_request_timeout() -> u64 {
    DEFAULT_CACHE_REQUEST_TIMEOUT_SECS
}

fn default_quarantine_secs() -> u64 {
    DEFAULT_CACHE_QUARANTINE_SECS
}

impl Default for CacheFetchConfig {
    fn default() -> Self {
        Self {
            max_parallel_chunks: default_fetch_parallel_chunks(),
            max_parallel_sources: default_fetch_parallel_sources(),
            availability_ttl_secs: default_availability_ttl(),
            availability_max_entries: default_availability_entries(),
            request_timeout_secs: default_request_timeout(),
            quarantine_secs: default_quarantine_secs(),
        }
    }
}

impl CacheFetchConfig {
    /// Validates fetch/source-selection bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.max_parallel_chunks == 0 || self.max_parallel_chunks > 64 {
            return Err(NodError::config(
                "cache.fetch.max_parallel_chunks must be 1..=64",
            ));
        }
        if self.max_parallel_sources == 0 || self.max_parallel_sources > 16 {
            return Err(NodError::config(
                "cache.fetch.max_parallel_sources must be 1..=16",
            ));
        }
        if self.availability_ttl_secs == 0 {
            return Err(NodError::config(
                "cache.fetch.availability_ttl_secs must be greater than zero",
            ));
        }
        if self.availability_max_entries == 0 || self.availability_max_entries > 100_000 {
            return Err(NodError::config(
                "cache.fetch.availability_max_entries must be 1..=100000",
            ));
        }
        if self.request_timeout_secs == 0 {
            return Err(NodError::config(
                "cache.fetch.request_timeout_secs must be greater than zero",
            ));
        }
        if self.quarantine_secs == 0 {
            return Err(NodError::config(
                "cache.fetch.quarantine_secs must be greater than zero",
            ));
        }
        Ok(())
    }
}

/// `[cache.peer]` optional Tier 1b bounded, evictable peer-cache role.
///
/// Disabled by default, default-deny namespaces, hard quota with no pins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePeerCacheConfig {
    /// Enable the optional Tier 1b bounded peer-cache role.
    #[serde(default)]
    pub enabled: bool,
    /// Hard byte quota for the peer cache (fail-closed).
    #[serde(default = "default_peer_cache_max_bytes")]
    pub max_bytes: u64,
    /// Optional filesystem percentage cap (1..=90) applied on top of bytes.
    #[serde(default)]
    pub max_disk_percent: Option<u8>,
    /// Namespaces allowed to be cached/served (required when enabled).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Explicit Tier 0 store-path allowlist (cache-only; empty allows any
    /// valid local store path in an authorized namespace grant).
    #[serde(default)]
    pub allow_store_paths: Vec<String>,
    /// Entry TTL in seconds (expired manifests/chunks are evicted).
    #[serde(default = "default_peer_cache_ttl")]
    pub ttl_secs: u64,
    /// Per-peer concurrent request cap.
    #[serde(default = "default_peer_cache_concurrency")]
    pub max_concurrent_requests: u32,
    /// Per-peer request rate cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    #[serde(default)]
    pub max_bytes_per_sec: u64,
    /// Maximum cached manifests.
    #[serde(default = "default_peer_cache_max_manifests")]
    pub max_manifests: u32,
    /// Deterministic admission/eviction policy (no pins ever).
    #[serde(default)]
    pub eviction_policy: CachePeerCacheEvictionPolicy,
}

fn default_peer_cache_max_bytes() -> u64 {
    DEFAULT_CACHE_PEER_CACHE_MAX_BYTES
}

fn default_peer_cache_ttl() -> u64 {
    DEFAULT_CACHE_PEER_CACHE_TTL_SECS
}

fn default_peer_cache_concurrency() -> u32 {
    DEFAULT_CACHE_PEER_CACHE_CONCURRENCY
}

fn default_peer_cache_max_manifests() -> u32 {
    DEFAULT_CACHE_PEER_CACHE_MAX_MANIFESTS
}

impl Default for CachePeerCacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_bytes: default_peer_cache_max_bytes(),
            max_disk_percent: None,
            namespaces: Vec::new(),
            allow_store_paths: Vec::new(),
            ttl_secs: default_peer_cache_ttl(),
            max_concurrent_requests: default_peer_cache_concurrency(),
            max_requests_per_sec: 0,
            max_bytes_per_sec: 0,
            max_manifests: default_peer_cache_max_manifests(),
            eviction_policy: CachePeerCacheEvictionPolicy::Lru,
        }
    }
}

impl CachePeerCacheConfig {
    /// Validates Tier 1b quota/namespaces/caps.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut namespaces = BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = CacheNamespace::parse(namespace)
                .map_err(|error| NodError::config(format!("cache.peer.namespaces: {error}")))?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(
                    "cache.peer.namespaces contains duplicates",
                ));
            }
        }
        if self.enabled && self.namespaces.is_empty() {
            return Err(NodError::config(
                "cache.peer.namespaces must not be empty when cache.peer.enabled = true",
            ));
        }
        let mut paths = BTreeSet::new();
        for path in &self.allow_store_paths {
            validate_nix_store_path(path).map_err(|error| {
                NodError::config(format!("cache.peer.allow_store_paths: {error}"))
            })?;
            if !paths.insert(path.as_str()) {
                return Err(NodError::config(
                    "cache.peer.allow_store_paths contains duplicates",
                ));
            }
        }
        if self.max_bytes == 0 {
            return Err(NodError::config(
                "cache.peer.max_bytes must be greater than zero",
            ));
        }
        if let Some(percent) = self.max_disk_percent {
            if percent == 0 || percent > 90 {
                return Err(NodError::config(
                    "cache.peer.max_disk_percent must be 1..=90",
                ));
            }
        }
        if self.ttl_secs == 0 {
            return Err(NodError::config(
                "cache.peer.ttl_secs must be greater than zero",
            ));
        }
        if self.max_concurrent_requests == 0 || self.max_concurrent_requests > 64 {
            return Err(NodError::config(
                "cache.peer.max_concurrent_requests must be 1..=64",
            ));
        }
        if self.max_manifests == 0 || self.max_manifests > 100_000 {
            return Err(NodError::config(
                "cache.peer.max_manifests must be 1..=100000",
            ));
        }
        Ok(())
    }

    /// Parsed enabled namespaces.
    pub fn parsed_namespaces(&self) -> Result<BTreeSet<CacheNamespace>, NodError> {
        self.namespaces
            .iter()
            .map(|value| {
                CacheNamespace::parse(value)
                    .map_err(|error| NodError::config(format!("cache.peer.namespaces: {error}")))
            })
            .collect()
    }
}

/// `[cache.seeding]` rollout-aware source preference hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheSeedingConfig {
    /// Prefer authorized Tier 0 peers from earlier activated rollout waves.
    #[serde(default = "default_true")]
    pub wave_preference: bool,
    /// Configured rollout wave of this node (advisory hint coordinate).
    #[serde(default)]
    pub rollout_wave: Option<u32>,
    /// Rollback window: prefer previous-generation Tier 0 hints, then Tier 2.
    #[serde(default)]
    pub rollback: bool,
    /// Maximum chunks assigned to one peer per fetch round.
    #[serde(default = "default_seeding_max_chunks_per_peer")]
    pub max_chunks_per_peer: u32,
    /// Maximum concurrent chunk streams per peer.
    #[serde(default = "default_seeding_parallel_chunks_per_peer")]
    pub max_parallel_chunks_per_peer: u32,
    /// Publish local Tier 0 availability hints after import/activation.
    #[serde(default = "default_true")]
    pub publish_availability: bool,
}

fn default_seeding_max_chunks_per_peer() -> u32 {
    DEFAULT_CACHE_SEEDING_MAX_CHUNKS_PER_PEER
}

fn default_seeding_parallel_chunks_per_peer() -> u32 {
    DEFAULT_CACHE_SEEDING_PARALLEL_CHUNKS_PER_PEER
}

impl Default for CacheSeedingConfig {
    fn default() -> Self {
        Self {
            wave_preference: true,
            rollout_wave: None,
            rollback: false,
            max_chunks_per_peer: default_seeding_max_chunks_per_peer(),
            max_parallel_chunks_per_peer: default_seeding_parallel_chunks_per_peer(),
            publish_availability: true,
        }
    }
}

impl CacheSeedingConfig {
    /// Validates seeding bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.max_chunks_per_peer == 0 || self.max_chunks_per_peer > 100_000 {
            return Err(NodError::config(
                "cache.seeding.max_chunks_per_peer must be 1..=100000",
            ));
        }
        if self.max_parallel_chunks_per_peer == 0 || self.max_parallel_chunks_per_peer > 64 {
            return Err(NodError::config(
                "cache.seeding.max_parallel_chunks_per_peer must be 1..=64",
            ));
        }
        Ok(())
    }
}

/// `[cache.prefetch]` explicit policy-gated prefetch destination rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachePrefetchConfig {
    /// Enable explicit `cache.prefetch` operations (off by default).
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces where prefetch is allowed (required when enabled).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Allow prefetch to fetch/import into the local Nix store (seed nodes).
    #[serde(default)]
    pub allow_store: bool,
    /// Allow prefetch to fill the Tier 1b peer cache without importing.
    #[serde(default)]
    pub allow_tier1b: bool,
    /// Maximum root paths per prefetch request.
    #[serde(default = "default_prefetch_max_paths")]
    pub max_paths: u32,
}

fn default_prefetch_max_paths() -> u32 {
    DEFAULT_CACHE_PREFETCH_MAX_PATHS
}

impl Default for CachePrefetchConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            namespaces: Vec::new(),
            allow_store: false,
            allow_tier1b: false,
            max_paths: default_prefetch_max_paths(),
        }
    }
}

impl CachePrefetchConfig {
    /// Validates prefetch policy bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut namespaces = BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = CacheNamespace::parse(namespace)
                .map_err(|error| NodError::config(format!("cache.prefetch.namespaces: {error}")))?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(
                    "cache.prefetch.namespaces contains duplicates",
                ));
            }
        }
        if self.enabled && self.namespaces.is_empty() {
            return Err(NodError::config(
                "cache.prefetch.namespaces must not be empty when cache.prefetch.enabled = true",
            ));
        }
        if self.enabled && !self.allow_store && !self.allow_tier1b {
            return Err(NodError::config(
                "cache.prefetch must allow at least one of store or tier1b when enabled",
            ));
        }
        if self.max_paths == 0 || self.max_paths > 4096 {
            return Err(NodError::config(
                "cache.prefetch.max_paths must be 1..=4096",
            ));
        }
        Ok(())
    }

    /// Parsed allowed namespaces.
    pub fn parsed_namespaces(&self) -> Result<BTreeSet<CacheNamespace>, NodError> {
        self.namespaces
            .iter()
            .map(|value| {
                CacheNamespace::parse(value).map_err(|error| {
                    NodError::config(format!("cache.prefetch.namespaces: {error}"))
                })
            })
            .collect()
    }
}

/// `[cache.signing]` primary/overlap signing-key selection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheSigningConfig {
    /// Preferred active signing key id (defaults to the first loaded key).
    #[serde(default)]
    pub primary_key: Option<String>,
    /// Additional active overlap/secondary key ids kept alongside the primary.
    #[serde(default)]
    pub overlap_keys: Vec<String>,
}

impl CacheSigningConfig {
    /// Validates key-name syntax and uniqueness.
    pub fn validate(&self) -> Result<(), NodError> {
        if let Some(primary) = &self.primary_key {
            validate_key_name(primary)
                .map_err(|error| NodError::config(format!("cache.signing.primary_key: {error}")))?;
        }
        let mut seen = BTreeSet::new();
        for key in &self.overlap_keys {
            validate_key_name(key).map_err(|error| {
                NodError::config(format!("cache.signing.overlap_keys: {error}"))
            })?;
            if !seen.insert(key.as_str()) {
                return Err(NodError::config(
                    "cache.signing.overlap_keys contains duplicates",
                ));
            }
            if self.primary_key.as_deref() == Some(key.as_str()) {
                return Err(NodError::config(
                    "cache.signing.overlap_keys must not repeat primary_key",
                ));
            }
        }
        Ok(())
    }

    /// Whether any explicit primary/overlap configuration was supplied.
    pub fn is_configured(&self) -> bool {
        self.primary_key.is_some() || !self.overlap_keys.is_empty()
    }
}

/// One explicitly trusted builder entry for `[cache.build_through]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheBuildBuilderConfig {
    /// Builder node identity (64 lowercase hex Ed25519 public key).
    pub node_id: String,
    /// Explicit Iroh endpoint ticket for the builder.
    pub endpoint: String,
    /// Capabilities required from the builder before dispatch (`exec.build` and
    /// `store.serve` are required for build-through output retrieval).
    #[serde(default = "default_build_builder_capabilities")]
    pub capabilities: Vec<String>,
    /// Namespaces this builder may build for (empty = all build-through namespaces).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Per-builder concurrent build cap (`None` uses global cap).
    #[serde(default)]
    pub max_concurrent_builds: Option<u32>,
    /// Per-builder requests/second cap (0/None = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: Option<u32>,
    /// Per-builder timeout override in seconds.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_build_builder_capabilities() -> Vec<String> {
    vec!["exec.build".to_string(), "store.serve".to_string()]
}

impl CacheBuildBuilderConfig {
    /// Validates identity, endpoint, capabilities, namespaces and caps.
    pub fn validate(&self) -> Result<(), NodError> {
        NodeId::parse_hex(&self.node_id)
            .map_err(|error| NodError::config(format!("cache.build_through.builders: {error}")))?;
        if self.endpoint.is_empty()
            || self.endpoint.len() > 512
            || self
                .endpoint
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(NodError::config(
                "cache.build_through.builders.endpoint must be a bounded ticket token",
            ));
        }
        let mut capabilities = BTreeSet::new();
        for capability in &self.capabilities {
            NodeCapabilityId::parse(capability).map_err(|error| {
                NodError::config(format!(
                    "cache.build_through.builders.capabilities: {error}"
                ))
            })?;
            if !capabilities.insert(capability.as_str()) {
                return Err(NodError::config(
                    "cache.build_through.builders.capabilities contains duplicates",
                ));
            }
        }
        if !capabilities.contains("exec.build") || !capabilities.contains("store.serve") {
            return Err(NodError::config(
                "cache.build_through.builders.capabilities must include `exec.build` and `store.serve`",
            ));
        }
        let mut namespaces = BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = CacheNamespace::parse(namespace).map_err(|error| {
                NodError::config(format!("cache.build_through.builders.namespaces: {error}"))
            })?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(
                    "cache.build_through.builders.namespaces contains duplicates",
                ));
            }
        }
        if let Some(max) = self.max_concurrent_builds {
            if max == 0 || max > 64 {
                return Err(NodError::config(
                    "cache.build_through.builders.max_concurrent_builds must be 1..=64",
                ));
            }
        }
        if let Some(timeout) = self.timeout_secs {
            if timeout == 0 {
                return Err(NodError::config(
                    "cache.build_through.builders.timeout_secs must be greater than zero",
                ));
            }
        }
        Ok(())
    }
}

/// `[cache.build_through]` policy-gated build-through configuration.
///
/// Disabled by default and default-deny: only explicitly configured trusted
/// builders and allowed namespaces may be triggered by an authorized cache miss.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheBuildThroughConfig {
    /// Enable policy-gated build-through on cache misses.
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces allowed to trigger build-through (required when enabled).
    #[serde(default)]
    pub namespaces: Vec<String>,
    /// Explicit trusted builder nodes.
    #[serde(default)]
    pub builders: Vec<CacheBuildBuilderConfig>,
    /// Maximum concurrent builds across all builders.
    #[serde(default = "default_build_concurrency")]
    pub max_concurrent_builds: u32,
    /// Global build-through requests/second cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Build-through timeout in seconds.
    #[serde(default = "default_build_timeout")]
    pub timeout_secs: u64,
    /// Failed-build negative-cache TTL in seconds.
    #[serde(default = "default_build_negative_ttl")]
    pub negative_cache_ttl_secs: u64,
    /// Maximum retained negative-cache entries.
    #[serde(default = "default_build_negative_max")]
    pub negative_cache_max_entries: u32,
    /// Maximum closure traversal depth when verifying built outputs.
    #[serde(default = "default_build_recursion_budget")]
    pub recursion_budget: u32,
    /// Explicit deriver allowlist (empty = any valid deriver under trust policy).
    #[serde(default)]
    pub allowed_derivers: Vec<String>,
    /// Explicit output store-path allowlist (empty = any path under trust policy).
    #[serde(default)]
    pub allowed_store_paths: Vec<String>,
    /// Minimum free cache-storage bytes required before dispatch.
    #[serde(default)]
    pub min_free_bytes: u64,
    /// Sign built outputs with active cache signing keys.
    #[serde(default = "default_true")]
    pub sign_outputs: bool,
}

fn default_build_concurrency() -> u32 {
    DEFAULT_CACHE_BUILD_THROUGH_MAX_CONCURRENCY
}

fn default_build_timeout() -> u64 {
    DEFAULT_CACHE_BUILD_THROUGH_TIMEOUT_SECS
}

fn default_build_negative_ttl() -> u64 {
    DEFAULT_CACHE_BUILD_THROUGH_NEGATIVE_TTL_SECS
}

fn default_build_negative_max() -> u32 {
    DEFAULT_CACHE_BUILD_THROUGH_NEGATIVE_MAX_ENTRIES
}

fn default_build_recursion_budget() -> u32 {
    DEFAULT_CACHE_BUILD_THROUGH_RECURSION_BUDGET
}

impl Default for CacheBuildThroughConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            namespaces: Vec::new(),
            builders: Vec::new(),
            max_concurrent_builds: default_build_concurrency(),
            max_requests_per_sec: 0,
            timeout_secs: default_build_timeout(),
            negative_cache_ttl_secs: default_build_negative_ttl(),
            negative_cache_max_entries: default_build_negative_max(),
            recursion_budget: default_build_recursion_budget(),
            allowed_derivers: Vec::new(),
            allowed_store_paths: Vec::new(),
            min_free_bytes: 0,
            sign_outputs: true,
        }
    }
}

impl CacheBuildThroughConfig {
    /// Validates namespaces, builders, allowlists and bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        let mut namespaces = BTreeSet::new();
        for namespace in &self.namespaces {
            let parsed = CacheNamespace::parse(namespace).map_err(|error| {
                NodError::config(format!("cache.build_through.namespaces: {error}"))
            })?;
            if !namespaces.insert(parsed) {
                return Err(NodError::config(
                    "cache.build_through.namespaces contains duplicates",
                ));
            }
        }
        if self.enabled && self.namespaces.is_empty() {
            return Err(NodError::config(
                "cache.build_through.namespaces must not be empty when cache.build_through.enabled = true",
            ));
        }
        let mut builder_ids = BTreeSet::new();
        for builder in &self.builders {
            builder.validate()?;
            let id = NodeId::parse_hex(&builder.node_id)
                .map_err(|error| NodError::config(error.to_string()))?;
            if !builder_ids.insert(id) {
                return Err(NodError::config(
                    "cache.build_through.builders contains duplicate node_id",
                ));
            }
            for namespace in &builder.namespaces {
                let parsed = CacheNamespace::parse(namespace).map_err(|error| {
                    NodError::config(format!("cache.build_through.builders.namespaces: {error}"))
                })?;
                if !namespaces.contains(&parsed) {
                    return Err(NodError::config(
                        "cache.build_through.builders.namespaces must be allowed by cache.build_through.namespaces",
                    ));
                }
            }
        }
        if self.enabled && self.builders.is_empty() {
            return Err(NodError::config(
                "cache.build_through.builders must not be empty when cache.build_through.enabled = true",
            ));
        }
        if self.max_concurrent_builds == 0 || self.max_concurrent_builds > 64 {
            return Err(NodError::config(
                "cache.build_through.max_concurrent_builds must be 1..=64",
            ));
        }
        if self.timeout_secs == 0 {
            return Err(NodError::config(
                "cache.build_through.timeout_secs must be greater than zero",
            ));
        }
        if self.negative_cache_ttl_secs == 0 {
            return Err(NodError::config(
                "cache.build_through.negative_cache_ttl_secs must be greater than zero",
            ));
        }
        if self.negative_cache_max_entries == 0 || self.negative_cache_max_entries > 100_000 {
            return Err(NodError::config(
                "cache.build_through.negative_cache_max_entries must be 1..=100000",
            ));
        }
        if self.recursion_budget == 0 || self.recursion_budget > 256 {
            return Err(NodError::config(
                "cache.build_through.recursion_budget must be 1..=256",
            ));
        }
        let mut derivers = BTreeSet::new();
        for deriver in &self.allowed_derivers {
            validate_derivation_path(deriver).map_err(|error| {
                NodError::config(format!("cache.build_through.allowed_derivers: {error}"))
            })?;
            if !derivers.insert(deriver.as_str()) {
                return Err(NodError::config(
                    "cache.build_through.allowed_derivers contains duplicates",
                ));
            }
        }
        let mut paths = BTreeSet::new();
        for path in &self.allowed_store_paths {
            validate_nix_store_path(path).map_err(|error| {
                NodError::config(format!("cache.build_through.allowed_store_paths: {error}"))
            })?;
            if !paths.insert(path.as_str()) {
                return Err(NodError::config(
                    "cache.build_through.allowed_store_paths contains duplicates",
                ));
            }
        }
        Ok(())
    }

    /// Parsed allowed namespaces.
    pub fn parsed_namespaces(&self) -> Result<BTreeSet<CacheNamespace>, NodError> {
        self.namespaces
            .iter()
            .map(|value| {
                CacheNamespace::parse(value).map_err(|error| {
                    NodError::config(format!("cache.build_through.namespaces: {error}"))
                })
            })
            .collect()
    }
}

/// `[cache.http]` opt-in HTTP binary-cache listener configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheHttpConfig {
    /// Enable the HTTP binary-cache listener (off by default).
    #[serde(default)]
    pub enabled: bool,
    /// Explicit listen address (`IP:port`, e.g. `127.0.0.1:8080`); required
    /// when enabled.
    #[serde(default)]
    pub listen: Option<String>,
    /// Read authentication policy (`public` or `authenticated`; writes are
    /// always authenticated).
    #[serde(default)]
    pub read_policy: CacheHttpReadPolicy,
    /// Optional auth file (JSON, mode 0600) with hashed basic/bearer secrets.
    #[serde(default)]
    pub auth_file: Option<PathBuf>,
    /// Allow daemon-issued agent credentials as bearer tokens.
    #[serde(default = "default_true")]
    pub allow_agent_tokens: bool,
    /// Maximum request body size in bytes.
    #[serde(default = "default_max_body")]
    pub max_body_bytes: u64,
    /// Global requests-per-second limit (0 disables).
    #[serde(default = "default_rate_limit")]
    pub rate_limit_per_sec: u32,
    /// Maximum in-flight HTTP requests.
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_requests: u32,
    /// Staging file TTL in seconds.
    #[serde(default = "default_staging_ttl")]
    pub staging_ttl_secs: u64,
    /// `nix-cache-info` Priority value.
    #[serde(default = "default_priority")]
    pub priority: i32,
}

fn default_max_body() -> u64 {
    8 * 1024 * 1024 * 1024
}

fn default_rate_limit() -> u32 {
    1000
}

fn default_max_concurrent() -> u32 {
    64
}

fn default_staging_ttl() -> u64 {
    3600
}

fn default_priority() -> i32 {
    crate::cache::DEFAULT_CACHE_PRIORITY
}

impl Default for CacheHttpConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: None,
            read_policy: CacheHttpReadPolicy::Authenticated,
            auth_file: None,
            allow_agent_tokens: true,
            max_body_bytes: default_max_body(),
            rate_limit_per_sec: default_rate_limit(),
            max_concurrent_requests: default_max_concurrent(),
            staging_ttl_secs: default_staging_ttl(),
            priority: default_priority(),
        }
    }
}

impl CacheHttpConfig {
    /// Validates listener/auth/limit configuration.
    pub fn validate(&self) -> Result<(), NodError> {
        match &self.listen {
            Some(listen) => {
                listen.parse::<SocketAddr>().map_err(|error| {
                    NodError::config(format!(
                        "cache.http.listen must be an explicit IP:port address: {error}"
                    ))
                })?;
            }
            None if self.enabled => {
                return Err(NodError::config(
                    "cache.http.listen is required when cache.http.enabled = true",
                ));
            }
            None => {}
        }
        if let Some(path) = &self.auth_file {
            validate_absolute_path("cache.http.auth_file", path)?;
        }
        if self.max_body_bytes == 0 {
            return Err(NodError::config(
                "cache.http.max_body_bytes must be greater than zero",
            ));
        }
        if self.max_concurrent_requests == 0 || self.max_concurrent_requests > 1024 {
            return Err(NodError::config(
                "cache.http.max_concurrent_requests must be 1..=1024",
            ));
        }
        if self.staging_ttl_secs == 0 {
            return Err(NodError::config(
                "cache.http.staging_ttl_secs must be greater than zero",
            ));
        }
        if !(-32768..=32767).contains(&self.priority) {
            return Err(NodError::config(
                "cache.http.priority must fit a 16-bit integer",
            ));
        }
        Ok(())
    }

    /// Parsed listen socket address, when configured.
    pub fn socket_addr(&self) -> Result<Option<SocketAddr>, NodError> {
        self.listen
            .as_deref()
            .map(|value| {
                value.parse::<SocketAddr>().map_err(|error| {
                    NodError::config(format!("cache.http.listen is invalid: {error}"))
                })
            })
            .transpose()
    }
}

/// Default periodic scrub interval (24 hours).
pub const DEFAULT_CACHE_SCRUB_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// `[cache.scrub]` periodic integrity scrub / self-heal schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheScrubConfig {
    /// Enable periodic background scrub runs.
    #[serde(default)]
    pub enabled: bool,
    /// Seconds between periodic scrub runs.
    #[serde(default = "default_scrub_interval")]
    pub interval_secs: u64,
    /// Verify cached HTTP variants as well as manifests/chunks.
    #[serde(default = "default_true")]
    pub verify_variants: bool,
    /// Automatically repair detected issues after a periodic scrub.
    #[serde(default)]
    pub auto_repair: bool,
}

fn default_scrub_interval() -> u64 {
    DEFAULT_CACHE_SCRUB_INTERVAL_SECS
}

impl Default for CacheScrubConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_secs: default_scrub_interval(),
            verify_variants: true,
            auto_repair: false,
        }
    }
}

impl CacheScrubConfig {
    /// Validates scrub schedule bounds.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.interval_secs == 0 || self.interval_secs > 30 * 24 * 60 * 60 {
            return Err(NodError::config(
                "cache.scrub.interval_secs must be 1..=2592000",
            ));
        }
        Ok(())
    }
}

/// HTTP read authentication policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CacheHttpReadPolicy {
    /// Reads (`nix-cache-info`, narinfo, NAR) are unauthenticated.
    Public,
    /// Reads require authentication like writes.
    #[default]
    Authenticated,
}

fn validate_absolute_path(field: &str, path: &Path) -> Result<(), NodError> {
    if !path.is_absolute() {
        return Err(NodError::config(format!(
            "{field} must be an absolute path"
        )));
    }
    if path.as_os_str().to_string_lossy().contains('\0') {
        return Err(NodError::config(format!("{field} must not contain NUL")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node_config::NodeConfig;

    #[test]
    fn defaults_are_safe_and_validate() {
        let config = CacheConfig::default();
        assert!(!config.enabled);
        assert!(!config.http.enabled);
        assert!(config.http.listen.is_none());
        assert_eq!(config.chunk_pool, ChunkPoolMode::Isolated);
        assert_eq!(config.default_compression, CacheCompression::Zstd);
        assert!(config.trust.require_nix_signatures);
        config.validate().unwrap();
        let parsed = NodeConfig::parse("[cache]\nenabled = true\n").unwrap();
        assert!(parsed.cache.enabled);
    }

    #[test]
    fn http_listener_requires_explicit_listen_and_valid_address() {
        let mut config = CacheConfig::default();
        config.http.enabled = true;
        assert!(config.validate().is_err());
        config.http.listen = Some("not-an-address".into());
        assert!(config.validate().is_err());
        config.http.listen = Some("127.0.0.1:8080".into());
        config.validate().unwrap();
        assert_eq!(config.http.socket_addr().unwrap().unwrap().port(), 8080);
    }

    #[test]
    #[allow(clippy::field_reassign_with_default)]
    fn invalid_bounds_trust_and_paths_are_rejected() {
        let mut config = CacheConfig::default();
        config.chunking = CacheChunkingConfig {
            min: 4096,
            avg: 1024,
            max: 2048,
        };
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.chunking.max = (DEFAULT_MAX_CACHE_CHUNK_BYTES + 1) as u32;
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.trust.trusted_nix_keys = vec!["missing-colon".into()];
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.trust.trusted_builders = vec!["not-a-node-id".into()];
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.cache_dir = Some(PathBuf::from("relative"));
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.signing_key_paths = vec![PathBuf::from("relative.key")];
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.compression = CacheCompression::None;
        config.compression_level = Some(3);
        assert!(config.validate().is_err());
        let mut config = CacheConfig::default();
        config.quota.max_bytes = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn store_serve_stage_and_fetch_config_validate() {
        let defaults = CacheConfig::default();
        defaults.validate().unwrap();
        assert!(defaults.stage.max_bytes > 0);
        let mut serve = StoreServeConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(serve.validate().is_err());
        serve.namespaces = vec!["default".into()];
        serve.validate().unwrap();
        serve.namespaces = vec!["bad namespace".into()];
        assert!(serve.validate().is_err());
        let serve = StoreServeConfig {
            allow_store_paths: vec!["relative".into()],
            ..Default::default()
        };
        assert!(serve.validate().is_err());
        let stage = CacheStageConfig {
            max_bytes: 0,
            ..Default::default()
        };
        assert!(stage.validate().is_err());
        let stage = CacheStageConfig {
            max_disk_percent: Some(0),
            ..Default::default()
        };
        assert!(stage.validate().is_err());
        let fetch = CacheFetchConfig {
            max_parallel_chunks: 0,
            ..Default::default()
        };
        assert!(fetch.validate().is_err());
        let fetch = CacheFetchConfig {
            max_parallel_sources: 17,
            ..Default::default()
        };
        assert!(fetch.validate().is_err());
        let fetch = CacheFetchConfig {
            availability_ttl_secs: 0,
            ..Default::default()
        };
        assert!(fetch.validate().is_err());

        let peer = CachePeerCacheConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(peer.validate().is_err());
        let peer = CachePeerCacheConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        };
        peer.validate().unwrap();
        let peer = CachePeerCacheConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            allow_store_paths: vec!["relative".into()],
            ..Default::default()
        };
        assert!(peer.validate().is_err());
        let peer = CachePeerCacheConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            allow_store_paths: vec![
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
            ],
            ..Default::default()
        };
        assert!(peer.validate().is_err());
        let parsed = NodeConfig::parse(
            "[cache.peer]\nenabled = true\nnamespaces = [\"default\"]\nallow_store_paths = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root\"]\n",
        )
        .unwrap();
        assert_eq!(parsed.cache.peer.allow_store_paths.len(), 1);
        let peer = CachePeerCacheConfig {
            max_disk_percent: Some(0),
            ..Default::default()
        };
        assert!(peer.validate().is_err());
        let peer = CachePeerCacheConfig {
            eviction_policy: CachePeerCacheEvictionPolicy::Fifo,
            ..Default::default()
        };
        peer.validate().unwrap();
        let seeding = CacheSeedingConfig {
            max_parallel_chunks_per_peer: 0,
            ..Default::default()
        };
        assert!(seeding.validate().is_err());
        let prefetch = CachePrefetchConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(prefetch.validate().is_err());
        let prefetch = CachePrefetchConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            allow_tier1b: true,
            ..Default::default()
        };
        prefetch.validate().unwrap();
    }

    #[test]
    fn peer_cache_seeding_and_prefetch_config_parse_from_toml() {
        let parsed = NodeConfig::parse(
            "[cache]\nenabled = true\n[cache.peer]\nenabled = true\nmax_bytes = 4096\nnamespaces = [\"default\"]\neviction_policy = \"fifo\"\n[cache.seeding]\nrollout_wave = 2\nrollback = true\nmax_chunks_per_peer = 8\nmax_parallel_chunks_per_peer = 2\n[cache.prefetch]\nenabled = true\nnamespaces = [\"default\"]\nallow_tier1b = true\n",
        )
        .unwrap();
        assert!(parsed.cache.peer.enabled);
        assert_eq!(parsed.cache.peer.max_bytes, 4096);
        assert_eq!(
            parsed.cache.peer.eviction_policy,
            CachePeerCacheEvictionPolicy::Fifo
        );
        assert_eq!(parsed.cache.seeding.rollout_wave, Some(2));
        assert!(parsed.cache.seeding.rollback);
        assert_eq!(parsed.cache.seeding.max_chunks_per_peer, 8);
        assert!(parsed.cache.prefetch.enabled);
        assert!(parsed.cache.prefetch.allow_tier1b);
        assert!(NodeConfig::parse("[cache.peer]\nenabled = true\n").is_err());
        assert!(NodeConfig::parse("[cache.peer]\nunknown = 1\n").is_err());
    }

    #[test]
    fn signing_and_build_through_config_strict_parse_and_validate() {
        let defaults = CacheConfig::default();
        assert!(!defaults.signing.is_configured());
        assert!(!defaults.build_through.enabled);
        assert_eq!(defaults.build_through.max_concurrent_builds, 2);
        assert_eq!(defaults.build_through.timeout_secs, 600);
        assert_eq!(defaults.build_through.negative_cache_ttl_secs, 60);
        assert_eq!(defaults.build_through.recursion_budget, 32);
        assert!(defaults.build_through.sign_outputs);
        defaults.validate().unwrap();
        let node_id =
            NodeId::parse_hex("8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c")
                .unwrap()
                .to_hex();
        let parsed = NodeConfig::parse(&format!(
            "[cache]\nenabled = true\n[cache.signing]\nprimary_key = \"cache-1\"\noverlap_keys = [\"cache-2\"]\n[cache.build_through]\nenabled = true\nnamespaces = [\"default\"]\nallowed_derivers = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-build.drv\"]\nallowed_store_paths = [\"/nix/store/0123456789abcdfghijklmnpqrsvwxyz-out\"]\n[[cache.build_through.builders]]\nnode_id = \"{node_id}\"\nendpoint = \"nod-iroh:v1:ticket\"\nnamespaces = [\"default\"]\n"
        ))
        .unwrap();
        assert_eq!(parsed.cache.signing.primary_key.as_deref(), Some("cache-1"));
        assert_eq!(parsed.cache.signing.overlap_keys, vec!["cache-2"]);
        assert!(parsed.cache.build_through.enabled);
        assert_eq!(parsed.cache.build_through.builders.len(), 1);
        assert_eq!(
            parsed.cache.build_through.builders[0].capabilities,
            vec!["exec.build", "store.serve"]
        );
        // Strict unknown fields rejected in each new section.
        assert!(NodeConfig::parse("[cache.signing]\nunknown = 1\n").is_err());
        assert!(NodeConfig::parse("[cache.build_through]\nunknown = 1\n").is_err());
        assert!(NodeConfig::parse(&format!(
            "[cache.build_through]\nenabled = true\nnamespaces = [\"default\"]\n[[cache.build_through.builders]]\nnode_id = \"{node_id}\"\nendpoint = \"ticket\"\nunknown = 1\n"
        ))
        .is_err());
        // Cross-field validation failures.
        let bad = CacheConfig {
            signing: CacheSigningConfig {
                primary_key: Some("same".into()),
                overlap_keys: vec!["same".into()],
            },
            ..Default::default()
        };
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.enabled = true;
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.enabled = true;
        bad.build_through.namespaces = vec!["default".into()];
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.enabled = true;
        bad.build_through.namespaces = vec!["default".into()];
        bad.build_through.builders = vec![CacheBuildBuilderConfig {
            node_id: node_id.clone(),
            endpoint: "ticket".into(),
            capabilities: vec!["exec.build".into()],
            namespaces: vec!["default".into()],
            max_concurrent_builds: None,
            max_requests_per_sec: None,
            timeout_secs: None,
        }];
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.allowed_derivers =
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-out".into()];
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.builders = vec![CacheBuildBuilderConfig {
            node_id: node_id.clone(),
            endpoint: "ticket".into(),
            capabilities: vec!["exec.build".into(), "store.serve".into()],
            namespaces: vec!["other".into()],
            max_concurrent_builds: None,
            max_requests_per_sec: None,
            timeout_secs: None,
        }];
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.recursion_budget = 0;
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.build_through.negative_cache_max_entries = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn storage_and_scrub_config_validate_strictly() {
        let defaults = CacheConfig::default();
        assert_eq!(
            defaults.storage.backend,
            crate::cache::storage::CacheStorageBackend::Local
        );
        assert!(!defaults.scrub.enabled);
        assert_eq!(
            defaults.scrub.interval_secs,
            DEFAULT_CACHE_SCRUB_INTERVAL_SECS
        );
        defaults.validate().unwrap();
        let parsed = toml::from_str::<CacheConfig>(
            "[enabled]\n", // invalid TOML value type for enabled
        );
        assert!(parsed.is_err());
        let parsed = toml::from_str::<CacheConfig>(
            "enabled = true\n[storage]\nbackend = \"s3\"\n[storage.s3]\nendpoint = \"http://127.0.0.1:9000\"\nbucket = \"nod-cache\"\nprefix = \"cache\"\npath_style = true\naccess_key_id_env = \"AWS_ACCESS_KEY_ID\"\nsecret_access_key_env = \"AWS_SECRET_ACCESS_KEY\"\n[scrub]\nenabled = true\ninterval_secs = 60\nauto_repair = true\n",
        )
        .unwrap();
        assert_eq!(
            parsed.storage.backend,
            crate::cache::storage::CacheStorageBackend::S3
        );
        assert!(parsed.scrub.enabled && parsed.scrub.auto_repair);
        parsed.validate().unwrap();
        assert!(toml::from_str::<CacheConfig>(
            "enabled = true\n[storage]\nbackend = \"s3\"\n[storage.s3]\nendpoint = \"http://127.0.0.1:9000\"\nbucket = \"nod-cache\"\naccess_key_id_env = \"AWS_ACCESS_KEY_ID\"\nsecret_access_key_env = \"AWS_SECRET_ACCESS_KEY\"\ninline_secret = \"nope\"\n"
        )
        .is_err());
        let mut bad = CacheConfig::default();
        bad.storage.s3.endpoint = Some("http://127.0.0.1:9000".into());
        assert!(bad.validate().is_err());
        let mut bad = CacheConfig::default();
        bad.scrub.interval_secs = 0;
        assert!(bad.validate().is_err());
    }

    #[test]
    fn namespace_record_mirrors_config() {
        let config = CacheConfig {
            enabled: true,
            chunk_pool: ChunkPoolMode::Shared,
            trust: CacheTrustConfig {
                allow_unsigned: true,
                conflict_policy: ConflictPolicy::Quarantine,
                ..Default::default()
            },
            ..Default::default()
        };
        let record = config
            .namespace_record(crate::time::from_unix_secs(100))
            .unwrap();
        assert_eq!(record.namespace.as_str(), "default");
        assert_eq!(record.chunk_pool, ChunkPoolMode::Shared);
        assert!(record.trust.allow_unsigned);
        assert_eq!(record.trust.conflict_policy, ConflictPolicy::Quarantine);
        assert_eq!(
            config.resolved_cache_dir(&StateConfig::default()),
            PathBuf::from("/var/lib/nod/shared/cache")
        );
    }
}
