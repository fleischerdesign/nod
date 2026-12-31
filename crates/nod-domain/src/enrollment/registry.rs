//! Coordinator enrollment registry document (schema version 1) and pure state
//! machine transitions. Persistence, file locks and I/O live behind the
//! registry store port in the application/infrastructure layers.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{NodeId, Nonce};
use crate::time::Timestamp;

use super::display::{DisplayCode, DisplayLabel};
use super::error::EnrollmentError;
use super::request::{EnrollmentRequestV1, EnrollmentResponseStatus};
use super::token::{
    timestamp_window_secs, EnrollmentTokenV1, TokenKind, CLOCK_SKEW_SECS,
    TOKEN_RECORD_RETENTION_GRACE_SECS,
};

/// Registry document schema version.
pub const ENROLLMENT_REGISTRY_SCHEMA_VERSION: u32 = 1;
/// Default pending device retention (24 hours).
pub const DEFAULT_PENDING_TTL_SECS: u64 = 86_400;
/// Minimum pending device retention (1 hour).
pub const MIN_PENDING_TTL_SECS: u64 = 3_600;
/// Maximum pending device retention (30 days).
pub const MAX_PENDING_TTL_SECS: u64 = 2_592_000;
/// Default pending device cap.
pub const DEFAULT_MAX_PENDING_DEVICES: u32 = 1024;
/// Maximum pending device cap.
pub const MAX_PENDING_DEVICES_LIMIT: u32 = 10_000;
/// Default retained token cap.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;
/// Maximum retained token cap.
pub const MAX_TOKENS_LIMIT: u32 = 65_536;
/// Default per-node-id requests per minute.
pub const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 10;
/// Maximum per-node-id requests per minute.
pub const MAX_RATE_LIMIT_PER_MINUTE: u32 = 600;
/// Maximum rate-limit window entries (in-memory guard bound).
pub const RATE_WINDOW_MAX_ENTRIES: usize = 4096;
/// Maximum replay nonce guard entries (in-memory guard bound).
pub const NONCE_GUARD_MAX_ENTRIES: usize = 8192;

/// Persisted transition counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentCounters {
    /// Tokens issued.
    #[serde(default)]
    pub token_issued: u64,
    /// Tokens revoked (once per token).
    #[serde(default)]
    pub token_revoked: u64,
    /// New uses accepted.
    #[serde(default)]
    pub uses_accepted: u64,
    /// Devices rejected (operator, revoke cancellation, stale target).
    #[serde(default)]
    pub devices_rejected: u64,
    /// Pending devices expired by cleanup.
    #[serde(default)]
    pub devices_expired: u64,
    /// Old devices replaced by accepted re-enrollment.
    #[serde(default)]
    pub devices_replaced: u64,
}

/// Per-use state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenUseState {
    /// Waiting for operator acceptance.
    Pending,
    /// Active device.
    Active,
    /// Rejected by operator/revocation/stale target.
    Rejected,
    /// Pending TTL expired.
    Expired,
    /// Replaced by an accepted re-enrollment.
    Replaced,
}

/// One consumed `(token_id, node_id)` use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TokenUseRecord {
    /// Requesting node id.
    pub node_id: NodeId,
    /// Claimed/bound hostname stored from the request.
    pub hostname: String,
    /// Stored labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Stored display code.
    pub display_code: DisplayCode,
    /// Stored display label.
    pub display_label: DisplayLabel,
    /// First request time (stable across retries).
    pub first_seen_at: Timestamp,
    /// Pending expiry (fixed at first request; active uses keep a copy).
    pub pending_expires_at: Timestamp,
    /// Use state.
    pub state: TokenUseState,
    /// Last transition time.
    pub updated_at: Timestamp,
}

/// Token metadata record (never stores the credential itself).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentTokenRecord {
    /// Token id.
    pub token_id: String,
    /// Token kind.
    pub kind: TokenKind,
    /// Issuing operator principal display id.
    pub issued_by: String,
    /// Token issue time.
    pub issued_at: Timestamp,
    /// Token expiry.
    pub expires_at: Timestamp,
    /// Maximum uses.
    pub max_uses: u32,
    /// Optional host binding.
    #[serde(default)]
    pub host_binding: Option<String>,
    /// Optional replaced old device.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// Revocation time, when revoked.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
    /// Revoking operator principal display id.
    #[serde(default)]
    pub revoked_by: Option<String>,
    /// Revocation reason.
    #[serde(default)]
    pub revoke_reason: Option<String>,
    /// Recorded uses keyed by node id.
    #[serde(default)]
    pub uses: BTreeMap<NodeId, TokenUseRecord>,
}

/// Derived token lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatus {
    /// Active (not revoked, not expired).
    Active,
    /// Revoked by operator.
    Revoked,
    /// Expired by time.
    Expired,
}

impl EnrollmentTokenRecord {
    /// Derived status at `now`.
    pub fn status(&self, now: Timestamp) -> TokenStatus {
        if self.revoked_at.is_some() {
            TokenStatus::Revoked
        } else if now >= self.expires_at {
            TokenStatus::Expired
        } else {
            TokenStatus::Active
        }
    }

    fn has_pending_use(&self) -> bool {
        self.uses
            .values()
            .any(|record| record.state == TokenUseState::Pending)
    }
}

/// Device lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentDeviceState {
    /// Waiting for operator acceptance.
    Pending,
    /// Active device.
    Active,
    /// Rejected by operator/revocation/stale target.
    Rejected,
    /// Pending TTL expired.
    Expired,
    /// Revoked (accepted re-enrollment replacement).
    Revoked,
}

/// One device record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentDeviceRecord {
    /// Device node id.
    pub node_id: NodeId,
    /// Effective/assigned hostname.
    pub hostname: String,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Display code from the redeemed request.
    pub display_code: DisplayCode,
    /// Display label from the redeemed request.
    pub display_label: DisplayLabel,
    /// First request time.
    pub first_seen_at: Timestamp,
    /// Device state.
    pub state: EnrollmentDeviceState,
    /// Redeemed token id.
    pub token_id: String,
    /// Old device this pending replacement targets.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// New device that replaced this revoked record.
    #[serde(default)]
    pub replaced_by: Option<NodeId>,
    /// Pending expiry, when it was pending.
    #[serde(default)]
    pub pending_expires_at: Option<Timestamp>,
    /// Activation time (single-device redemption or acceptance).
    #[serde(default)]
    pub enrolled_at: Option<Timestamp>,
    /// Operator acceptance time.
    #[serde(default)]
    pub accepted_at: Option<Timestamp>,
    /// Operator principal that accepted.
    #[serde(default)]
    pub accepted_by: Option<String>,
    /// Operator rejection time.
    #[serde(default)]
    pub rejected_at: Option<Timestamp>,
    /// Operator principal that rejected.
    #[serde(default)]
    pub rejected_by: Option<String>,
    /// Rejection reason.
    #[serde(default)]
    pub reject_reason: Option<String>,
    /// Expiry time.
    #[serde(default)]
    pub expired_at: Option<Timestamp>,
    /// Revocation time (re-enrollment replacement).
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
    /// Revocation reason.
    #[serde(default)]
    pub revocation_reason: Option<String>,
    /// Optional operator-assigned existing profile/config reference.
    #[serde(default)]
    pub profile: Option<String>,
}

/// Token list filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenStatusFilter {
    /// Active tokens only.
    Active,
    /// Revoked tokens only.
    Revoked,
    /// Expired tokens only.
    Expired,
    /// Every retained token record.
    #[default]
    All,
}

/// Device list filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeviceStateFilter {
    /// Pending devices only (default list).
    #[default]
    Pending,
    /// Active devices only.
    Active,
    /// Rejected devices only.
    Rejected,
    /// Expired devices only.
    Expired,
    /// Revoked devices only.
    Revoked,
    /// Every retained device record.
    All,
}

/// Secret-free token metadata summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentTokenSummary {
    /// Token id.
    pub token_id: String,
    /// Token kind.
    pub kind: TokenKind,
    /// Issuing operator display id.
    pub issued_by: String,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Maximum uses.
    pub max_uses: u32,
    /// Recorded uses count.
    pub used: u32,
    /// Optional host binding.
    #[serde(default)]
    pub host_binding: Option<String>,
    /// Optional replaced old device.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// Derived status at read time.
    pub status: TokenStatus,
    /// Revocation time.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
    /// Revoking operator display id.
    #[serde(default)]
    pub revoked_by: Option<String>,
    /// Revocation reason.
    #[serde(default)]
    pub revoke_reason: Option<String>,
}

/// Secret-free device summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct EnrollmentDeviceSummary {
    /// Device node id.
    pub node_id: NodeId,
    /// Effective/assigned hostname.
    pub hostname: String,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Display code.
    pub display_code: DisplayCode,
    /// Display label.
    pub display_label: DisplayLabel,
    /// First-seen time.
    pub first_seen_at: Timestamp,
    /// Device state.
    pub state: EnrollmentDeviceState,
    /// Token id.
    pub token_id: String,
    /// Token kind, when the token record is still retained.
    #[serde(default)]
    pub token_kind: Option<TokenKind>,
    /// Re-enrollment marker.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// Replaced-by marker.
    #[serde(default)]
    pub replaced_by: Option<NodeId>,
    /// Pending expiry.
    #[serde(default)]
    pub pending_expires_at: Option<Timestamp>,
    /// Activation time.
    #[serde(default)]
    pub enrolled_at: Option<Timestamp>,
    /// Acceptance time.
    #[serde(default)]
    pub accepted_at: Option<Timestamp>,
    /// Accepting operator display id.
    #[serde(default)]
    pub accepted_by: Option<String>,
    /// Rejection time.
    #[serde(default)]
    pub rejected_at: Option<Timestamp>,
    /// Rejecting operator display id.
    #[serde(default)]
    pub rejected_by: Option<String>,
    /// Rejection reason.
    #[serde(default)]
    pub reject_reason: Option<String>,
    /// Expiry time.
    #[serde(default)]
    pub expired_at: Option<Timestamp>,
    /// Revocation time.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
    /// Revocation reason.
    #[serde(default)]
    pub revocation_reason: Option<String>,
    /// Operator-assigned profile/config reference.
    #[serde(default)]
    pub profile: Option<String>,
}

/// Audit/event transition produced by registry mutations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    /// Token issued.
    TokenIssued {
        /// Token id.
        token_id: String,
        /// Kind.
        kind: TokenKind,
        /// Issuing principal display id.
        issued_by: String,
        /// Expiry.
        expires_at: Timestamp,
        /// Max uses.
        max_uses: u32,
        /// Host binding.
        host_binding: Option<String>,
        /// Replaces old node.
        replaces_node_id: Option<NodeId>,
    },
    /// Token revoked (and optionally pending uses cancelled).
    TokenRevoked {
        /// Token id.
        token_id: String,
        /// Revoking principal display id.
        revoked_by: String,
        /// Revocation time.
        revoked_at: Timestamp,
        /// Optional reason.
        reason: Option<String>,
        /// Pending node ids cancelled to rejected.
        cancelled_nodes: Vec<NodeId>,
    },
    /// Pending device registered.
    DevicePending {
        /// Node id.
        node_id: NodeId,
        /// Effective hostname.
        hostname: String,
        /// Token id.
        token_id: String,
        /// Display code.
        display_code: DisplayCode,
        /// Display label.
        display_label: DisplayLabel,
        /// First seen.
        first_seen_at: Timestamp,
        /// Pending expiry.
        pending_expires_at: Timestamp,
        /// Re-enrollment marker.
        replaces_node_id: Option<NodeId>,
    },
    /// Device became active (single-device redemption or operator accept).
    DeviceActive {
        /// Node id.
        node_id: NodeId,
        /// Hostname.
        hostname: String,
        /// Token id.
        token_id: String,
        /// First seen.
        first_seen_at: Timestamp,
        /// Enrolled/activated time.
        enrolled_at: Timestamp,
        /// Re-enrollment marker.
        replaces_node_id: Option<NodeId>,
    },
    /// Device rejected (operator, revoke cancellation or stale target).
    DeviceRejected {
        /// Node id.
        node_id: NodeId,
        /// Token id.
        token_id: String,
        /// Optional reason.
        reason: Option<String>,
    },
    /// Pending device expired by cleanup.
    DeviceExpired {
        /// Node id.
        node_id: NodeId,
        /// Token id.
        token_id: String,
        /// Expiry time.
        expired_at: Timestamp,
    },
    /// Old device revoked by accepted re-enrollment.
    DeviceReplaced {
        /// Old node id.
        old_node_id: NodeId,
        /// New node id.
        new_node_id: NodeId,
        /// Hostname.
        hostname: String,
        /// Token id.
        token_id: String,
    },
}

/// Redeemed request result used to build the signed response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedeemOutcome {
    /// Active or pending status.
    pub status: EnrollmentResponseStatus,
    /// Token id.
    pub token_id: String,
    /// Node id.
    pub node_id: NodeId,
    /// Coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Tenant.
    pub tenant: String,
    /// Trust domain.
    pub trust_domain: String,
    /// Effective hostname.
    pub hostname: String,
    /// Re-enrollment echo.
    pub replaces_node_id: Option<NodeId>,
    /// First seen time.
    pub first_seen_at: Timestamp,
    /// Enrolled time when active.
    pub enrolled_at: Option<Timestamp>,
    /// Pending expiry when pending.
    pub pending_expires_at: Option<Timestamp>,
    /// Whether this was an idempotent retry of an existing use.
    pub idempotent_retry: bool,
}

/// Version-1 coordinator registry document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRegistryDocument {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Coordinator tenant binding.
    pub tenant: String,
    /// Coordinator trust-domain binding.
    pub trust_domain: String,
    /// Retained token records.
    #[serde(default)]
    pub tokens: BTreeMap<String, EnrollmentTokenRecord>,
    /// Device records.
    #[serde(default)]
    pub devices: BTreeMap<NodeId, EnrollmentDeviceRecord>,
    /// Active hostname index only.
    #[serde(default)]
    pub hostnames: BTreeMap<String, NodeId>,
    /// Persisted transition counters.
    #[serde(default)]
    pub counters: EnrollmentCounters,
}

fn validate_hostname_value(value: &str) -> Result<(), EnrollmentError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || value.len() > 255 || value.chars().any(char::is_control) {
        return Err(EnrollmentError::InvalidRequest);
    }
    Ok(())
}

fn validate_profile_value(value: &str) -> Result<(), EnrollmentError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || value.chars().count() > 128 || value.chars().any(char::is_control) {
        return Err(EnrollmentError::InvalidRequest);
    }
    Ok(())
}

fn validate_reason_value(value: &str) -> Result<(), EnrollmentError> {
    if value.chars().count() > 256 || value.chars().any(char::is_control) {
        return Err(EnrollmentError::InvalidRequest);
    }
    Ok(())
}

impl EnrollmentRegistryDocument {
    /// Creates an empty document bound to a coordinator.
    pub fn new(coordinator_node_id: NodeId, tenant: String, trust_domain: String) -> Self {
        Self {
            schema_version: ENROLLMENT_REGISTRY_SCHEMA_VERSION,
            coordinator_node_id,
            tenant,
            trust_domain,
            tokens: BTreeMap::new(),
            devices: BTreeMap::new(),
            hostnames: BTreeMap::new(),
            counters: EnrollmentCounters::default(),
        }
    }

    /// Fail-closed structural/binding validation of a loaded document.
    pub fn validate(
        &self,
        coordinator_node_id: &NodeId,
        tenant: &str,
        trust_domain: &str,
    ) -> Result<(), EnrollmentError> {
        if self.schema_version != ENROLLMENT_REGISTRY_SCHEMA_VERSION {
            return Err(EnrollmentError::InvalidState);
        }
        if &self.coordinator_node_id != coordinator_node_id
            || self.tenant != tenant
            || self.trust_domain != trust_domain
        {
            return Err(EnrollmentError::InvalidState);
        }
        for (token_id, record) in &self.tokens {
            if &record.token_id != token_id || record.uses.len() > record.max_uses as usize {
                return Err(EnrollmentError::InvalidState);
            }
            for (node_id, use_record) in &record.uses {
                if &use_record.node_id != node_id {
                    return Err(EnrollmentError::InvalidState);
                }
            }
        }
        for (node_id, record) in &self.devices {
            if &record.node_id != node_id {
                return Err(EnrollmentError::InvalidState);
            }
        }
        for (hostname, node_id) in &self.hostnames {
            let active = self.devices.get(node_id).is_some_and(|device| {
                device.state == EnrollmentDeviceState::Active && &device.hostname == hostname
            });
            if !active {
                return Err(EnrollmentError::InvalidState);
            }
        }
        Ok(())
    }

    /// Derived token status.
    pub fn token_status(&self, token_id: &str, now: Timestamp) -> Option<TokenStatus> {
        self.tokens.get(token_id).map(|record| record.status(now))
    }

    /// Current pending device count.
    pub fn pending_device_count(&self) -> usize {
        self.devices
            .values()
            .filter(|device| device.state == EnrollmentDeviceState::Pending)
            .count()
    }

    /// Current active device count.
    pub fn active_device_count(&self) -> usize {
        self.devices
            .values()
            .filter(|device| device.state == EnrollmentDeviceState::Active)
            .count()
    }

    /// Current active token count at `now`.
    pub fn active_token_count(&self, now: Timestamp) -> usize {
        self.tokens
            .values()
            .filter(|token| token.status(now) == TokenStatus::Active)
            .count()
    }

    /// Secret-free token metadata list filtered and ordered by token id.
    pub fn list_tokens(
        &self,
        filter: TokenStatusFilter,
        now: Timestamp,
    ) -> Vec<EnrollmentTokenSummary> {
        self.tokens
            .values()
            .filter(|token| match filter {
                TokenStatusFilter::All => true,
                TokenStatusFilter::Active => token.status(now) == TokenStatus::Active,
                TokenStatusFilter::Revoked => token.status(now) == TokenStatus::Revoked,
                TokenStatusFilter::Expired => token.status(now) == TokenStatus::Expired,
            })
            .map(|token| EnrollmentTokenSummary {
                token_id: token.token_id.clone(),
                kind: token.kind,
                issued_by: token.issued_by.clone(),
                issued_at: token.issued_at,
                expires_at: token.expires_at,
                max_uses: token.max_uses,
                used: token.uses.len() as u32,
                host_binding: token.host_binding.clone(),
                replaces_node_id: token.replaces_node_id,
                status: token.status(now),
                revoked_at: token.revoked_at,
                revoked_by: token.revoked_by.clone(),
                revoke_reason: token.revoke_reason.clone(),
            })
            .collect()
    }

    /// Secret-free device list filtered and sorted by first_seen_at then node
    /// id.
    pub fn list_devices(&self, filter: DeviceStateFilter) -> Vec<EnrollmentDeviceSummary> {
        let mut devices: Vec<&EnrollmentDeviceRecord> = self
            .devices
            .values()
            .filter(|device| match filter {
                DeviceStateFilter::All => true,
                DeviceStateFilter::Pending => device.state == EnrollmentDeviceState::Pending,
                DeviceStateFilter::Active => device.state == EnrollmentDeviceState::Active,
                DeviceStateFilter::Rejected => device.state == EnrollmentDeviceState::Rejected,
                DeviceStateFilter::Expired => device.state == EnrollmentDeviceState::Expired,
                DeviceStateFilter::Revoked => device.state == EnrollmentDeviceState::Revoked,
            })
            .collect();
        devices.sort_by(|left, right| {
            left.first_seen_at
                .cmp(&right.first_seen_at)
                .then_with(|| left.node_id.cmp(&right.node_id))
        });
        devices
            .into_iter()
            .map(|device| EnrollmentDeviceSummary {
                node_id: device.node_id,
                hostname: device.hostname.clone(),
                tenant: device.tenant.clone(),
                trust_domain: device.trust_domain.clone(),
                labels: device.labels.clone(),
                display_code: device.display_code.clone(),
                display_label: device.display_label.clone(),
                first_seen_at: device.first_seen_at,
                state: device.state,
                token_id: device.token_id.clone(),
                token_kind: self.tokens.get(&device.token_id).map(|token| token.kind),
                replaces_node_id: device.replaces_node_id,
                replaced_by: device.replaced_by,
                pending_expires_at: device.pending_expires_at,
                enrolled_at: device.enrolled_at,
                accepted_at: device.accepted_at,
                accepted_by: device.accepted_by.clone(),
                rejected_at: device.rejected_at,
                rejected_by: device.rejected_by.clone(),
                reject_reason: device.reject_reason.clone(),
                expired_at: device.expired_at,
                revoked_at: device.revoked_at,
                revocation_reason: device.revocation_reason.clone(),
                profile: device.profile.clone(),
            })
            .collect()
    }

    /// Deterministic cleanup: expires pending devices/uses and prunes
    /// eligible token records. Pure in-memory mutation; the caller persists.
    pub fn cleanup(&mut self, now: Timestamp) -> Vec<Transition> {
        let mut transitions = Vec::new();
        let expired: Vec<(NodeId, String, Timestamp)> = self
            .devices
            .iter()
            .filter_map(|(node_id, device)| {
                if device.state == EnrollmentDeviceState::Pending
                    && device.pending_expires_at.is_some_and(|until| until <= now)
                {
                    Some((
                        *node_id,
                        device.token_id.clone(),
                        device.pending_expires_at.unwrap_or(now),
                    ))
                } else {
                    None
                }
            })
            .collect();
        for (node_id, token_id, _) in expired {
            let Some(device) = self.devices.get_mut(&node_id) else {
                continue;
            };
            device.state = EnrollmentDeviceState::Expired;
            device.expired_at = Some(now);
            if let Some(token) = self.tokens.get_mut(&token_id) {
                if let Some(use_record) = token.uses.get_mut(&node_id) {
                    if use_record.state == TokenUseState::Pending {
                        use_record.state = TokenUseState::Expired;
                        use_record.updated_at = now;
                    }
                }
            }
            self.counters.devices_expired = self.counters.devices_expired.saturating_add(1);
            transitions.push(Transition::DeviceExpired {
                node_id,
                token_id,
                expired_at: now,
            });
        }
        // Mark any orphaned pending token use whose pending_expires_at elapsed.
        for (token_id, token) in self.tokens.iter_mut() {
            for (node_id, use_record) in token.uses.iter_mut() {
                if use_record.state == TokenUseState::Pending
                    && use_record.pending_expires_at <= now
                    && !self.devices.contains_key(node_id)
                {
                    use_record.state = TokenUseState::Expired;
                    use_record.updated_at = now;
                    transitions.push(Transition::DeviceExpired {
                        node_id: *node_id,
                        token_id: token_id.clone(),
                        expired_at: now,
                    });
                }
            }
        }
        let grace = chrono::Duration::seconds(TOKEN_RECORD_RETENTION_GRACE_SECS as i64);
        let prune: Vec<String> = self
            .tokens
            .iter()
            .filter_map(|(token_id, token)| {
                if now >= token.expires_at
                    && !token.has_pending_use()
                    && now >= token.expires_at + grace
                {
                    Some(token_id.clone())
                } else {
                    None
                }
            })
            .collect();
        for token_id in prune {
            self.tokens.remove(&token_id);
        }
        transitions
    }

    /// Records an issued token metadata record. Caller validated signature and
    /// bound the credential to `token`.
    pub fn issue(
        &mut self,
        token: &EnrollmentTokenV1,
        now: Timestamp,
        max_tokens: u32,
    ) -> (
        Result<EnrollmentTokenRecord, EnrollmentError>,
        Vec<Transition>,
    ) {
        let mut transitions = self.cleanup(now);
        let result = (|| {
            token.validate_fields()?;
            if token.coordinator_node_id != self.coordinator_node_id {
                return Err(EnrollmentError::WrongCoordinator);
            }
            if token.tenant != self.tenant {
                return Err(EnrollmentError::WrongTenant);
            }
            if token.trust_domain != self.trust_domain {
                return Err(EnrollmentError::WrongTrustDomain);
            }
            if self.tokens.contains_key(&token.token_id) {
                return Err(EnrollmentError::InvalidToken);
            }
            if self.tokens.len() >= max_tokens as usize {
                return Err(EnrollmentError::RegistryFull);
            }
            let record = EnrollmentTokenRecord {
                token_id: token.token_id.clone(),
                kind: token.kind,
                issued_by: token.issued_by.clone(),
                issued_at: token.issued_at,
                expires_at: token.expires_at,
                max_uses: token.max_uses,
                host_binding: token.host_binding.clone(),
                replaces_node_id: token.replaces_node_id,
                revoked_at: None,
                revoked_by: None,
                revoke_reason: None,
                uses: BTreeMap::new(),
            };
            self.tokens.insert(record.token_id.clone(), record.clone());
            self.counters.token_issued = self.counters.token_issued.saturating_add(1);
            transitions.push(Transition::TokenIssued {
                token_id: token.token_id.clone(),
                kind: token.kind,
                issued_by: token.issued_by.clone(),
                expires_at: token.expires_at,
                max_uses: token.max_uses,
                host_binding: token.host_binding.clone(),
                replaces_node_id: token.replaces_node_id,
            });
            Ok(record)
        })();
        (result, transitions)
    }

    /// Idempotently revokes a token; cancels pending uses/devices of that
    /// token while leaving active devices active.
    pub fn revoke(
        &mut self,
        token_id: &str,
        revoked_by: &str,
        reason: Option<String>,
        now: Timestamp,
    ) -> (
        Result<EnrollmentTokenRecord, EnrollmentError>,
        Vec<Transition>,
    ) {
        let mut transitions = self.cleanup(now);
        let result = (|| {
            if let Some(reason) = &reason {
                validate_reason_value(reason)?;
            }
            let (record, already_revoked) = {
                let record = self.tokens.get(token_id).ok_or(EnrollmentError::NotFound)?;
                (record.clone(), record.revoked_at.is_some())
            };
            if already_revoked {
                return Ok(record);
            }
            let mut cancelled = Vec::new();
            if let Some(token) = self.tokens.get_mut(token_id) {
                token.revoked_at = Some(now);
                token.revoked_by = Some(revoked_by.to_string());
                token.revoke_reason = reason.clone();
                for (node_id, use_record) in token.uses.iter_mut() {
                    if use_record.state == TokenUseState::Pending {
                        use_record.state = TokenUseState::Rejected;
                        use_record.updated_at = now;
                        cancelled.push(*node_id);
                    }
                }
            }
            cancelled.sort();
            for node_id in &cancelled {
                if let Some(device) = self.devices.get_mut(node_id) {
                    if device.state == EnrollmentDeviceState::Pending && device.token_id == token_id
                    {
                        device.state = EnrollmentDeviceState::Rejected;
                        device.rejected_at = Some(now);
                        device.rejected_by = Some(revoked_by.to_string());
                        device.reject_reason = Some("token_revoked".to_string());
                        self.counters.devices_rejected =
                            self.counters.devices_rejected.saturating_add(1);
                        transitions.push(Transition::DeviceRejected {
                            node_id: *node_id,
                            token_id: token_id.to_string(),
                            reason: Some("token_revoked".to_string()),
                        });
                    }
                }
            }
            self.counters.token_revoked = self.counters.token_revoked.saturating_add(1);
            transitions.push(Transition::TokenRevoked {
                token_id: token_id.to_string(),
                cancelled_nodes: cancelled,
                revoked_by: revoked_by.to_string(),
                revoked_at: now,
                reason,
            });
            self.tokens
                .get(token_id)
                .cloned()
                .ok_or(EnrollmentError::NotFound)
        })();
        (result, transitions)
    }

    fn stale_reenrollment_target(&self, device: &EnrollmentDeviceRecord) -> bool {
        let Some(old_node_id) = device.replaces_node_id else {
            return false;
        };
        let Some(old) = self.devices.get(&old_node_id) else {
            return true;
        };
        old.state != EnrollmentDeviceState::Active
            || old.hostname != device.hostname
            || self.hostnames.get(&old.hostname) != Some(&old_node_id)
            || self
                .tokens
                .get(&device.token_id)
                .and_then(|token| token.host_binding.as_deref())
                .is_none_or(|binding| binding != old.hostname)
    }

    fn reject_stale_reenrollment(
        &mut self,
        node_id: NodeId,
        now: Timestamp,
        transitions: &mut Vec<Transition>,
    ) {
        let token_id = match self.devices.get_mut(&node_id) {
            Some(device) if device.state == EnrollmentDeviceState::Pending => {
                device.state = EnrollmentDeviceState::Rejected;
                device.rejected_at = Some(now);
                device.reject_reason = Some("old_key_not_active".to_string());
                device.token_id.clone()
            }
            _ => return,
        };
        if let Some(token) = self.tokens.get_mut(&token_id) {
            if let Some(use_record) = token.uses.get_mut(&node_id) {
                use_record.state = TokenUseState::Rejected;
                use_record.updated_at = now;
            }
        }
        self.counters.devices_rejected = self.counters.devices_rejected.saturating_add(1);
        transitions.push(Transition::DeviceRejected {
            node_id,
            token_id,
            reason: Some("old_key_not_active".to_string()),
        });
    }

    /// Accepts a pending device, or returns the active record idempotently.
    pub fn accept(
        &mut self,
        node_id: NodeId,
        hostname: Option<String>,
        profile: Option<String>,
        accepted_by: &str,
        now: Timestamp,
    ) -> (
        Result<EnrollmentDeviceRecord, EnrollmentError>,
        Vec<Transition>,
    ) {
        let mut transitions = self.cleanup(now);
        let result = (|| {
            if let Some(hostname) = &hostname {
                validate_hostname_value(hostname)?;
            }
            if let Some(profile) = &profile {
                validate_profile_value(profile)?;
            }
            let device = self
                .devices
                .get(&node_id)
                .cloned()
                .ok_or(EnrollmentError::NotFound)?;
            match device.state {
                EnrollmentDeviceState::Active => return Ok(device),
                EnrollmentDeviceState::Rejected => return Err(EnrollmentError::NotPending),
                EnrollmentDeviceState::Expired => return Err(EnrollmentError::PendingExpired),
                EnrollmentDeviceState::Revoked => return Err(EnrollmentError::KeyRevoked),
                EnrollmentDeviceState::Pending => {}
            }
            if let Some(old_node_id) = device.replaces_node_id {
                let token_binding = self
                    .tokens
                    .get(&device.token_id)
                    .and_then(|token| token.host_binding.clone())
                    .ok_or(EnrollmentError::InvalidState)?;
                if let Some(requested) = &hostname {
                    if requested != &token_binding {
                        return Err(EnrollmentError::RequestMismatch);
                    }
                }
                if self.stale_reenrollment_target(&device) {
                    self.reject_stale_reenrollment(node_id, now, &mut transitions);
                    return Err(EnrollmentError::ReEnrollmentTarget);
                }
                let old = self
                    .devices
                    .get(&old_node_id)
                    .cloned()
                    .ok_or(EnrollmentError::ReEnrollmentTarget)?;
                // Atomically revoke the old key and activate the new one.
                if let Some(old_record) = self.devices.get_mut(&old_node_id) {
                    old_record.state = EnrollmentDeviceState::Revoked;
                    old_record.revoked_at = Some(now);
                    old_record.revocation_reason = Some("re_enrolled".to_string());
                    old_record.replaced_by = Some(node_id);
                }
                if let Some(old_token) = self.tokens.get_mut(&old.token_id) {
                    if let Some(old_use) = old_token.uses.get_mut(&old_node_id) {
                        old_use.state = TokenUseState::Replaced;
                        old_use.updated_at = now;
                    }
                }
                let new_hostname = token_binding;
                let token_id = device.token_id.clone();
                let first_seen_at = device.first_seen_at;
                if let Some(new_device) = self.devices.get_mut(&node_id) {
                    new_device.state = EnrollmentDeviceState::Active;
                    new_device.hostname = new_hostname.clone();
                    new_device.enrolled_at = Some(now);
                    new_device.accepted_at = Some(now);
                    new_device.accepted_by = Some(accepted_by.to_string());
                    new_device.profile = profile;
                }
                if let Some(token) = self.tokens.get_mut(&token_id) {
                    if let Some(use_record) = token.uses.get_mut(&node_id) {
                        use_record.state = TokenUseState::Active;
                        use_record.updated_at = now;
                    }
                }
                self.hostnames.insert(new_hostname.clone(), node_id);
                self.counters.devices_replaced = self.counters.devices_replaced.saturating_add(1);
                transitions.push(Transition::DeviceReplaced {
                    old_node_id,
                    new_node_id: node_id,
                    hostname: new_hostname.clone(),
                    token_id: token_id.clone(),
                });
                transitions.push(Transition::DeviceActive {
                    node_id,
                    hostname: new_hostname,
                    token_id,
                    first_seen_at,
                    enrolled_at: now,
                    replaces_node_id: Some(old_node_id),
                });
                return self
                    .devices
                    .get(&node_id)
                    .cloned()
                    .ok_or(EnrollmentError::InvalidState);
            }

            let assigned_hostname = match hostname {
                Some(requested) => {
                    if let Some(existing) = self.hostnames.get(&requested) {
                        if existing != &node_id {
                            return Err(EnrollmentError::HostnameConflict);
                        }
                    }
                    requested
                }
                None => device.hostname.clone(),
            };
            if let Some(existing) = self.hostnames.get(&assigned_hostname) {
                if existing != &node_id {
                    return Err(EnrollmentError::HostnameConflict);
                }
            }
            let token_id = device.token_id.clone();
            let first_seen_at = device.first_seen_at;
            if let Some(active) = self.devices.get_mut(&node_id) {
                active.state = EnrollmentDeviceState::Active;
                active.hostname = assigned_hostname.clone();
                active.enrolled_at = Some(now);
                active.accepted_at = Some(now);
                active.accepted_by = Some(accepted_by.to_string());
                active.profile = profile;
            }
            if let Some(token) = self.tokens.get_mut(&token_id) {
                if let Some(use_record) = token.uses.get_mut(&node_id) {
                    use_record.state = TokenUseState::Active;
                    use_record.updated_at = now;
                }
            }
            self.hostnames.insert(assigned_hostname.clone(), node_id);
            transitions.push(Transition::DeviceActive {
                node_id,
                hostname: assigned_hostname,
                token_id,
                first_seen_at,
                enrolled_at: now,
                replaces_node_id: None,
            });
            self.devices
                .get(&node_id)
                .cloned()
                .ok_or(EnrollmentError::InvalidState)
        })();
        (result, transitions)
    }

    /// Rejects a pending device idempotently.
    pub fn reject(
        &mut self,
        node_id: NodeId,
        reason: Option<String>,
        rejected_by: &str,
        now: Timestamp,
    ) -> (
        Result<EnrollmentDeviceRecord, EnrollmentError>,
        Vec<Transition>,
    ) {
        let mut transitions = self.cleanup(now);
        let result = (|| {
            if let Some(reason) = &reason {
                validate_reason_value(reason)?;
            }
            let device = self
                .devices
                .get(&node_id)
                .cloned()
                .ok_or(EnrollmentError::NotFound)?;
            match device.state {
                EnrollmentDeviceState::Rejected => return Ok(device),
                EnrollmentDeviceState::Active => return Err(EnrollmentError::NotPending),
                EnrollmentDeviceState::Expired => return Err(EnrollmentError::PendingExpired),
                EnrollmentDeviceState::Revoked => return Err(EnrollmentError::KeyRevoked),
                EnrollmentDeviceState::Pending => {}
            }
            let token_id = device.token_id.clone();
            if let Some(stored) = self.devices.get_mut(&node_id) {
                stored.state = EnrollmentDeviceState::Rejected;
                stored.rejected_at = Some(now);
                stored.rejected_by = Some(rejected_by.to_string());
                stored.reject_reason = reason.clone();
            }
            if let Some(token) = self.tokens.get_mut(&token_id) {
                if let Some(use_record) = token.uses.get_mut(&node_id) {
                    use_record.state = TokenUseState::Rejected;
                    use_record.updated_at = now;
                }
            }
            self.counters.devices_rejected = self.counters.devices_rejected.saturating_add(1);
            transitions.push(Transition::DeviceRejected {
                node_id,
                token_id,
                reason,
            });
            self.devices
                .get(&node_id)
                .cloned()
                .ok_or(EnrollmentError::InvalidState)
        })();
        (result, transitions)
    }

    /// Validates and redeems one enrollment request in the spec's 10-step
    /// check order (steps 1/2/9 rate-limit and bounds are performed by callers
    /// as noted; bounds are checked first here as well, and `check_nonce`
    /// performs the in-memory nonce guard check right before the mutation).
    pub fn redeem(
        &mut self,
        request: &EnrollmentRequestV1,
        session_node_id: NodeId,
        pending_ttl_secs: u64,
        max_pending_devices: u32,
        now: Timestamp,
        check_nonce: &mut dyn FnMut(&Nonce) -> Result<(), EnrollmentError>,
    ) -> (Result<RedeemOutcome, EnrollmentError>, Vec<Transition>) {
        self.redeem_with_mode(
            request,
            session_node_id,
            pending_ttl_secs,
            max_pending_devices,
            now,
            false,
            check_nonce,
        )
    }

    /// Like [`Self::redeem`], with an explicit `retry_only` mode for full
    /// sessions: only an existing `(token_id, node_id)` use may be returned;
    /// a new use from an already active key fails `enrollment.duplicate_node`.
    #[allow(clippy::too_many_arguments)]
    pub fn redeem_with_mode(
        &mut self,
        request: &EnrollmentRequestV1,
        session_node_id: NodeId,
        pending_ttl_secs: u64,
        max_pending_devices: u32,
        now: Timestamp,
        retry_only: bool,
        check_nonce: &mut dyn FnMut(&Nonce) -> Result<(), EnrollmentError>,
    ) -> (Result<RedeemOutcome, EnrollmentError>, Vec<Transition>) {
        let mut transitions = self.cleanup(now);
        let result = (|| {
            // Step 1: request field bounds (including token JSON size).
            request.validate_fields()?;
            let token = &request.token;

            // Step 3: token structural fields, coordinator binding, signature.
            token.validate_fields()?;
            if token.coordinator_node_id != self.coordinator_node_id {
                return Err(EnrollmentError::WrongCoordinator);
            }
            token.verify_signature(&self.coordinator_node_id)?;

            // Step 4: token time window; existing recorded use may recover
            // after expiry while retained and not revoked (checked in step 6).
            let existing_use_peek = self
                .tokens
                .get(&token.token_id)
                .and_then(|record| record.uses.get(&session_node_id))
                .cloned();
            let known_device_for_token = self
                .devices
                .get(&session_node_id)
                .is_some_and(|device| device.token_id == token.token_id);
            let skew = chrono::Duration::seconds(CLOCK_SKEW_SECS as i64);
            if now + skew < token.issued_at {
                return Err(EnrollmentError::TokenNotYetValid);
            }
            if now >= token.expires_at && existing_use_peek.is_none() && !known_device_for_token {
                return Err(EnrollmentError::TokenExpired);
            }

            // Step 5: coordinator tenant/trust-domain bindings.
            if token.tenant != self.tenant {
                return Err(EnrollmentError::WrongTenant);
            }
            if token.trust_domain != self.trust_domain {
                return Err(EnrollmentError::WrongTrustDomain);
            }

            // Step 6: registry presence and revocation.
            let record = self
                .tokens
                .get(&token.token_id)
                .cloned()
                .ok_or(EnrollmentError::TokenUnknown)?;
            if record.revoked_at.is_some() {
                return Err(EnrollmentError::TokenRevoked);
            }

            // Step 7: remaining uses / idempotent retry detection.
            let existing_use = record.uses.get(&session_node_id).cloned();
            if existing_use.is_none() && record.uses.len() >= record.max_uses as usize {
                return Err(EnrollmentError::TokenExhausted);
            }

            // Step 8: request signature, session/key binding, time window,
            // token/request binding, stored retry fields and target rules.
            request.verify_signature()?;
            if request.node_id != session_node_id {
                return Err(EnrollmentError::SessionKeyMismatch);
            }
            request.verify_time(now)?;
            if record.token_id != token.token_id
                || record.kind != token.kind
                || record.max_uses != token.max_uses
                || record.expires_at != token.expires_at
                || record.host_binding != token.host_binding
                || record.replaces_node_id != token.replaces_node_id
            {
                return Err(EnrollmentError::RequestMismatch);
            }
            if request.tenant != token.tenant || request.trust_domain != token.trust_domain {
                return Err(EnrollmentError::RequestMismatch);
            }
            if let Some(binding) = &token.host_binding {
                if &request.hostname != binding {
                    return Err(EnrollmentError::RequestMismatch);
                }
            }
            let labels_match = |use_record: &TokenUseRecord| {
                use_record.hostname == request.hostname
                    && use_record.labels == request.labels
                    && use_record.display_code == request.display_code
                    && use_record.display_label == request.display_label
            };
            if let Some(use_record) = &existing_use {
                if !labels_match(use_record) {
                    return Err(EnrollmentError::RequestMismatch);
                }
            }

            let existing_device = self.devices.get(&session_node_id).cloned();

            if retry_only && existing_use.is_none() {
                return Err(EnrollmentError::DuplicateNode);
            }

            if let Some(use_record) = existing_use {
                let Some(device) = existing_device else {
                    return Err(EnrollmentError::InvalidState);
                };
                if device.state == EnrollmentDeviceState::Revoked {
                    return Err(EnrollmentError::KeyRevoked);
                }
                let outcome = match use_record.state {
                    TokenUseState::Active => {
                        if device.state != EnrollmentDeviceState::Active {
                            return Err(EnrollmentError::InvalidState);
                        }
                        RedeemOutcome {
                            status: EnrollmentResponseStatus::Active,
                            token_id: token.token_id.clone(),
                            node_id: session_node_id,
                            coordinator_node_id: self.coordinator_node_id,
                            tenant: self.tenant.clone(),
                            trust_domain: self.trust_domain.clone(),
                            hostname: device.hostname.clone(),
                            replaces_node_id: device.replaces_node_id,
                            first_seen_at: use_record.first_seen_at,
                            enrolled_at: device.enrolled_at,
                            pending_expires_at: None,
                            idempotent_retry: true,
                        }
                    }
                    TokenUseState::Pending => {
                        if device.state == EnrollmentDeviceState::Pending
                            && device.replaces_node_id.is_some()
                            && self.stale_reenrollment_target(&device)
                        {
                            self.reject_stale_reenrollment(session_node_id, now, &mut transitions);
                            return Err(EnrollmentError::ReEnrollmentTarget);
                        }
                        if device.state != EnrollmentDeviceState::Pending {
                            return match device.state {
                                EnrollmentDeviceState::Expired => {
                                    Err(EnrollmentError::PendingExpired)
                                }
                                EnrollmentDeviceState::Rejected => {
                                    Err(EnrollmentError::PendingRejected)
                                }
                                EnrollmentDeviceState::Revoked => Err(EnrollmentError::KeyRevoked),
                                _ => Err(EnrollmentError::InvalidState),
                            };
                        }
                        RedeemOutcome {
                            status: EnrollmentResponseStatus::Pending,
                            token_id: token.token_id.clone(),
                            node_id: session_node_id,
                            coordinator_node_id: self.coordinator_node_id,
                            tenant: self.tenant.clone(),
                            trust_domain: self.trust_domain.clone(),
                            hostname: device.hostname.clone(),
                            replaces_node_id: device.replaces_node_id,
                            first_seen_at: use_record.first_seen_at,
                            enrolled_at: None,
                            pending_expires_at: device.pending_expires_at,
                            idempotent_retry: true,
                        }
                    }
                    TokenUseState::Rejected => return Err(EnrollmentError::PendingRejected),
                    TokenUseState::Expired => return Err(EnrollmentError::PendingExpired),
                    TokenUseState::Replaced => return Err(EnrollmentError::KeyRevoked),
                };
                // Nonce check happens after all validation and before any
                // state write (step 9).
                let retry_outcome = outcome;
                check_nonce(&request.nonce)?;
                return Ok(retry_outcome);
            }

            // New use: target constraints before any write.
            if let Some(old_node_id) = token.replaces_node_id {
                if session_node_id == old_node_id {
                    return Err(EnrollmentError::ReEnrollmentMismatch);
                }
            }
            if let Some(device) = &existing_device {
                match device.state {
                    EnrollmentDeviceState::Revoked => return Err(EnrollmentError::KeyRevoked),
                    EnrollmentDeviceState::Active => return Err(EnrollmentError::DuplicateNode),
                    EnrollmentDeviceState::Pending => return Err(EnrollmentError::PendingConflict),
                    EnrollmentDeviceState::Rejected | EnrollmentDeviceState::Expired => {}
                }
            }
            let derived_name = format!("node-{}", &session_node_id.to_hex()[..12]);
            if let Some(old_node_id) = token.replaces_node_id {
                let Some(old) = self.devices.get(&old_node_id) else {
                    return Err(EnrollmentError::ReEnrollmentTarget);
                };
                if old.state != EnrollmentDeviceState::Active
                    || old.tenant != self.tenant
                    || old.trust_domain != self.trust_domain
                    || self.hostnames.get(&old.hostname) != Some(&old_node_id)
                {
                    return Err(EnrollmentError::ReEnrollmentTarget);
                }
                let binding = token
                    .host_binding
                    .as_deref()
                    .ok_or(EnrollmentError::InvalidToken)?;
                if binding != old.hostname {
                    return Err(EnrollmentError::ReEnrollmentMismatch);
                }
                if self.devices.values().any(|device| {
                    device.state == EnrollmentDeviceState::Pending
                        && device.replaces_node_id == Some(old_node_id)
                }) {
                    return Err(EnrollmentError::PendingConflict);
                }
            } else if token.kind == TokenKind::SingleDevice {
                if let Some(active_node) = self.hostnames.get(&request.hostname) {
                    if active_node != &session_node_id {
                        return Err(EnrollmentError::ReEnrollmentRequired);
                    }
                    return Err(EnrollmentError::DuplicateNode);
                }
            } else if self
                .hostnames
                .get(&derived_name)
                .is_some_and(|node| node != &session_node_id)
            {
                return Err(EnrollmentError::HostnameConflict);
            }

            let creates_pending =
                token.kind == TokenKind::Batch || token.replaces_node_id.is_some();
            if creates_pending && self.pending_device_count() >= max_pending_devices as usize {
                return Err(EnrollmentError::PendingLimit);
            }

            // Step 9: nonce guard check before any write.
            check_nonce(&request.nonce)?;

            // Step 10: apply the atomic transition.
            let first_seen_at = now;
            let pending_expires_at = now + chrono::Duration::seconds(pending_ttl_secs as i64);
            let (status, effective_hostname, pending_expiry, enrolled_at) = if creates_pending {
                let hostname = if token.kind == TokenKind::Batch {
                    derived_name
                } else {
                    token
                        .host_binding
                        .clone()
                        .unwrap_or_else(|| request.hostname.clone())
                };
                (
                    EnrollmentResponseStatus::Pending,
                    hostname,
                    Some(pending_expires_at),
                    None,
                )
            } else {
                (
                    EnrollmentResponseStatus::Active,
                    request.hostname.clone(),
                    None,
                    Some(now),
                )
            };
            let use_record = TokenUseRecord {
                node_id: session_node_id,
                hostname: request.hostname.clone(),
                labels: request.labels.clone(),
                display_code: request.display_code.clone(),
                display_label: request.display_label.clone(),
                first_seen_at,
                pending_expires_at: pending_expiry.unwrap_or(first_seen_at),
                state: if status == EnrollmentResponseStatus::Active {
                    TokenUseState::Active
                } else {
                    TokenUseState::Pending
                },
                updated_at: now,
            };
            let device = EnrollmentDeviceRecord {
                node_id: session_node_id,
                hostname: effective_hostname.clone(),
                tenant: self.tenant.clone(),
                trust_domain: self.trust_domain.clone(),
                labels: request.labels.clone(),
                display_code: request.display_code.clone(),
                display_label: request.display_label.clone(),
                first_seen_at,
                state: if status == EnrollmentResponseStatus::Active {
                    EnrollmentDeviceState::Active
                } else {
                    EnrollmentDeviceState::Pending
                },
                token_id: token.token_id.clone(),
                replaces_node_id: token.replaces_node_id,
                replaced_by: None,
                pending_expires_at: pending_expiry,
                enrolled_at,
                accepted_at: None,
                accepted_by: None,
                rejected_at: None,
                rejected_by: None,
                reject_reason: None,
                expired_at: None,
                revoked_at: None,
                revocation_reason: None,
                profile: None,
            };
            if let Some(record) = self.tokens.get_mut(&token.token_id) {
                record.uses.insert(session_node_id, use_record);
            }
            self.devices.insert(session_node_id, device);
            if status == EnrollmentResponseStatus::Active {
                self.hostnames
                    .insert(effective_hostname.clone(), session_node_id);
            }
            self.counters.uses_accepted = self.counters.uses_accepted.saturating_add(1);
            if status == EnrollmentResponseStatus::Active {
                transitions.push(Transition::DeviceActive {
                    node_id: session_node_id,
                    hostname: effective_hostname.clone(),
                    token_id: token.token_id.clone(),
                    first_seen_at,
                    enrolled_at: now,
                    replaces_node_id: token.replaces_node_id,
                });
            } else {
                transitions.push(Transition::DevicePending {
                    node_id: session_node_id,
                    hostname: effective_hostname.clone(),
                    token_id: token.token_id.clone(),
                    display_code: request.display_code.clone(),
                    display_label: request.display_label.clone(),
                    first_seen_at,
                    pending_expires_at,
                    replaces_node_id: token.replaces_node_id,
                });
            }
            Ok(RedeemOutcome {
                status,
                token_id: token.token_id.clone(),
                node_id: session_node_id,
                coordinator_node_id: self.coordinator_node_id,
                tenant: self.tenant.clone(),
                trust_domain: self.trust_domain.clone(),
                hostname: effective_hostname,
                replaces_node_id: token.replaces_node_id,
                first_seen_at,
                enrolled_at,
                pending_expires_at: pending_expiry,
                idempotent_retry: false,
            })
        })();
        (result, transitions)
    }
}

/// Small helper used by tests and the application to derive a window.
pub fn request_window_secs(request: &EnrollmentRequestV1) -> i64 {
    timestamp_window_secs(request.issued_at, request.expires_at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enrollment::display::{DisplayCode, DisplayLabel};
    use crate::identity::{NodeKeypair, Signature};
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn coordinator() -> NodeKeypair {
        key(10)
    }

    fn coordinator_id() -> NodeId {
        coordinator().node_id()
    }

    fn document() -> EnrollmentRegistryDocument {
        EnrollmentRegistryDocument::new(coordinator_id(), "acme".into(), "default".into())
    }

    fn make_token(kind: TokenKind, id: &str) -> EnrollmentTokenV1 {
        let key = coordinator();
        let mut token = EnrollmentTokenV1 {
            schema_version: 1,
            token_id: id.to_string(),
            kind,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            coordinator_node_id: key.node_id(),
            issued_by: "user:alice".into(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_086_400),
            max_uses: if kind == TokenKind::Batch { 2 } else { 1 },
            host_binding: None,
            replaces_node_id: None,
            nonce: Nonce::from_bytes([7; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(&key).unwrap();
        token
    }

    fn issue(doc: &mut EnrollmentRegistryDocument, token: &EnrollmentTokenV1, at: Timestamp) {
        let (result, _) = doc.issue(token, at, 4096);
        result.unwrap();
    }

    fn request(
        node: &NodeKeypair,
        token: &EnrollmentTokenV1,
        hostname: &str,
        nonce_seed: u8,
        at: Timestamp,
    ) -> EnrollmentRequestV1 {
        let mut request = EnrollmentRequestV1 {
            schema_version: 1,
            token: token.clone(),
            node_id: node.node_id(),
            hostname: hostname.into(),
            labels: BTreeMap::from([("region".into(), "eu".into())]),
            display_code: DisplayCode::parse("ABCDEF").unwrap(),
            display_label: DisplayLabel::parse("Device One").unwrap(),
            tenant: "acme".into(),
            trust_domain: "default".into(),
            nonce: Nonce::from_bytes([nonce_seed; 32]),
            issued_at: at,
            expires_at: at + chrono::Duration::seconds(300),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(node).unwrap();
        request
    }

    fn redeem(
        doc: &mut EnrollmentRegistryDocument,
        request: &EnrollmentRequestV1,
        session: &NodeKeypair,
        at: Timestamp,
    ) -> Result<RedeemOutcome, EnrollmentError> {
        let (result, _) = doc.redeem(
            request,
            session.node_id(),
            DEFAULT_PENDING_TTL_SECS,
            DEFAULT_MAX_PENDING_DEVICES,
            at,
            &mut |_| Ok(()),
        );
        result
    }

    #[test]
    fn single_device_redemption_activates_once_and_retry_is_idempotent() {
        let mut doc = document();
        let token = make_token(TokenKind::SingleDevice, &"a".repeat(32));
        issue(&mut doc, &token, now());
        let node = key(20);
        let req = request(&node, &token, "web-1", 1, now());
        let outcome = redeem(&mut doc, &req, &node, now()).unwrap();
        assert_eq!(outcome.status, EnrollmentResponseStatus::Active);
        assert_eq!(outcome.hostname, "web-1");
        assert!(!outcome.idempotent_retry);
        assert!(doc.hostnames.contains_key("web-1"));
        assert_eq!(doc.counters.uses_accepted, 1);
        assert_eq!(doc.tokens[&token.token_id].uses.len(), 1);

        // Same key retry (fresh request window and nonce) returns equivalent
        // response without consuming another use.
        let retry = request(&node, &token, "web-1", 2, now());
        let retried = redeem(&mut doc, &retry, &node, now()).unwrap();
        assert!(retried.idempotent_retry);
        assert_eq!(retried.status, EnrollmentResponseStatus::Active);
        assert_eq!(retried.first_seen_at, outcome.first_seen_at);
        assert_eq!(retried.enrolled_at, outcome.enrolled_at);
        assert_eq!(doc.tokens[&token.token_id].uses.len(), 1);
        assert_eq!(doc.counters.uses_accepted, 1);

        // A different key presenting the same single-device token is exhausted.
        let other = key(21);
        let other_req = request(&other, &token, "web-2", 3, now());
        assert_eq!(
            redeem(&mut doc, &other_req, &other, now()),
            Err(EnrollmentError::TokenExhausted)
        );
        assert!(!doc.devices.contains_key(&other.node_id()));
    }

    #[test]
    fn error_order_matrix_returns_stable_codes() {
        let mut doc = document();
        let token = make_token(TokenKind::SingleDevice, &"b".repeat(32));
        issue(&mut doc, &token, now());
        let node = key(22);
        let valid = request(&node, &token, "web-1", 4, now());

        // Step 1: request bounds.
        let mut bad_window = valid.clone();
        bad_window.expires_at = bad_window.issued_at + chrono::Duration::seconds(3601);
        bad_window.signature = node.sign(&bad_window.signing_bytes().unwrap());
        assert_eq!(
            redeem(&mut doc, &bad_window, &node, now()),
            Err(EnrollmentError::InvalidRequest)
        );

        // Step 3: token structural, coordinator and signature.
        let mut bad_token = valid.clone();
        bad_token.token.schema_version = 2;
        bad_token.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &bad_token, &node, now()),
            Err(EnrollmentError::InvalidToken)
        );

        let mut wrong_coordinator = valid.clone();
        let other_coordinator = key(11);
        wrong_coordinator.token.coordinator_node_id = other_coordinator.node_id();
        wrong_coordinator.token.sign(&other_coordinator).unwrap();
        wrong_coordinator.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &wrong_coordinator, &node, now()),
            Err(EnrollmentError::WrongCoordinator)
        );

        let mut bad_token_sig = valid.clone();
        bad_token_sig.token.signature = Signature::from_bytes([9; 64]);
        bad_token_sig.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &bad_token_sig, &node, now()),
            Err(EnrollmentError::TokenSignatureInvalid)
        );

        // Step 4: token time window.
        let mut future = valid.clone();
        future.issued_at = now() + chrono::Duration::seconds(61);
        future.expires_at = future.issued_at + chrono::Duration::seconds(3600);
        future.token.issued_at = future.issued_at;
        future.token.expires_at = future.expires_at;
        future.token.sign(&coordinator()).unwrap();
        future.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &future, &node, now()),
            Err(EnrollmentError::TokenNotYetValid)
        );
        let expired_at = token.expires_at + chrono::Duration::seconds(1);
        let mut expired_req = valid.clone();
        expired_req.issued_at = expired_at;
        expired_req.expires_at = expired_at + chrono::Duration::seconds(300);
        expired_req.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &expired_req, &node, expired_at),
            Err(EnrollmentError::TokenExpired)
        );

        // Step 5: coordinator tenant/domain bindings.
        let mut wrong_tenant = doc.clone();
        wrong_tenant.tenant = "beta".into();
        assert_eq!(
            redeem(&mut wrong_tenant, &valid, &node, now()),
            Err(EnrollmentError::WrongTenant)
        );
        let mut wrong_domain = doc.clone();
        wrong_domain.trust_domain = "other".into();
        assert_eq!(
            redeem(&mut wrong_domain, &valid, &node, now()),
            Err(EnrollmentError::WrongTrustDomain)
        );

        // Step 6: unknown then revoked token.
        let unknown = make_token(TokenKind::SingleDevice, &"c".repeat(32));
        let unknown_req = request(&node, &unknown, "web-1", 5, now());
        assert_eq!(
            redeem(&mut doc, &unknown_req, &node, now()),
            Err(EnrollmentError::TokenUnknown)
        );
        let (_, _) = doc.revoke(&token.token_id, "user:alice", None, now());
        assert_eq!(
            redeem(&mut doc, &valid, &node, now()),
            Err(EnrollmentError::TokenRevoked)
        );

        // Requests signed for another session or with bad signatures.
        let mut stale_doc = document();
        issue(&mut stale_doc, &token, now());
        let mut bad_request_sig = valid.clone();
        bad_request_sig.signature = Signature::from_bytes([8; 64]);
        assert_eq!(
            redeem(&mut stale_doc, &bad_request_sig, &node, now()),
            Err(EnrollmentError::RequestSignatureInvalid)
        );
        assert_eq!(
            redeem(&mut stale_doc, &valid, &key(23), now()),
            Err(EnrollmentError::SessionKeyMismatch)
        );
        let mut stale = valid.clone();
        stale.issued_at = now() - chrono::Duration::seconds(400);
        stale.expires_at = stale.issued_at + chrono::Duration::seconds(300);
        stale.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut stale_doc, &stale, &node, now()),
            Err(EnrollmentError::RequestExpired)
        );

        // Request bindings must match token bindings.
        let mut mismatch = valid.clone();
        mismatch.tenant = "acme".into();
        mismatch.trust_domain = "other".into();
        mismatch.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut stale_doc, &mismatch, &node, now()),
            Err(EnrollmentError::RequestMismatch)
        );

        // Nonce replay check happens after validation and before the write.
        let (result, _) = stale_doc.redeem(
            &valid,
            node.node_id(),
            DEFAULT_PENDING_TTL_SECS,
            DEFAULT_MAX_PENDING_DEVICES,
            now(),
            &mut |_| Err(EnrollmentError::NonceReplay),
        );
        assert_eq!(result, Err(EnrollmentError::NonceReplay));
        assert!(stale_doc.devices.is_empty());
    }

    #[test]
    fn token_document_signature_cannot_be_swapped_with_request_signature() {
        let mut doc = document();
        let token = make_token(TokenKind::SingleDevice, &"d".repeat(32));
        issue(&mut doc, &token, now());
        let node = key(24);
        let mut req = request(&node, &token, "web-1", 6, now());
        req.token.signature = req.signature;
        req.sign(&node).unwrap();
        assert_eq!(
            redeem(&mut doc, &req, &node, now()),
            Err(EnrollmentError::TokenSignatureInvalid)
        );
    }

    #[test]
    fn batch_redemption_is_pending_accept_idempotent_and_reject_conflicts() {
        let mut doc = document();
        let token = make_token(TokenKind::Batch, &"e".repeat(32));
        issue(&mut doc, &token, now());
        let node = key(30);
        let req = request(&node, &token, "claimed-host", 7, now());
        let outcome = redeem(&mut doc, &req, &node, now()).unwrap();
        assert_eq!(outcome.status, EnrollmentResponseStatus::Pending);
        assert_eq!(
            outcome.hostname,
            format!("node-{}", &node.node_id().to_hex()[..12])
        );
        assert_eq!(
            outcome.pending_expires_at,
            Some(now() + chrono::Duration::seconds(DEFAULT_PENDING_TTL_SECS as i64))
        );
        assert!(!doc.hostnames.contains_key("claimed-host"));
        assert_eq!(doc.list_devices(DeviceStateFilter::Pending).len(), 1);

        // Pending retry reuses stored fields and does not extend expiry.
        let retry = request(
            &node,
            &token,
            "claimed-host",
            8,
            now() + chrono::Duration::seconds(100),
        );
        let retried = redeem(
            &mut doc,
            &retry,
            &node,
            now() + chrono::Duration::seconds(100),
        )
        .unwrap();
        assert_eq!(retried.status, EnrollmentResponseStatus::Pending);
        assert_eq!(retried.first_seen_at, outcome.first_seen_at);
        assert_eq!(retried.pending_expires_at, outcome.pending_expires_at);
        assert_eq!(
            doc.tokens[&token.token_id].uses.len(),
            1,
            "retry must not consume a new use"
        );

        // Reject is idempotent, then accept fails typed; accept on another
        // pending device works and assigns hostname/profile.
        let node2 = key(31);
        let req2 = request(&node2, &token, "other", 9, now());
        redeem(&mut doc, &req2, &node2, now()).unwrap();
        let (accepted, _) = doc.accept(
            node2.node_id(),
            Some("real-host".into()),
            Some("profile-a".into()),
            "user:alice",
            now(),
        );
        let accepted = accepted.unwrap();
        assert_eq!(accepted.state, EnrollmentDeviceState::Active);
        assert_eq!(accepted.hostname, "real-host");
        assert_eq!(accepted.profile.as_deref(), Some("profile-a"));
        let (again, transitions) = doc.accept(
            node2.node_id(),
            Some("ignored".into()),
            None,
            "user:alice",
            now(),
        );
        assert_eq!(again.unwrap().hostname, "real-host");
        assert!(transitions.is_empty());
        assert_eq!(
            doc.reject(node2.node_id(), None, "user:alice", now()).0,
            Err(EnrollmentError::NotPending)
        );

        let (rejected, transitions) =
            doc.reject(node.node_id(), Some("not mine".into()), "user:alice", now());
        assert_eq!(rejected.unwrap().state, EnrollmentDeviceState::Rejected);
        assert_eq!(transitions.len(), 1);
        let (again, transitions) = doc.reject(node.node_id(), None, "user:alice", now());
        assert_eq!(again.unwrap().reject_reason.as_deref(), Some("not mine"));
        assert!(transitions.is_empty());
        // Rejected retry is terminal for the device.
        let next = request(&node, &token, "claimed-host", 10, now());
        assert_eq!(
            redeem(&mut doc, &next, &node, now()),
            Err(EnrollmentError::PendingRejected)
        );
        // Token uses are not refunded by rejection.
        let node3 = key(32);
        let req3 = request(&node3, &token, "third", 11, now());
        assert_eq!(
            redeem(&mut doc, &req3, &node3, now()),
            Err(EnrollmentError::TokenExhausted)
        );
    }

    #[test]
    fn cleanup_expires_pending_devices_and_prunes_only_eligible_tokens() {
        let mut doc = document();
        let token = make_token(TokenKind::Batch, &"f".repeat(32));
        issue(&mut doc, &token, now());
        let node = key(40);
        let req = request(&node, &token, "host", 12, now());
        redeem(&mut doc, &req, &node, now()).unwrap();
        let expires = now() + chrono::Duration::seconds(DEFAULT_PENDING_TTL_SECS as i64);
        let transitions = doc.cleanup(expires);
        assert_eq!(transitions.len(), 1);
        assert!(matches!(transitions[0], Transition::DeviceExpired { .. }));
        assert_eq!(
            doc.devices[&node.node_id()].state,
            EnrollmentDeviceState::Expired
        );
        assert_eq!(doc.counters.devices_expired, 1);
        assert!(doc.list_devices(DeviceStateFilter::Pending).is_empty());
        assert_eq!(doc.list_devices(DeviceStateFilter::Expired).len(), 1);
        assert_eq!(
            doc.accept(node.node_id(), None, None, "user:alice", expires)
                .0,
            Err(EnrollmentError::PendingExpired)
        );
        let retry = request(&node, &token, "host", 13, expires);
        assert_eq!(
            redeem(&mut doc, &retry, &node, expires),
            Err(EnrollmentError::PendingExpired)
        );

        // Token remains during the 7-day grace after expiry without pending
        // uses, then is pruned; a pruned token becomes unknown.
        let token_expiry = token.expires_at;
        assert!(doc.tokens.contains_key(&token.token_id));
        let within_grace = token_expiry + chrono::Duration::seconds(100);
        doc.cleanup(within_grace);
        assert!(doc.tokens.contains_key(&token.token_id));
        let after_grace =
            token_expiry + chrono::Duration::seconds(TOKEN_RECORD_RETENTION_GRACE_SECS as i64);
        doc.cleanup(after_grace);
        assert!(!doc.tokens.contains_key(&token.token_id));
        let late = request(&node, &token, "host", 14, after_grace);
        assert_eq!(
            redeem(&mut doc, &late, &node, after_grace),
            Err(EnrollmentError::TokenUnknown)
        );
    }

    #[test]
    fn token_revoke_cancels_pending_but_leaves_active_devices() {
        let mut doc = document();
        let batch = make_token(TokenKind::Batch, &"1".repeat(32));
        let single = make_token(TokenKind::SingleDevice, &"2".repeat(32));
        issue(&mut doc, &batch, now());
        issue(&mut doc, &single, now());
        let pending_node = key(41);
        let active_node = key(42);
        let pending_req = request(&pending_node, &batch, "p", 15, now());
        let active_req = request(&active_node, &single, "a", 16, now());
        redeem(&mut doc, &pending_req, &pending_node, now()).unwrap();
        redeem(&mut doc, &active_req, &active_node, now()).unwrap();

        let (record, transitions) =
            doc.revoke(&batch.token_id, "user:alice", Some("leak".into()), now());
        assert_eq!(record.unwrap().revoke_reason.as_deref(), Some("leak"));
        assert!(transitions
            .iter()
            .any(|t| matches!(t, Transition::TokenRevoked { .. })));
        assert_eq!(
            doc.devices[&pending_node.node_id()].state,
            EnrollmentDeviceState::Rejected
        );
        assert_eq!(
            doc.tokens[&batch.token_id].uses[&pending_node.node_id()].state,
            TokenUseState::Rejected
        );
        // Revoking the single-device token leaves the active device active.
        let (_, _) = doc.revoke(&single.token_id, "user:alice", None, now());
        assert_eq!(
            doc.devices[&active_node.node_id()].state,
            EnrollmentDeviceState::Active
        );
        assert_eq!(doc.hostnames.get("a"), Some(&active_node.node_id()));
        // Idempotent revoke does not increment counters again.
        let revoked_before = doc.counters.token_revoked;
        let (_, transitions) = doc.revoke(&single.token_id, "user:alice", None, now());
        assert!(transitions.is_empty());
        assert_eq!(doc.counters.token_revoked, revoked_before);
    }

    #[test]
    fn hostname_conflicts_duplicate_nodes_and_pending_limits() {
        let mut doc = document();
        let single_a = make_token(TokenKind::SingleDevice, &"3".repeat(32));
        let single_b = make_token(TokenKind::SingleDevice, &"4".repeat(32));
        issue(&mut doc, &single_a, now());
        issue(&mut doc, &single_b, now());
        let node_a = key(50);
        let node_b = key(51);
        let req_a = request(&node_a, &single_a, "taken", 17, now());
        redeem(&mut doc, &req_a, &node_a, now()).unwrap();

        // Another key targeting the active hostname needs re-enrollment.
        let req_b = request(&node_b, &single_b, "taken", 18, now());
        assert_eq!(
            redeem(&mut doc, &req_b, &node_b, now()),
            Err(EnrollmentError::ReEnrollmentRequired)
        );
        // Same active key with a new token is duplicate_node.
        let single_c = make_token(TokenKind::SingleDevice, &"5".repeat(32));
        issue(&mut doc, &single_c, now());
        let req_c = request(&node_a, &single_c, "new-name", 19, now());
        assert_eq!(
            redeem(&mut doc, &req_c, &node_a, now()),
            Err(EnrollmentError::DuplicateNode)
        );
        // Batch pending cap.
        let batch = make_token(TokenKind::Batch, &"6".repeat(32));
        issue(&mut doc, &batch, now());
        let req_p = request(&node_b, &batch, "claimed", 20, now());
        let (result, _) = doc.redeem(
            &req_p,
            node_b.node_id(),
            DEFAULT_PENDING_TTL_SECS,
            0,
            now(),
            &mut |_| Ok(()),
        );
        assert_eq!(result, Err(EnrollmentError::PendingLimit));
        assert!(!doc.devices.contains_key(&node_b.node_id()));
    }

    #[test]
    fn reenrollment_pending_accept_stale_target_and_negative_cases() {
        let mut doc = document();
        let old_node = key(60);
        let old_token = make_token(TokenKind::SingleDevice, &"7".repeat(32));
        issue(&mut doc, &old_token, now());
        let old_req = request(&old_node, &old_token, "web-1", 21, now());
        redeem(&mut doc, &old_req, &old_node, now()).unwrap();

        let new_node = key(61);
        let mut reenroll = make_token(TokenKind::SingleDevice, &"8".repeat(32));
        reenroll.host_binding = Some("web-1".into());
        reenroll.replaces_node_id = Some(old_node.node_id());
        reenroll.sign(&coordinator()).unwrap();
        issue(&mut doc, &reenroll, now());

        // Same old key cannot re-enroll.
        let same_req = request(&old_node, &reenroll, "web-1", 22, now());
        assert_eq!(
            redeem(&mut doc, &same_req, &old_node, now()),
            Err(EnrollmentError::ReEnrollmentMismatch)
        );
        // Bound hostname mismatch is request_mismatch.
        let wrong_host = request(&new_node, &reenroll, "web-2", 23, now());
        assert_eq!(
            redeem(&mut doc, &wrong_host, &new_node, now()),
            Err(EnrollmentError::RequestMismatch)
        );
        let new_req = request(&new_node, &reenroll, "web-1", 24, now());
        let pending = redeem(&mut doc, &new_req, &new_node, now()).unwrap();
        assert_eq!(pending.status, EnrollmentResponseStatus::Pending);
        assert_eq!(pending.replaces_node_id, Some(old_node.node_id()));
        // Old key remains active and hostname index is unchanged.
        assert_eq!(
            doc.devices[&old_node.node_id()].state,
            EnrollmentDeviceState::Active
        );
        assert_eq!(doc.hostnames.get("web-1"), Some(&old_node.node_id()));

        // A second pending replacement for the same target conflicts.
        let other_node = key(62);
        let reenroll2 = {
            let mut token = make_token(TokenKind::SingleDevice, &"9".repeat(32));
            token.host_binding = Some("web-1".into());
            token.replaces_node_id = Some(old_node.node_id());
            token.sign(&coordinator()).unwrap();
            token
        };
        issue(&mut doc, &reenroll2, now());
        let other_req = request(&other_node, &reenroll2, "web-1", 25, now());
        assert_eq!(
            redeem(&mut doc, &other_req, &other_node, now()),
            Err(EnrollmentError::PendingConflict)
        );

        // Accept atomically revokes old key, updates index, marks use replaced.
        let (accepted, transitions) = doc.accept(
            new_node.node_id(),
            Some("web-1".into()),
            None,
            "user:alice",
            now(),
        );
        let accepted = accepted.unwrap();
        assert_eq!(accepted.state, EnrollmentDeviceState::Active);
        assert_eq!(
            doc.devices[&old_node.node_id()].state,
            EnrollmentDeviceState::Revoked
        );
        assert_eq!(
            doc.devices[&old_node.node_id()].replaced_by,
            Some(new_node.node_id())
        );
        assert_eq!(doc.hostnames.get("web-1"), Some(&new_node.node_id()));
        assert_eq!(
            doc.tokens[&old_token.token_id].uses[&old_node.node_id()].state,
            TokenUseState::Replaced
        );
        assert_eq!(doc.counters.devices_replaced, 1);
        assert!(transitions
            .iter()
            .any(|t| matches!(t, Transition::DeviceReplaced { .. })));
        // Revoked old key retry is refused.
        let old_retry = request(&old_node, &old_token, "web-1", 26, now());
        assert_eq!(
            redeem(&mut doc, &old_retry, &old_node, now()),
            Err(EnrollmentError::KeyRevoked)
        );

        // Stale re-enrollment target before acceptance: reject stale pending
        // with old_key_not_active and return re_enrollment_target; next retry
        // sees pending_rejected.
        let mut doc2 = document();
        let old2 = key(63);
        let old_token2 = make_token(TokenKind::SingleDevice, &"a2".repeat(16));
        issue(&mut doc2, &old_token2, now());
        let old_req2 = request(&old2, &old_token2, "web-2", 27, now());
        redeem(&mut doc2, &old_req2, &old2, now()).unwrap();
        let new2 = key(64);
        let mut reenroll3 = make_token(TokenKind::SingleDevice, &"b2".repeat(16));
        reenroll3.host_binding = Some("web-2".into());
        reenroll3.replaces_node_id = Some(old2.node_id());
        reenroll3.sign(&coordinator()).unwrap();
        issue(&mut doc2, &reenroll3, now());
        let new_req2 = request(&new2, &reenroll3, "web-2", 28, now());
        redeem(&mut doc2, &new_req2, &new2, now()).unwrap();
        // Revoke old device directly via local state manipulation (simulates
        // decommission before acceptance).
        doc2.devices.get_mut(&old2.node_id()).unwrap().state = EnrollmentDeviceState::Revoked;
        let retry2 = request(&new2, &reenroll3, "web-2", 29, now());
        let (result, transitions) = doc2.redeem(
            &retry2,
            new2.node_id(),
            DEFAULT_PENDING_TTL_SECS,
            DEFAULT_MAX_PENDING_DEVICES,
            now(),
            &mut |_| Ok(()),
        );
        assert_eq!(result, Err(EnrollmentError::ReEnrollmentTarget));
        assert!(transitions
            .iter()
            .any(|t| matches!(t, Transition::DeviceRejected { reason: Some(reason), .. } if reason == "old_key_not_active")));
        let retry3 = request(&new2, &reenroll3, "web-2", 30, now());
        assert_eq!(
            redeem(&mut doc2, &retry3, &new2, now()),
            Err(EnrollmentError::PendingRejected)
        );
    }

    #[test]
    fn document_validation_fails_closed_on_version_or_binding_mismatch() {
        let doc = document();
        doc.validate(&coordinator_id(), "acme", "default").unwrap();
        let mut bad_version = doc.clone();
        bad_version.schema_version = 2;
        assert_eq!(
            bad_version.validate(&coordinator_id(), "acme", "default"),
            Err(EnrollmentError::InvalidState)
        );
        assert_eq!(
            doc.validate(&key(99).node_id(), "acme", "default"),
            Err(EnrollmentError::InvalidState)
        );
        assert_eq!(
            doc.validate(&coordinator_id(), "beta", "default"),
            Err(EnrollmentError::InvalidState)
        );
    }
}
