//! Bounded store-path distribution limits and transfer policy.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::store_path::error::StorePathError;

/// Hard maximum raw chunk size accepted on the wire (1 MiB).
pub const HARD_MAX_CHUNK_BYTES: u64 = 1024 * 1024;
/// Default maximum chunk size (1 MiB).
pub const DEFAULT_MAX_CHUNK_BYTES: u64 = HARD_MAX_CHUNK_BYTES;
/// Minimum canonical JSON size of one `NarChunk` descriptor (64 hex chars
/// content hash plus minimal fixed keys/offset/raw_len syntax).
pub const MIN_CANONICAL_NAR_CHUNK_BYTES: usize = 106;
/// Default maximum canonical manifest size in bytes (256 MiB).
pub const DEFAULT_MAX_MANIFEST_BYTES: usize = 256 * 1024 * 1024;
/// Default maximum chunks per path manifest, aligned with the canonical
/// manifest byte budget and the minimum possible chunk descriptor size.
pub const DEFAULT_MAX_CHUNKS: usize = DEFAULT_MAX_MANIFEST_BYTES / MIN_CANONICAL_NAR_CHUNK_BYTES;
/// Default per-path NAR size guardrail (0 = unlimited).
pub const DEFAULT_MAX_NAR_BYTES: u64 = 0;
/// Default maximum paths in one closure.
pub const DEFAULT_MAX_CLOSURE_PATHS: usize = 1_000_000;
/// Default maximum references per path.
pub const DEFAULT_MAX_REFERENCES_PER_PATH: usize = 100_000;
/// Default maximum entries in one closure page.
pub const DEFAULT_MAX_CLOSURE_PAGE_ENTRIES: usize = 1024;
/// Default maximum chunk indices in one chunk request.
pub const DEFAULT_MAX_CHUNK_REQUEST_ENTRIES: usize = 64;
/// Default cumulative closure spool + offset-index metadata bytes (256 MiB).
pub const DEFAULT_MAX_CLOSURE_SPOOL_BYTES: u64 = 256 * 1024 * 1024;
/// Default cumulative closure plan metadata bytes (512 MiB).
pub const DEFAULT_MAX_PLAN_METADATA_BYTES: u64 = 512 * 1024 * 1024;

/// Per-path/manifest/protocol bounds. There is deliberately no total-closure
/// byte cap: per-path and per-chunk bounds are 64-bit and configurable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathLimits {
    /// Maximum raw chunk size (hard <= 1 MiB on the wire).
    #[serde(default = "default_max_chunk_bytes")]
    pub max_chunk_bytes: u64,
    /// Maximum chunks in one path manifest.
    #[serde(default = "default_max_chunks")]
    pub max_chunks: usize,
    /// Maximum canonical manifest size in bytes.
    #[serde(default = "default_max_manifest_bytes")]
    pub max_manifest_bytes: usize,
    /// Optional per-path NAR size guardrail; `0` means unlimited.
    #[serde(default)]
    pub max_nar_bytes: u64,
    /// Maximum paths in one closure graph.
    #[serde(default = "default_max_closure_paths")]
    pub max_closure_paths: usize,
    /// Maximum references per store path.
    #[serde(default = "default_max_references_per_path")]
    pub max_references_per_path: usize,
    /// Maximum entries in one closure page.
    #[serde(default = "default_max_closure_page_entries")]
    pub max_closure_page_entries: usize,
    /// Maximum chunk indices in one chunk request.
    #[serde(default = "default_max_chunk_request_entries")]
    pub max_chunk_request_entries: usize,
    /// Maximum cumulative closure spool plus offset-index bytes.
    #[serde(default = "default_max_closure_spool_bytes")]
    pub max_closure_spool_bytes: u64,
    /// Maximum cumulative closure plan metadata (state/count/edge/ready) bytes.
    #[serde(default = "default_max_plan_metadata_bytes")]
    pub max_plan_metadata_bytes: u64,
}

fn default_max_chunk_bytes() -> u64 {
    DEFAULT_MAX_CHUNK_BYTES
}

fn default_max_chunks() -> usize {
    DEFAULT_MAX_CHUNKS
}

fn default_max_manifest_bytes() -> usize {
    DEFAULT_MAX_MANIFEST_BYTES
}

fn default_max_closure_paths() -> usize {
    DEFAULT_MAX_CLOSURE_PATHS
}

fn default_max_references_per_path() -> usize {
    DEFAULT_MAX_REFERENCES_PER_PATH
}

fn default_max_closure_page_entries() -> usize {
    DEFAULT_MAX_CLOSURE_PAGE_ENTRIES
}

fn default_max_chunk_request_entries() -> usize {
    DEFAULT_MAX_CHUNK_REQUEST_ENTRIES
}

fn default_max_closure_spool_bytes() -> u64 {
    DEFAULT_MAX_CLOSURE_SPOOL_BYTES
}

fn default_max_plan_metadata_bytes() -> u64 {
    DEFAULT_MAX_PLAN_METADATA_BYTES
}

impl Default for StorePathLimits {
    fn default() -> Self {
        Self {
            max_chunk_bytes: DEFAULT_MAX_CHUNK_BYTES,
            max_chunks: DEFAULT_MAX_CHUNKS,
            max_manifest_bytes: DEFAULT_MAX_MANIFEST_BYTES,
            max_nar_bytes: DEFAULT_MAX_NAR_BYTES,
            max_closure_paths: DEFAULT_MAX_CLOSURE_PATHS,
            max_references_per_path: DEFAULT_MAX_REFERENCES_PER_PATH,
            max_closure_page_entries: DEFAULT_MAX_CLOSURE_PAGE_ENTRIES,
            max_chunk_request_entries: DEFAULT_MAX_CHUNK_REQUEST_ENTRIES,
            max_closure_spool_bytes: DEFAULT_MAX_CLOSURE_SPOOL_BYTES,
            max_plan_metadata_bytes: DEFAULT_MAX_PLAN_METADATA_BYTES,
        }
    }
}

impl StorePathLimits {
    /// Validates configured bounds.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if self.max_chunk_bytes == 0 || self.max_chunk_bytes > HARD_MAX_CHUNK_BYTES {
            return Err(StorePathError::Invalid(format!(
                "max_chunk_bytes must be 1..={HARD_MAX_CHUNK_BYTES}"
            )));
        }
        if self.max_chunks == 0 || self.max_chunks > 1_000_000_000 {
            return Err(StorePathError::Invalid(
                "max_chunks must be 1..=1000000000".into(),
            ));
        }
        if self.max_manifest_bytes == 0 {
            return Err(StorePathError::Invalid(
                "max_manifest_bytes must be greater than zero".into(),
            ));
        }
        if self.max_closure_paths == 0 || self.max_closure_paths > 10_000_000 {
            return Err(StorePathError::Invalid(
                "max_closure_paths must be 1..=10000000".into(),
            ));
        }
        if self.max_references_per_path == 0 {
            return Err(StorePathError::Invalid(
                "max_references_per_path must be greater than zero".into(),
            ));
        }
        if self.max_closure_page_entries == 0 || self.max_closure_page_entries > 4096 {
            return Err(StorePathError::Invalid(
                "max_closure_page_entries must be 1..=4096".into(),
            ));
        }
        if self.max_chunk_request_entries == 0 || self.max_chunk_request_entries > 4096 {
            return Err(StorePathError::Invalid(
                "max_chunk_request_entries must be 1..=4096".into(),
            ));
        }
        if self.max_closure_spool_bytes == 0 {
            return Err(StorePathError::Invalid(
                "max_closure_spool_bytes must be greater than zero".into(),
            ));
        }
        if self.max_plan_metadata_bytes == 0 {
            return Err(StorePathError::Invalid(
                "max_plan_metadata_bytes must be greater than zero".into(),
            ));
        }
        Ok(())
    }

    /// Clamped effective chunk bound for the wire.
    pub fn normalized_chunk_bytes(&self) -> u64 {
        self.max_chunk_bytes.clamp(1, HARD_MAX_CHUNK_BYTES)
    }

    /// Effective chunk-count bound after aligning configured `max_chunks`
    /// with the canonical manifest byte budget. A manifest cannot contain
    /// more descriptors than fit in `max_manifest_bytes` at the minimum
    /// canonical descriptor size.
    pub fn effective_max_chunks(&self) -> usize {
        self.max_chunks
            .min(self.max_manifest_bytes / MIN_CANONICAL_NAR_CHUNK_BYTES)
    }
}

/// Transfer/flight policy for parallel paths/chunks, timeouts and quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreTransferLimits {
    /// Maximum paths imported concurrently.
    #[serde(default = "default_parallel_paths")]
    pub max_parallel_paths: usize,
    /// Maximum chunk streams/fetches in flight per path.
    #[serde(default = "default_parallel_chunks")]
    pub max_parallel_chunks: usize,
    /// Maximum ordered sources per pull request.
    #[serde(default = "default_max_sources")]
    pub max_sources: usize,
    /// Per-request timeout in seconds.
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
    /// Per-path timeout in seconds.
    #[serde(default = "default_path_timeout")]
    pub path_timeout_secs: u64,
    /// Quarantine TTL for failed sources in seconds.
    #[serde(default = "default_quarantine")]
    pub quarantine_secs: u64,
    /// Retry attempts per source/operation.
    #[serde(default = "default_retry_attempts")]
    pub retry_attempts: u32,
}

fn default_parallel_paths() -> usize {
    2
}

fn default_parallel_chunks() -> usize {
    8
}

fn default_max_sources() -> usize {
    8
}

fn default_request_timeout() -> u64 {
    30
}

fn default_path_timeout() -> u64 {
    3600
}

fn default_quarantine() -> u64 {
    60
}

fn default_retry_attempts() -> u32 {
    2
}

impl Default for StoreTransferLimits {
    fn default() -> Self {
        Self {
            max_parallel_paths: 2,
            max_parallel_chunks: 8,
            max_sources: 8,
            request_timeout_secs: 30,
            path_timeout_secs: 3600,
            quarantine_secs: 60,
            retry_attempts: 2,
        }
    }
}

impl StoreTransferLimits {
    /// Validates configured transfer bounds.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if self.max_parallel_paths == 0 || self.max_parallel_paths > 16 {
            return Err(StorePathError::Invalid(
                "max_parallel_paths must be 1..=16".into(),
            ));
        }
        if self.max_parallel_chunks == 0 || self.max_parallel_chunks > 64 {
            return Err(StorePathError::Invalid(
                "max_parallel_chunks must be 1..=64".into(),
            ));
        }
        if self.max_sources == 0 || self.max_sources > 8 {
            return Err(StorePathError::Invalid("max_sources must be 1..=8".into()));
        }
        if self.request_timeout_secs == 0 || self.path_timeout_secs == 0 {
            return Err(StorePathError::Invalid(
                "request/path timeouts must be greater than zero".into(),
            ));
        }
        if self.retry_attempts > 16 {
            return Err(StorePathError::Invalid(
                "retry_attempts must be at most 16".into(),
            ));
        }
        Ok(())
    }
}

/// Staging quota/cleanup bounds (core store-path staging, independent of cache).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreStagingLimits {
    /// Hard staging byte quota (`0` = use disk-percent budget only).
    #[serde(default)]
    pub max_bytes: u64,
    /// Disk-percent budget (1..=90).
    #[serde(default = "default_max_disk_percent")]
    pub max_disk_percent: u8,
    /// Minimum free bytes preserved on the filesystem.
    #[serde(default = "default_min_free_bytes")]
    pub min_free_bytes: u64,
    /// Staging operation/chunk TTL in seconds.
    #[serde(default = "default_staging_ttl")]
    pub ttl_secs: u64,
    /// Maximum concurrent staging transfers.
    #[serde(default = "default_max_concurrent_transfers")]
    pub max_concurrent_transfers: u32,
    /// Periodic cleanup interval in seconds.
    #[serde(default = "default_cleanup_interval")]
    pub cleanup_interval_secs: u64,
}

fn default_max_disk_percent() -> u8 {
    50
}

fn default_min_free_bytes() -> u64 {
    1024 * 1024 * 1024
}

fn default_staging_ttl() -> u64 {
    3600
}

fn default_max_concurrent_transfers() -> u32 {
    4
}

fn default_cleanup_interval() -> u64 {
    30
}

impl Default for StoreStagingLimits {
    fn default() -> Self {
        Self {
            max_bytes: 0,
            max_disk_percent: 50,
            min_free_bytes: 1024 * 1024 * 1024,
            ttl_secs: 3600,
            max_concurrent_transfers: 4,
            cleanup_interval_secs: 30,
        }
    }
}

impl StoreStagingLimits {
    /// Validates staging bounds.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if !(1..=90).contains(&self.max_disk_percent) {
            return Err(StorePathError::Invalid(
                "max_disk_percent must be 1..=90".into(),
            ));
        }
        if self.ttl_secs == 0 || self.cleanup_interval_secs == 0 {
            return Err(StorePathError::Invalid(
                "staging ttl_secs and cleanup_interval_secs must be greater than zero".into(),
            ));
        }
        if self.max_concurrent_transfers == 0 || self.max_concurrent_transfers > 256 {
            return Err(StorePathError::Invalid(
                "max_concurrent_transfers must be 1..=256".into(),
            ));
        }
        Ok(())
    }

    /// Effective hard byte quota from explicit bytes and filesystem percent.
    pub fn effective_max_bytes(&self, filesystem_total_bytes: u64) -> Result<u64, StorePathError> {
        let percent_budget =
            filesystem_total_bytes.saturating_mul(u64::from(self.max_disk_percent)) / 100;
        let effective = if self.max_bytes == 0 {
            percent_budget
        } else {
            self.max_bytes.min(percent_budget)
        };
        if effective == 0 {
            return Err(StorePathError::StagingQuota(
                "effective staging quota resolves to zero bytes".into(),
            ));
        }
        Ok(effective)
    }
}

/// Cleanup TTLs for temp files, stale leases and published roots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreCleanupLimits {
    /// Temporary file TTL in seconds.
    #[serde(default = "default_temp_ttl")]
    pub temp_ttl_secs: u64,
    /// Stale GC-root lease TTL in seconds.
    #[serde(default = "default_stale_lease_ttl")]
    pub stale_lease_ttl_secs: u64,
    /// Published root registration TTL in seconds.
    #[serde(default = "default_published_root_ttl")]
    pub published_root_ttl_secs: u64,
}

fn default_temp_ttl() -> u64 {
    3600
}

fn default_stale_lease_ttl() -> u64 {
    86_400
}

fn default_published_root_ttl() -> u64 {
    86_400
}

impl Default for StoreCleanupLimits {
    fn default() -> Self {
        Self {
            temp_ttl_secs: 3600,
            stale_lease_ttl_secs: 86_400,
            published_root_ttl_secs: 86_400,
        }
    }
}

impl StoreCleanupLimits {
    /// Validates nonzero TTLs.
    pub fn validate(&self) -> Result<(), StorePathError> {
        if self.temp_ttl_secs == 0
            || self.stale_lease_ttl_secs == 0
            || self.published_root_ttl_secs == 0
        {
            return Err(StorePathError::Invalid(
                "cleanup TTL values must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_validate_and_hard_chunk_bound_is_enforced() {
        let limits = StorePathLimits::default();
        assert_eq!(limits.max_chunk_bytes, HARD_MAX_CHUNK_BYTES);
        assert_eq!(limits.max_nar_bytes, 0);
        limits.validate().unwrap();
        let mut bad = limits.clone();
        bad.max_chunk_bytes = HARD_MAX_CHUNK_BYTES + 1;
        assert!(matches!(bad.validate(), Err(StorePathError::Invalid(_))));
        let mut bad = limits.clone();
        bad.max_closure_page_entries = 0;
        assert!(bad.validate().is_err());
        StoreTransferLimits::default().validate().unwrap();
        StoreStagingLimits::default().validate().unwrap();
        StoreCleanupLimits::default().validate().unwrap();
    }

    #[test]
    fn staging_quota_is_fail_closed_and_uses_percent_budget() {
        let limits = StoreStagingLimits {
            max_bytes: 0,
            max_disk_percent: 50,
            ..Default::default()
        };
        assert_eq!(limits.effective_max_bytes(1000).unwrap(), 500);
        let limits = StoreStagingLimits {
            max_bytes: 100,
            max_disk_percent: 50,
            ..Default::default()
        };
        assert_eq!(limits.effective_max_bytes(1000).unwrap(), 100);
        assert!(limits.effective_max_bytes(0).is_err());
        let limits = StoreStagingLimits {
            max_disk_percent: 0,
            ..Default::default()
        };
        assert!(limits.validate().is_err());
    }

    #[test]
    fn hamming_defaults_match_design() {
        let limits = StorePathLimits::default();
        assert_eq!(limits.max_chunks, DEFAULT_MAX_CHUNKS);
        assert_eq!(
            limits.max_chunks,
            (256 * 1024 * 1024) / MIN_CANONICAL_NAR_CHUNK_BYTES
        );
        assert_eq!(limits.effective_max_chunks(), limits.max_chunks);
        assert_eq!(limits.max_manifest_bytes, 256 * 1024 * 1024);
        assert_eq!(limits.max_closure_paths, 1_000_000);
        assert_eq!(limits.max_references_per_path, 100_000);
        assert_eq!(limits.max_closure_page_entries, 1024);
        assert_eq!(limits.max_chunk_request_entries, 64);
        assert_eq!(limits.max_closure_spool_bytes, 256 * 1024 * 1024);
        assert_eq!(limits.max_plan_metadata_bytes, 512 * 1024 * 1024);
        let transfer = StoreTransferLimits::default();
        assert_eq!(transfer.max_parallel_paths, 2);
        assert_eq!(transfer.max_parallel_chunks, 8);
        assert_eq!(transfer.max_sources, 8);
        assert_eq!(transfer.request_timeout_secs, 30);
        assert_eq!(transfer.path_timeout_secs, 3600);
        assert_eq!(transfer.quarantine_secs, 60);
        assert_eq!(transfer.retry_attempts, 2);
    }
}
