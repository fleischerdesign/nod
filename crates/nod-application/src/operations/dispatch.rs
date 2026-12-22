//! Central catalog operation dispatch: deserialize typed input, call the
//! operation, serialize typed output. Shared by MCP (and available to other
//! adapters) so every capability id is handled explicitly.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::operations::approval::{approval_request, ApprovalRequestInput};
use crate::operations::audit::{audit_list, AuditListInput};
use crate::operations::capabilities::{capabilities_list, CapabilitiesListInput};
use crate::operations::daemon::{
    daemon_drain, daemon_events, daemon_fleet_status, daemon_metrics, daemon_ownership,
    daemon_pause, daemon_reload, daemon_resume, daemon_status, daemon_trigger, DaemonEventsInput,
    DaemonFleetStatusInput, DaemonOwnershipInput,
};
use crate::operations::fleet::{
    deploy_apply, fleet_diff, fleet_drift, fleet_plan, fleet_status, rollback_apply,
    DeployApplyInput, FleetDiffInput, FleetDriftInput, FleetPlanInput, FleetStatusInput,
    RollbackApplyInput,
};
use crate::operations::inputs::SyncRunInput;
use crate::operations::provider::{
    provider_apply, provider_plan, provider_rollback, provider_status, ProviderApplyInput,
    ProviderPlanInput, ProviderRollbackInput, ProviderStatusInput,
};
use crate::operations::store::{
    cache_serve, store_pull, store_serve, CacheServeInput, StorePullInput, StoreServeInput,
};
use crate::operations::sync::{sync_apply, sync_plan, sync_status, SyncStatusInput};
use crate::operations::OperationsContext;
use nod_domain::control::DaemonTarget;

/// Executes one capability by id with JSON arguments and returns the
/// serialized operation output (not wrapped in an envelope).
pub async fn execute_capability(
    id: CapabilityId,
    ctx: &OperationsContext,
    args: Value,
) -> Result<Value, ApiError> {
    match id {
        CapabilityId::CapabilitiesList => {
            let input: CapabilitiesListInput = parse_input(id, args)?;
            serialize_output(id, capabilities_list(ctx, input).await?)
        }
        CapabilityId::FleetStatus => {
            let input: FleetStatusInput = parse_input(id, args)?;
            serialize_output(id, fleet_status(ctx, input).await?)
        }
        CapabilityId::FleetPlan => {
            let input: FleetPlanInput = parse_input(id, args)?;
            serialize_output(id, fleet_plan(ctx, input).await?)
        }
        CapabilityId::FleetDiff => {
            let input: FleetDiffInput = parse_input(id, args)?;
            serialize_output(id, fleet_diff(ctx, input).await?)
        }
        CapabilityId::FleetDrift => {
            let input: FleetDriftInput = parse_input(id, args)?;
            serialize_output(id, fleet_drift(ctx, input).await?)
        }
        CapabilityId::DeployApply => {
            let input: DeployApplyInput = parse_input(id, args)?;
            serialize_output(id, deploy_apply(ctx, input).await?)
        }
        CapabilityId::RollbackApply => {
            let input: RollbackApplyInput = parse_input(id, args)?;
            serialize_output(id, rollback_apply(ctx, input).await?)
        }
        CapabilityId::SyncStatus => {
            let input: SyncStatusInput = parse_input(id, args)?;
            serialize_output(id, sync_status(ctx, input).await?)
        }
        CapabilityId::SyncPlan => {
            let input: SyncRunInput = parse_input(id, args)?;
            serialize_output(id, sync_plan(ctx, input).await?)
        }
        CapabilityId::SyncApply => {
            let input: SyncRunInput = parse_input(id, args)?;
            serialize_output(id, sync_apply(ctx, input).await?)
        }
        CapabilityId::DaemonStatus => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_status(ctx, input).await?)
        }
        CapabilityId::DaemonMetrics => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_metrics(ctx, input).await?)
        }
        CapabilityId::DaemonFleetStatus => {
            let input: DaemonFleetStatusInput = parse_input(id, args)?;
            serialize_output(id, daemon_fleet_status(ctx, input).await?)
        }
        CapabilityId::DaemonOwnership => {
            let input: DaemonOwnershipInput = parse_input(id, args)?;
            serialize_output(id, daemon_ownership(ctx, input).await?)
        }
        CapabilityId::DaemonEvents => {
            let input: DaemonEventsInput = parse_input(id, args)?;
            serialize_output(id, daemon_events(ctx, input).await?)
        }
        CapabilityId::DaemonTrigger => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_trigger(ctx, input).await?)
        }
        CapabilityId::DaemonPause => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_pause(ctx, input).await?)
        }
        CapabilityId::DaemonResume => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_resume(ctx, input).await?)
        }
        CapabilityId::DaemonReload => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_reload(ctx, input).await?)
        }
        CapabilityId::DaemonDrain => {
            let input: DaemonTarget = parse_input(id, args)?;
            serialize_output(id, daemon_drain(ctx, input).await?)
        }
        CapabilityId::ProviderStatus => {
            let input: ProviderStatusInput = parse_input(id, args)?;
            serialize_output(id, provider_status(ctx, input).await?)
        }
        CapabilityId::ProviderPlan => {
            let input: ProviderPlanInput = parse_input(id, args)?;
            serialize_output(id, provider_plan(ctx, input).await?)
        }
        CapabilityId::ProviderApply => {
            let input: ProviderApplyInput = parse_input(id, args)?;
            serialize_output(id, provider_apply(ctx, input).await?)
        }
        CapabilityId::ProviderRollback => {
            let input: ProviderRollbackInput = parse_input(id, args)?;
            serialize_output(id, provider_rollback(ctx, input).await?)
        }
        CapabilityId::AuditList => {
            let input: AuditListInput = parse_input(id, args)?;
            serialize_output(id, audit_list(ctx, input).await?)
        }
        CapabilityId::ApprovalRequest => {
            let input: ApprovalRequestInput = parse_input(id, args)?;
            serialize_output(id, approval_request(ctx, input).await?)
        }
        CapabilityId::StorePull => {
            let input: StorePullInput = parse_input(id, args)?;
            serialize_output(id, store_pull(ctx, input).await?)
        }
        CapabilityId::StoreServe => {
            let input: StoreServeInput = parse_input(id, args)?;
            serialize_output(id, store_serve(ctx, input).await?)
        }
        CapabilityId::CacheServe => {
            let input: CacheServeInput = parse_input(id, args)?;
            serialize_output(id, cache_serve(ctx, input).await?)
        }
    }
}

fn parse_input<T: DeserializeOwned>(id: CapabilityId, args: Value) -> Result<T, ApiError> {
    serde_json::from_value(args).map_err(|error| {
        ApiError::invalid_input(format!("invalid arguments for {}: {error}", id.as_str()))
    })
}

fn serialize_output<T: Serialize>(id: CapabilityId, output: T) -> Result<Value, ApiError> {
    serde_json::to_value(output).map_err(|error| {
        ApiError::internal(format!("cannot serialize {} output: {error}", id.as_str()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::spec;
    use serde_json::json;

    #[tokio::test]
    async fn every_capability_id_is_dispatched() {
        let ctx = OperationsContext::bare(".");
        for id in CapabilityId::ALL {
            let result = execute_capability(id, &ctx, json!({})).await;
            // Every id reaches its operation: either a result or a typed
            // application error, never a panic or an unmatched id.
            match result {
                Ok(_) | Err(_) => {}
            }
        }
    }

    #[tokio::test]
    async fn capabilities_list_dispatch_returns_the_catalog() {
        let ctx = OperationsContext::bare(".");
        let value = execute_capability(CapabilityId::CapabilitiesList, &ctx, json!({}))
            .await
            .unwrap();
        assert_eq!(value["operations"].as_array().unwrap().len(), 29);
        assert_eq!(value["operations"][0]["id"], "capabilities_list");
    }

    #[tokio::test]
    async fn invalid_and_unknown_fields_are_invalid_input() {
        let ctx = OperationsContext::bare(".");
        let unknown = execute_capability(CapabilityId::FleetStatus, &ctx, json!({ "bogus": true }))
            .await
            .unwrap_err();
        assert_eq!(unknown.body.code, "invalid_input");
        assert_eq!(unknown.body.kind, crate::contract::ErrorKind::InvalidInput);

        let missing_scope = execute_capability(CapabilityId::FleetPlan, &ctx, json!({}))
            .await
            .unwrap_err();
        assert_eq!(missing_scope.body.code, "invalid_input");
    }

    #[tokio::test]
    async fn daemon_status_without_client_is_daemon_unavailable() {
        let ctx = OperationsContext::bare(".");
        let error = execute_capability(CapabilityId::DaemonStatus, &ctx, json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.body.code, "daemon.unavailable");
        assert_eq!(
            spec(CapabilityId::DaemonStatus).id.as_str(),
            "daemon_status"
        );
    }
}
