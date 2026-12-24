//! Policy-gated build-through status and metrics for cache misses.
//!
//! Outputs are built by an explicitly configured trusted builder node through
//! the existing `exec.build` capability contract, verified zero-trust and then
//! ingested through the namespace cache engine.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cache::model::CacheNamespace;
use crate::identity::NodeId;

/// Additive policy-gated build-through counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheBuildThroughMetrics {
    /// Build-through attempts dispatched.
    #[serde(default)]
    pub builds: u64,
    /// Successful build-through operations.
    #[serde(default)]
    pub successes: u64,
    /// Failed build-through operations.
    #[serde(default)]
    pub failures: u64,
    /// Failures rejected by trust/provenance/signature policy.
    #[serde(default)]
    pub rejected_untrusted: u64,
    /// Failures rejected as malformed/partial/inconsistent builder output.
    #[serde(default)]
    pub rejected_malformed: u64,
    /// Build-through builder timeouts.
    #[serde(default)]
    pub timeouts: u64,
    /// Build-through requests rejected by the negative cache.
    #[serde(default)]
    pub negative_hits: u64,
    /// Build-through requests rejected by rate limits.
    #[serde(default)]
    pub rate_limited: u64,
    /// Build-through requests rejected by concurrency bounds.
    #[serde(default)]
    pub busy: u64,
    /// Build-through requests rejected by disk preflight.
    #[serde(default)]
    pub disk_rejections: u64,
    /// Build-through requests rejected by policy/allowlists.
    #[serde(default)]
    pub policy_rejections: u64,
    /// Manifests ingested into Tier 2 storage through build-through.
    #[serde(default)]
    pub manifests_admitted: u64,
    /// Chunks ingested into Tier 2 storage through build-through.
    #[serde(default)]
    pub chunks_admitted: u64,
    /// Bytes ingested into Tier 2 storage through build-through.
    #[serde(default)]
    pub bytes_admitted: u64,
    /// Cumulative build-through latency in milliseconds.
    #[serde(default)]
    pub latency_ms_total: u64,
}

impl CacheBuildThroughMetrics {
    /// Adds additive counters with saturation.
    pub fn merge(&mut self, delta: &CacheBuildThroughMetrics) {
        macro_rules! add {
            ($($field:ident),+ $(,)?) => {
                $(self.$field = self.$field.saturating_add(delta.$field);)+
            };
        }
        add!(
            builds,
            successes,
            failures,
            rejected_untrusted,
            rejected_malformed,
            timeouts,
            negative_hits,
            rate_limited,
            busy,
            disk_rejections,
            policy_rejections,
            manifests_admitted,
            chunks_admitted,
            bytes_admitted,
            latency_ms_total,
        );
    }
}

/// Static status of one configured trusted builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheBuildThroughBuilderStatus {
    /// Builder node id.
    pub node_id: NodeId,
    /// Expected capabilities verified before dispatch.
    pub capabilities: Vec<String>,
    /// Namespaces this builder may serve (empty = all build-through namespaces).
    pub namespaces: Vec<CacheNamespace>,
    /// Per-builder concurrent build cap.
    pub max_concurrent_builds: u32,
    /// Per-builder requests/second cap (0 = unlimited).
    pub max_requests_per_sec: u32,
    /// Per-builder timeout override, when configured.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// Runtime status of the policy-gated build-through path.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheBuildThroughStatus {
    /// Whether build-through is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Namespaces allowed to trigger build-through (default-deny when empty).
    #[serde(default)]
    pub namespaces: Vec<CacheNamespace>,
    /// Explicitly configured trusted builders.
    #[serde(default)]
    pub builders: Vec<CacheBuildThroughBuilderStatus>,
    /// Maximum concurrent builds across all builders.
    #[serde(default)]
    pub max_concurrent_builds: u32,
    /// Currently active (in-flight) builds.
    #[serde(default)]
    pub active_builds: u32,
    /// Global requests/second cap (0 = unlimited).
    #[serde(default)]
    pub max_requests_per_sec: u32,
    /// Global build timeout in seconds.
    #[serde(default)]
    pub timeout_secs: u64,
    /// Negative-cache TTL in seconds.
    #[serde(default)]
    pub negative_cache_ttl_secs: u64,
    /// Maximum negative-cache entries.
    #[serde(default)]
    pub negative_cache_max_entries: u32,
    /// Current negative-cache entries.
    #[serde(default)]
    pub negative_cache_entries: u32,
    /// Maximum closure traversal depth for build-through output verification.
    #[serde(default)]
    pub recursion_budget: u32,
    /// Explicit deriver allowlist (empty = any valid deriver under trust policy).
    #[serde(default)]
    pub allowed_derivers: Vec<String>,
    /// Explicit output-path allowlist (empty = any valid output path under trust policy).
    #[serde(default)]
    pub allowed_store_paths: Vec<String>,
    /// Minimum free cache-storage bytes required before dispatch.
    #[serde(default)]
    pub min_free_bytes: u64,
    /// Whether build-through outputs are signed with active keys.
    #[serde(default)]
    pub sign_outputs: bool,
    /// Additive build-through metrics.
    #[serde(default)]
    pub metrics: CacheBuildThroughMetrics,
}

/// Request metadata passed to the capability-based builder executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBuildDispatchRequest {
    /// Explicitly trusted builder node identity.
    pub builder_node_id: NodeId,
    /// Explicit configured builder endpoint/ticket.
    pub endpoint: String,
    /// Capabilities the builder must advertise before dispatch.
    pub capabilities: Vec<String>,
    /// Requested output store path.
    pub store_path: String,
    /// Requested derivation store path (`.drv`).
    pub deriver: String,
    /// Safe target label for logs/audit.
    pub target: String,
    /// Bounded execution timeout in seconds.
    pub timeout_secs: u64,
}

/// Result returned by a builder executor after invoking `exec.build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBuildDispatchResult {
    /// Builder node id that completed the build.
    pub builder_node_id: NodeId,
    /// Realized closure paths returned by the capability (must match the
    /// requested output path for build-through acceptance).
    pub closure_paths: Vec<String>,
}

/// Negative cache entry label (not serialized).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheBuildThroughReport {
    /// Builder used.
    pub builder_node_id: NodeId,
    /// Manifests stored.
    pub manifests: u64,
    /// Chunks stored.
    pub chunks: u64,
    /// Bytes stored.
    pub bytes: u64,
    /// Closed manifest hashes by store path.
    pub manifest_hashes: BTreeMap<String, crate::artifact::ArtifactHash>,
    /// Latency in milliseconds.
    pub latency_ms: u64,
}
