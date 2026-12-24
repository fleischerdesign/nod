//! Coordinator worker state snapshots: node registry/presence, versioned
//! desired-state queue and authority lease tracking.
//!
//! These are pure, transport-agnostic value objects used by the coordinator
//! worker, persisted snapshots and the catalog status operations.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cache::peer::CacheAvailabilityRecord;
use crate::capability::EffectiveCapability;
use crate::identity::{NodeId, Nonce, Signature};
use crate::time::Timestamp;

/// Snapshot schema version.
pub const COORDINATOR_SNAPSHOT_VERSION: u32 = 1;
/// Maximum accepted availability hint TTL (clock-skew fail-closed clamp).
pub const COORDINATOR_AVAILABILITY_MAX_TTL_SECS: u64 = 3600;
/// Maximum retained availability hints in a coordinator snapshot.
pub const COORDINATOR_AVAILABILITY_MAX_ENTRIES: usize = 4096;

/// One node known to a coordinator worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorNodeRecord {
    /// Node identity.
    pub node_id: NodeId,
    /// Logical host/node name.
    pub name: String,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Current Iroh endpoint ticket / address.
    pub endpoint: String,
    /// Whether the node is currently reachable.
    pub online: bool,
    /// Last successful presence/heartbeat time.
    #[serde(default)]
    pub last_seen: Option<Timestamp>,
    /// Last accepted heartbeat sequence.
    #[serde(default)]
    pub last_heartbeat_sequence: u64,
    /// Advertised labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Advertised tags.
    #[serde(default)]
    pub tags: Vec<String>,
    /// Advertised roles.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Advertised effective capabilities.
    #[serde(default)]
    pub capabilities: Vec<EffectiveCapability>,
    /// Highest desired-state version acknowledged for this node.
    #[serde(default)]
    pub last_desired_version: Option<u64>,
    /// Last desired-state revision acknowledged for this node.
    #[serde(default)]
    pub last_applied_revision: Option<String>,
    /// Last coordinator error observed for this node.
    #[serde(default)]
    pub last_error: Option<String>,
}

impl CoordinatorNodeRecord {
    /// Whether the node advertises `capability`.
    pub fn supports_capability(&self, capability: &str) -> bool {
        self.capabilities
            .iter()
            .any(|descriptor| descriptor.id.as_str() == capability)
    }
}

/// Delivery state of one queued desired-state version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorQueueState {
    /// Waiting for delivery or retry.
    Pending,
    /// Acknowledged by the node.
    Acked,
    /// Terminal failure after bounded attempts or an authority rejection.
    Failed,
}

/// One versioned desired-state document in the per-node offline queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorQueueEntry {
    /// Target node.
    pub node_id: NodeId,
    /// Monotonic desired-state version for the node.
    pub version: u64,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Desired-state revision label.
    pub revision: String,
    /// Canonical digest of the desired-state document.
    pub digest: String,
    /// Desired-state document.
    pub desired_state: serde_json::Value,
    /// Signed update issue time.
    pub issued_at: Timestamp,
    /// Signed update expiry.
    pub expires_at: Timestamp,
    /// Signed update nonce.
    pub nonce: Nonce,
    /// Signing authority node id.
    pub signer: NodeId,
    /// Ed25519 signature over the update fields.
    pub signature: Signature,
    /// Queue state.
    pub state: CoordinatorQueueState,
    /// Delivery attempts.
    #[serde(default)]
    pub attempts: u32,
    /// Earliest retry time when pending.
    #[serde(default)]
    pub next_attempt_at: Option<Timestamp>,
    /// Last delivery error.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Last state transition time.
    pub updated_at: Timestamp,
}

/// Authority lease tracking state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoordinatorLeaseState {
    /// Lease is active at the recorded expiry.
    Active,
    /// Lease expired locally.
    Expired,
    /// Lease was revoked.
    Revoked,
    /// Another holder/lease conflicted.
    Conflict,
    /// The requested epoch was stale.
    StaleEpoch,
    /// The node was unreachable.
    Offline,
    /// Another typed failure occurred.
    Failed,
}

/// One tracked lease/authority outcome.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorLeaseRecord {
    /// Target node.
    pub node_id: NodeId,
    /// Lease id.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Lease holder node id.
    pub holder: NodeId,
    /// Lease issue time.
    pub issued_at: Timestamp,
    /// Lease expiry.
    pub expires_at: Timestamp,
    /// Lease tracking state.
    pub state: CoordinatorLeaseState,
    /// Last error code, when applicable.
    #[serde(default)]
    pub last_error_code: Option<String>,
    /// Last error detail, when applicable.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Last update time.
    pub updated_at: Timestamp,
}

/// Audit forwarding collection summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorAuditSummary {
    /// Accepted forwarding batches.
    #[serde(default)]
    pub collected_batches: u64,
    /// Accepted forwarding records.
    #[serde(default)]
    pub collected_records: u64,
    /// Highest accepted sequence per node id hex.
    #[serde(default)]
    pub last_sequence_by_node: BTreeMap<String, u64>,
    /// Last collection error.
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Complete coordinator worker status snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorSnapshot {
    /// Snapshot schema version.
    pub schema_version: u32,
    /// Coordinator node identity.
    pub coordinator_node_id: NodeId,
    /// Coordinator tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Coordinator trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Snapshot generation time.
    pub generated_at: Timestamp,
    /// Registered nodes in node-id order.
    #[serde(default)]
    pub nodes: Vec<CoordinatorNodeRecord>,
    /// Desired-state queue entries in node/version order.
    #[serde(default)]
    pub queue: Vec<CoordinatorQueueEntry>,
    /// Lease/authority records in node/lease order.
    #[serde(default)]
    pub leases: Vec<CoordinatorLeaseRecord>,
    /// Audit collection summary.
    #[serde(default)]
    pub audit: CoordinatorAuditSummary,
    /// TTL-bound cache availability hints advertised by registered nodes.
    #[serde(default)]
    pub cache_availability: Vec<CacheAvailabilityRecord>,
}

impl CoordinatorSnapshot {
    /// Empty snapshot for a coordinator identity.
    pub fn empty(
        coordinator_node_id: NodeId,
        tenant: Option<String>,
        trust_domain: Option<String>,
        generated_at: Timestamp,
    ) -> Self {
        Self {
            schema_version: COORDINATOR_SNAPSHOT_VERSION,
            coordinator_node_id,
            tenant,
            trust_domain,
            generated_at,
            nodes: Vec::new(),
            queue: Vec::new(),
            leases: Vec::new(),
            audit: CoordinatorAuditSummary::default(),
            cache_availability: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    #[test]
    fn snapshot_round_trips_and_reports_capabilities() {
        let node_id = crate::identity::NodeKeypair::from_secret_bytes([3; 32]).node_id();
        let snapshot = CoordinatorSnapshot {
            schema_version: COORDINATOR_SNAPSHOT_VERSION,
            coordinator_node_id: crate::identity::NodeKeypair::from_secret_bytes([4; 32]).node_id(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            generated_at: from_unix_secs(1_700_000_000),
            nodes: vec![CoordinatorNodeRecord {
                node_id,
                name: "atlas".into(),
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                endpoint: "nod-iroh:v1:ticket".into(),
                online: true,
                last_seen: Some(from_unix_secs(1_700_000_000)),
                last_heartbeat_sequence: 1,
                labels: BTreeMap::new(),
                tags: vec!["prod".into()],
                roles: vec!["server".into()],
                capabilities: Vec::new(),
                last_desired_version: Some(1),
                last_applied_revision: Some("rev-1".into()),
                last_error: None,
            }],
            queue: Vec::new(),
            leases: Vec::new(),
            audit: CoordinatorAuditSummary::default(),
            cache_availability: vec![crate::cache::peer::CacheAvailabilityRecord {
                node_id,
                namespace: crate::cache::CacheNamespace::default(),
                store_path: Some("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into()),
                manifest_hash: crate::artifact::ArtifactHash::of_bytes(b"manifest"),
                tier: crate::cache::peer::CacheTier::Tier0,
                expires_at: from_unix_secs(1_700_000_300),
                capacity_hint: Some(1024),
                authoritative: false,
                rollout_wave: Some(1),
                previous_generation: false,
            }],
        };
        let json = serde_json::to_string(&snapshot).unwrap();
        let back: CoordinatorSnapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(snapshot, back);
        assert!(!back.nodes[0].supports_capability("exec.probe"));
        assert_eq!(back.cache_availability.len(), 1);
        assert_eq!(
            back.cache_availability[0].tier,
            crate::cache::peer::CacheTier::Tier0
        );
    }
}
