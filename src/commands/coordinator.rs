//! `nod coordinator` observation commands over the coordinator snapshot store.

use std::path::PathBuf;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::contract::ApiError;
use crate::application::operations::coordinator::{
    coordinator_leases, coordinator_nodes, coordinator_queue, coordinator_status,
    CoordinatorLeasesInput, CoordinatorNodesInput, CoordinatorQueueInput, CoordinatorStatusInput,
};
use crate::application::operations::OperationsContext;
use crate::commands::output::OutputOptions;
use crate::config::options::CoordinatorCommands;
use crate::domain::coordinator::{CoordinatorLeaseState, CoordinatorQueueState};
use crate::domain::identity::NodeId;
use crate::infrastructure::state::FileCoordinatorSnapshotStore;

fn apply_state_dir(mut ctx: OperationsContext, state_dir: Option<&PathBuf>) -> OperationsContext {
    if let Some(state_dir) = state_dir {
        ctx = ctx.with_coordinator_snapshot_store(Some(Arc::new(
            FileCoordinatorSnapshotStore::new(state_dir),
        )));
    }
    ctx
}

fn parse_node_id(value: Option<&str>) -> Result<Option<NodeId>, ApiError> {
    value
        .map(|text| {
            NodeId::parse_hex(text).map_err(|error| ApiError::invalid_input(error.to_string()))
        })
        .transpose()
}

fn parse_queue_state(value: Option<&str>) -> Result<Option<CoordinatorQueueState>, ApiError> {
    value
        .map(|text| {
            serde_json::from_value(serde_json::Value::String(text.to_string())).map_err(|_| {
                ApiError::invalid_input(format!("unknown coordinator queue state '{text}'"))
            })
        })
        .transpose()
}

fn parse_lease_state(value: Option<&str>) -> Result<Option<CoordinatorLeaseState>, ApiError> {
    value
        .map(|text| {
            serde_json::from_value(serde_json::Value::String(text.to_string())).map_err(|_| {
                ApiError::invalid_input(format!("unknown coordinator lease state '{text}'"))
            })
        })
        .transpose()
}

/// Executes one coordinator observation subcommand.
pub async fn execute(
    ctx: OperationsContext,
    command: &CoordinatorCommands,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    match command {
        CoordinatorCommands::Status { state_dir } => {
            let ctx = apply_state_dir(ctx, state_dir.as_ref());
            let result = coordinator_status(&ctx, CoordinatorStatusInput {}).await?;
            if output.is_machine() {
                output.emit_success(CapabilityId::CoordinatorStatus.as_str(), &result)?;
                return Ok(());
            }
            let snapshot = &result.snapshot;
            println!("coordinator {}", snapshot.coordinator_node_id);
            println!(
                "tenant {} trust_domain {}",
                snapshot.tenant.as_deref().unwrap_or("-"),
                snapshot.trust_domain.as_deref().unwrap_or("-")
            );
            println!(
                "nodes {} (online {}) queue {} leases {} audit_batches {} audit_records {}",
                snapshot.nodes.len(),
                snapshot.nodes.iter().filter(|node| node.online).count(),
                snapshot.queue.len(),
                snapshot.leases.len(),
                snapshot.audit.collected_batches,
                snapshot.audit.collected_records
            );
        }
        CoordinatorCommands::Nodes {
            tenant,
            online,
            state_dir,
        } => {
            let ctx = apply_state_dir(ctx, state_dir.as_ref());
            let result = coordinator_nodes(
                &ctx,
                CoordinatorNodesInput {
                    tenant: tenant.clone(),
                    online: *online,
                },
            )
            .await?;
            if output.is_machine() {
                output.emit_success(CapabilityId::CoordinatorNodes.as_str(), &result)?;
                return Ok(());
            }
            for node in &result.nodes {
                println!(
                    "{} {} online={} tenant={} capabilities={}",
                    node.node_id,
                    node.name,
                    node.online,
                    node.tenant.as_deref().unwrap_or("-"),
                    node.capabilities.len()
                );
            }
        }
        CoordinatorCommands::Queue {
            node_id,
            state,
            state_dir,
        } => {
            let ctx = apply_state_dir(ctx, state_dir.as_ref());
            let result = coordinator_queue(
                &ctx,
                CoordinatorQueueInput {
                    node_id: parse_node_id(node_id.as_deref())?,
                    state: parse_queue_state(state.as_deref())?,
                },
            )
            .await?;
            if output.is_machine() {
                output.emit_success(CapabilityId::CoordinatorQueue.as_str(), &result)?;
                return Ok(());
            }
            for entry in &result.entries {
                println!(
                    "{} v{} epoch={} state={:?} revision={} attempts={}",
                    entry.node_id,
                    entry.version,
                    entry.authority_epoch,
                    entry.state,
                    entry.revision,
                    entry.attempts
                );
            }
        }
        CoordinatorCommands::Enrollment { command } => {
            crate::commands::enrollment::execute(ctx, command, output).await?;
        }
        CoordinatorCommands::Leases {
            node_id,
            state,
            state_dir,
        } => {
            let ctx = apply_state_dir(ctx, state_dir.as_ref());
            let result = coordinator_leases(
                &ctx,
                CoordinatorLeasesInput {
                    node_id: parse_node_id(node_id.as_deref())?,
                    state: parse_lease_state(state.as_deref())?,
                },
            )
            .await?;
            if output.is_machine() {
                output.emit_success(CapabilityId::CoordinatorLeases.as_str(), &result)?;
                return Ok(());
            }
            for lease in &result.leases {
                println!(
                    "{} lease={} epoch={} holder={} state={:?} expires={}",
                    lease.node_id,
                    lease.lease_id,
                    lease.authority_epoch,
                    lease.holder,
                    lease.state,
                    lease.expires_at
                );
            }
        }
    }
    Ok(())
}
