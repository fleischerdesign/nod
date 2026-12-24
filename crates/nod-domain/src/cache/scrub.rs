//! Scrub/self-heal reports for the namespace cache engine.
//!
//! Scrub is non-destructive: it verifies manifests, chunks, variants and
//! object/index consistency and reports issues. Repair is destructive and
//! policy-gated: it can rewrite missing manifest objects from the embedded
//! index, remove corrupt variants, quarantine/delete corrupt chunk objects and
//! mark affected paths unavailable (removing metadata and recording
//! tombstones), or report the planned actions in `dry_run` mode.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cache::model::{CacheNamespace, CacheVerifyIssue};

/// Result of `cache scrub` (non-destructive integrity scan).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheScrubReport {
    /// Namespace scrubbed.
    pub namespace: CacheNamespace,
    /// Whether the namespace passed all checks.
    pub ok: bool,
    /// Manifests checked.
    pub manifests_checked: u64,
    /// Chunks checked.
    pub chunks_checked: u64,
    /// Variants checked.
    pub variants_checked: u64,
    /// Manifest objects stored without an active namespace index entry.
    #[serde(default)]
    pub orphan_manifest_objects: u64,
    /// Chunk objects stored without a chunk metadata record.
    #[serde(default)]
    pub orphan_chunk_objects: u64,
    /// Findings.
    #[serde(default)]
    pub issues: Vec<CacheVerifyIssue>,
}

/// Result of `cache repair` (dry-run or executed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheRepairReport {
    /// Namespace repaired.
    pub namespace: CacheNamespace,
    /// Whether the namespace passed all checks after the operation.
    pub ok: bool,
    /// Whether only planned actions were reported.
    pub dry_run: bool,
    /// Manifests checked.
    pub manifests_checked: u64,
    /// Chunks checked.
    pub chunks_checked: u64,
    /// Variants checked.
    pub variants_checked: u64,
    /// Findings before repair.
    #[serde(default)]
    pub issues: Vec<CacheVerifyIssue>,
    /// Missing/corrupt manifest objects rewritten from the embedded index.
    #[serde(default)]
    pub repaired_manifests: u64,
    /// Corrupt/missing variant objects removed (regenerated lazily).
    #[serde(default)]
    pub removed_variants: u64,
    /// Corrupt chunk/manifest objects quarantined or deleted.
    #[serde(default)]
    pub quarantined_objects: u64,
    /// Orphan or corrupt objects physically removed.
    #[serde(default)]
    pub deleted_objects: u64,
    /// Store paths marked unavailable (metadata removed + tombstone).
    #[serde(default)]
    pub unavailable_paths: Vec<String>,
    /// Bytes reclaimed.
    #[serde(default)]
    pub bytes_reclaimed: u64,
}
