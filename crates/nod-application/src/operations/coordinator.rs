//! Coordinator status operations backed by the coordinator snapshot store.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::OperationsContext;
use nod_domain::coordinator::{
    CoordinatorLeaseRecord, CoordinatorLeaseState, CoordinatorNodeRecord, CoordinatorQueueEntry,
    CoordinatorQueueState, CoordinatorSnapshot,
};
use nod_domain::identity::NodeId;
use nod_domain::time::now;

/// Input for `coordinator_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorStatusInput {}

/// Output for `coordinator_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoordinatorStatusOutput {
    /// Latest coordinator worker snapshot.
    pub snapshot: CoordinatorSnapshot,
}

/// Input for `coordinator_nodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorNodesInput {
    /// Filter by tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Filter by online state.
    #[serde(default)]
    pub online: Option<bool>,
}

/// Output for `coordinator_nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoordinatorNodesOutput {
    /// Registered nodes in node-id order.
    pub nodes: Vec<CoordinatorNodeRecord>,
}

/// Input for `coordinator_queue`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorQueueInput {
    /// Filter by target node.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Filter by queue state.
    #[serde(default)]
    pub state: Option<CoordinatorQueueState>,
}

/// Output for `coordinator_queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoordinatorQueueOutput {
    /// Desired-state queue entries.
    pub entries: Vec<CoordinatorQueueEntry>,
}

/// Input for `coordinator_leases`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CoordinatorLeasesInput {
    /// Filter by target node.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Filter by lease state.
    #[serde(default)]
    pub state: Option<CoordinatorLeaseState>,
}

/// Output for `coordinator_leases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CoordinatorLeasesOutput {
    /// Tracked authority lease records.
    pub leases: Vec<CoordinatorLeaseRecord>,
}

fn load_snapshot(ctx: &OperationsContext) -> Result<CoordinatorSnapshot, ApiError> {
    let store = ctx
        .coordinator_snapshot_store()
        .ok_or_else(|| ApiError::unavailable("no coordinator snapshot store is configured"))?;
    store
        .load()
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::unavailable("no coordinator snapshot is available"))
}

/// Reads the complete coordinator status snapshot.
pub async fn coordinator_status(
    ctx: &OperationsContext,
    _input: CoordinatorStatusInput,
) -> Result<CoordinatorStatusOutput, ApiError> {
    ctx.authorize(CapabilityId::CoordinatorStatus.as_str(), &[], now())?;
    Ok(CoordinatorStatusOutput {
        snapshot: load_snapshot(ctx)?,
    })
}

/// Lists registered coordinator nodes, optionally filtered.
pub async fn coordinator_nodes(
    ctx: &OperationsContext,
    input: CoordinatorNodesInput,
) -> Result<CoordinatorNodesOutput, ApiError> {
    ctx.authorize(CapabilityId::CoordinatorNodes.as_str(), &[], now())?;
    let snapshot = load_snapshot(ctx)?;
    let nodes = snapshot
        .nodes
        .into_iter()
        .filter(|node| {
            input
                .tenant
                .as_deref()
                .is_none_or(|tenant| node.tenant.as_deref() == Some(tenant))
        })
        .filter(|node| input.online.is_none_or(|online| node.online == online))
        .collect();
    Ok(CoordinatorNodesOutput { nodes })
}

/// Lists coordinator desired-state queue entries, optionally filtered.
pub async fn coordinator_queue(
    ctx: &OperationsContext,
    input: CoordinatorQueueInput,
) -> Result<CoordinatorQueueOutput, ApiError> {
    ctx.authorize(CapabilityId::CoordinatorQueue.as_str(), &[], now())?;
    let snapshot = load_snapshot(ctx)?;
    let entries = snapshot
        .queue
        .into_iter()
        .filter(|entry| input.node_id.is_none_or(|node| entry.node_id == node))
        .filter(|entry| input.state.is_none_or(|state| entry.state == state))
        .collect();
    Ok(CoordinatorQueueOutput { entries })
}

/// Lists coordinator authority/lease records, optionally filtered.
pub async fn coordinator_leases(
    ctx: &OperationsContext,
    input: CoordinatorLeasesInput,
) -> Result<CoordinatorLeasesOutput, ApiError> {
    ctx.authorize(CapabilityId::CoordinatorLeases.as_str(), &[], now())?;
    let snapshot = load_snapshot(ctx)?;
    let leases = snapshot
        .leases
        .into_iter()
        .filter(|lease| input.node_id.is_none_or(|node| lease.node_id == node))
        .filter(|lease| input.state.is_none_or(|state| lease.state == state))
        .collect();
    Ok(CoordinatorLeasesOutput { leases })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use nod_domain::coordinator::COORDINATOR_SNAPSHOT_VERSION;
    use nod_domain::errors::NodError;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::ports::coordinator::CoordinatorSnapshotStorePort;
    use nod_domain::time::from_unix_secs;

    #[derive(Debug, Default)]
    struct MemorySnapshots {
        snapshot: Mutex<Option<CoordinatorSnapshot>>,
    }

    impl CoordinatorSnapshotStorePort for MemorySnapshots {
        fn load(&self) -> Result<Option<CoordinatorSnapshot>, NodError> {
            Ok(self.snapshot.lock().unwrap().clone())
        }
        fn save(&self, snapshot: &CoordinatorSnapshot) -> Result<(), NodError> {
            *self.snapshot.lock().unwrap() = Some(snapshot.clone());
            Ok(())
        }
    }

    fn context(store: Arc<MemorySnapshots>) -> OperationsContext {
        OperationsContext::bare("/flake").with_coordinator_snapshot_store(Some(store))
    }

    #[tokio::test]
    async fn coordinator_operations_read_and_filter_snapshots() {
        let store = Arc::new(MemorySnapshots::default());
        let empty = context(store.clone());
        let error = coordinator_status(&empty, CoordinatorStatusInput {})
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "unavailable");

        let coordinator = NodeKeypair::from_secret_bytes([1; 32]).node_id();
        let node_a = NodeKeypair::from_secret_bytes([2; 32]).node_id();
        let node_b = NodeKeypair::from_secret_bytes([3; 32]).node_id();
        let snapshot = CoordinatorSnapshot {
            schema_version: COORDINATOR_SNAPSHOT_VERSION,
            coordinator_node_id: coordinator,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            generated_at: from_unix_secs(1_700_000_000),
            nodes: vec![
                CoordinatorNodeRecord {
                    node_id: node_a,
                    name: "a".into(),
                    tenant: Some("acme".into()),
                    trust_domain: Some("default".into()),
                    endpoint: "ticket-a".into(),
                    online: true,
                    last_seen: None,
                    last_heartbeat_sequence: 1,
                    labels: Default::default(),
                    tags: Vec::new(),
                    roles: Vec::new(),
                    capabilities: Vec::new(),
                    last_desired_version: None,
                    last_applied_revision: None,
                    last_error: None,
                },
                CoordinatorNodeRecord {
                    node_id: node_b,
                    name: "b".into(),
                    tenant: Some("beta".into()),
                    trust_domain: Some("default".into()),
                    endpoint: "ticket-b".into(),
                    online: false,
                    last_seen: None,
                    last_heartbeat_sequence: 0,
                    labels: Default::default(),
                    tags: Vec::new(),
                    roles: Vec::new(),
                    capabilities: Vec::new(),
                    last_desired_version: None,
                    last_applied_revision: None,
                    last_error: None,
                },
            ],
            queue: vec![CoordinatorQueueEntry {
                node_id: node_a,
                version: 1,
                authority_epoch: 1,
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                revision: "rev-1".into(),
                digest: "a".repeat(64),
                desired_state: serde_json::json!({"resources": []}),
                issued_at: from_unix_secs(1_700_000_000),
                expires_at: from_unix_secs(1_700_003_600),
                nonce: nod_domain::identity::Nonce::from_bytes([1; 32]),
                signer: coordinator,
                signature: nod_domain::identity::Signature::from_bytes([0; 64]),
                state: CoordinatorQueueState::Pending,
                attempts: 0,
                next_attempt_at: None,
                last_error: None,
                updated_at: from_unix_secs(1_700_000_000),
            }],
            leases: Vec::new(),
            audit: Default::default(),
            cache_availability: Vec::new(),
        };
        store.save(&snapshot).unwrap();
        let ctx = context(store);
        let status = coordinator_status(&ctx, CoordinatorStatusInput {})
            .await
            .unwrap();
        assert_eq!(status.snapshot, snapshot);
        let nodes = coordinator_nodes(
            &ctx,
            CoordinatorNodesInput {
                tenant: Some("acme".into()),
                online: Some(true),
            },
        )
        .await
        .unwrap();
        assert_eq!(nodes.nodes.len(), 1);
        assert_eq!(nodes.nodes[0].node_id, node_a);
        let queue = coordinator_queue(
            &ctx,
            CoordinatorQueueInput {
                node_id: Some(node_a),
                state: Some(CoordinatorQueueState::Pending),
            },
        )
        .await
        .unwrap();
        assert_eq!(queue.entries.len(), 1);
        let leases = coordinator_leases(&ctx, CoordinatorLeasesInput::default())
            .await
            .unwrap();
        assert!(leases.leases.is_empty());
    }
}
