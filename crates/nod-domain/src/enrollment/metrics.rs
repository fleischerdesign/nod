//! Enrollment metric value objects. Persisted transition counters live in the
//! registry document; request-path counters live in the daemon snapshot.
//! Gauges are derived on read; no identifiers are metric labels.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Request-path counters tracked in the daemon runtime snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentRuntimeMetrics {
    /// Enrollment requests that passed request-field bounds.
    #[serde(default)]
    pub requests_total: u64,
    /// Enrollment requests rejected (validation, auth, terminal or not).
    #[serde(default)]
    pub requests_rejected_total: u64,
    /// Idempotent retry responses returned for an existing use.
    #[serde(default)]
    pub idempotent_retries_total: u64,
    /// Requests rejected by the per-node-id rate limiter.
    #[serde(default)]
    pub rate_limited_total: u64,
    /// Registry transactions that timed out waiting for the file lock.
    #[serde(default)]
    pub registry_lock_timeouts_total: u64,
}

/// Coordinator enrollment status metrics (counters + derived gauges).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentMetrics {
    /// Tokens issued.
    #[serde(default)]
    pub token_issued_total: u64,
    /// Tokens revoked.
    #[serde(default)]
    pub token_revoked_total: u64,
    /// Enrollment requests accepted into processing.
    #[serde(default)]
    pub requests_total: u64,
    /// New uses accepted (single-device active or pending use).
    #[serde(default)]
    pub requests_accepted_total: u64,
    /// Requests rejected.
    #[serde(default)]
    pub requests_rejected_total: u64,
    /// Idempotent retry responses.
    #[serde(default)]
    pub idempotent_retries_total: u64,
    /// Rate-limited requests.
    #[serde(default)]
    pub rate_limited_total: u64,
    /// Device rejections.
    #[serde(default)]
    pub devices_rejected_total: u64,
    /// Pending device expirations.
    #[serde(default)]
    pub devices_expired_total: u64,
    /// Replaced old devices.
    #[serde(default)]
    pub devices_replaced_total: u64,
    /// Registry lock wait timeouts.
    #[serde(default)]
    pub registry_lock_timeouts_total: u64,
    /// Current pending devices gauge.
    #[serde(default)]
    pub devices_pending: u64,
    /// Current active devices gauge.
    #[serde(default)]
    pub devices_active: u64,
    /// Current active tokens gauge.
    #[serde(default)]
    pub tokens_active: u64,
}
