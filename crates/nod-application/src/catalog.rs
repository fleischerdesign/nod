//! The v1 capability catalog: the single source of truth for machine-facing
//! operations, their metadata, scope rules, annotations and JSON Schemas.

use std::fmt;
use std::str::FromStr;

use schemars::{schema_for, JsonSchema};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contract::{ApiError, Envelope};
use crate::operations::approval::ApprovalRequestInput;
use crate::operations::audit::{AuditListInput, AuditListOutput};
use crate::operations::authority::{
    ReleaseAuthorizationStatusInput, ReleaseAuthorizationStatusOutput,
    ReleaseAuthorizationVerifyInput, ReleaseAuthorizationVerifyOutput,
};
use crate::operations::build::{
    BuildBuildersInput, BuildBuildersOutput, BuildCancelInput, BuildCancelOutput, BuildLeasesInput,
    BuildLeasesOutput, BuildPlanPreviewInput, BuildPlanPreviewOutput, BuildQueueInput,
    BuildQueueOutput, BuildStatusInput, BuildStatusOutput,
};
use crate::operations::cache::{
    CacheDeleteInput, CacheExportInput, CacheFetchInput, CacheGcInput, CacheKeyRetireInput,
    CacheKeyRevokeInput, CacheKeyRotateInput, CacheKeysInput, CachePeersInput, CachePinInput,
    CachePrefetchInput, CachePushInput, CachePushOutput, CacheRebuildInput, CacheRepairInput,
    CacheScrubInput, CacheStatusInput, CacheUnpinInput, CacheVerifyInput,
};
use crate::operations::capabilities::{CapabilitiesListInput, CapabilitiesListOutput};
use crate::operations::config::{
    ConfigCheckInput, ConfigCheckOutput, ConfigCommitInput, ConfigCommitOutput, ConfigExplainInput,
    ConfigExplainOutput, ConfigExportInput, ConfigExportOutput, ConfigFreezeInput,
    ConfigFreezeOutput, ConfigGateInput, ConfigGateOutput, ConfigHandoverInput,
    ConfigHandoverOutput, ConfigInitInput, ConfigInitOutput, ConfigProposeInput,
    ConfigProposeOutput,
};
use crate::operations::coordinator::{
    CoordinatorLeasesInput, CoordinatorLeasesOutput, CoordinatorNodesInput, CoordinatorNodesOutput,
    CoordinatorQueueInput, CoordinatorQueueOutput, CoordinatorStatusInput, CoordinatorStatusOutput,
};
use crate::operations::daemon::{
    DaemonDrainOutput, DaemonEventsInput, DaemonFleetStatusInput, DaemonFleetStatusOutput,
    DaemonMetricsOutput, DaemonOwnershipInput, DaemonOwnershipOutput, DaemonPauseOutput,
    DaemonReloadOutput, DaemonResumeOutput, DaemonStatusOutput, DaemonTriggerOutput,
};
use crate::operations::enrollment::{
    EnrollmentDeviceAcceptInput, EnrollmentDeviceAcceptOutput, EnrollmentDeviceRejectInput,
    EnrollmentDeviceRejectOutput, EnrollmentDevicesInput, EnrollmentDevicesOutput,
    EnrollmentStatusInput, EnrollmentStatusOutput, EnrollmentTokenIssueInput,
    EnrollmentTokenIssueOutput, EnrollmentTokenRevokeInput, EnrollmentTokenRevokeOutput,
    EnrollmentTokensInput, EnrollmentTokensOutput,
};
use crate::operations::fleet::{
    DeployApplyInput, DeploymentOutput, FleetDiffInput, FleetDiffOutput, FleetDriftInput,
    FleetDriftOutput, FleetPlanInput, FleetPlanOutput, FleetStatusInput, FleetStatusOutput,
    RollbackApplyInput, RollbackOutput,
};
use crate::operations::inputs::{DaemonTarget, SyncRunInput, TargetScope};
use crate::operations::integration::{
    IntegrationApplyInput, IntegrationCheckInput, IntegrationCheckOutput, IntegrationPlanInput,
    IntegrationReconcileOutput, IntegrationRollbackInput, IntegrationRollbackOutput,
    IntegrationStatusInput, IntegrationStatusOutput,
};
use crate::operations::store::{
    CacheServeInput, CacheServeOutput, StorePullInput, StorePullReport, StoreServeInput,
    StoreServeOutput,
};
use crate::operations::sync::{PullStatusInput, SyncStatusInput};
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::event::EventsPage;
use nod_domain::permit::PullPermitStatus;
use nod_domain::ports::approval_store::{ApprovalRequest, ApprovalTargetPolicy};
use nod_domain::sync::{SyncReport, SyncStatus};

macro_rules! define_catalog {
    ($(
        $variant:ident => $id:literal, {
            $($field:tt)*
        }, handler: $handler:path, input: $input:ty, output: $output:ty;
    )+) => {
        /// Stable identifier of one catalog operation.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum CapabilityId {
            $($variant),+
        }

        impl CapabilityId {
            /// The stable operation id / MCP tool name.
            pub fn as_str(self) -> &'static str {
                match self {
                    $(CapabilityId::$variant => $id),+
                }
            }
        }

        impl fmt::Display for CapabilityId {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl FromStr for CapabilityId {
            type Err = NodError;

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value {
                    $($id => Ok(CapabilityId::$variant),)+
                    _ => Err(NodError::config(format!("unknown capability '{value}'"))),
                }
            }
        }

        static CATALOG: [CapabilitySpec; [$(stringify!($variant)),+].len()] = [
            $(
                CapabilitySpec {
                    id: CapabilityId::$variant,
                    $($field)*
                }
            ),+
        ];

        /// Executes one capability by id with JSON arguments and returns the
        /// serialized operation output (not wrapped in an envelope).
        pub async fn execute_capability(
            id: CapabilityId,
            ctx: &crate::operations::OperationsContext,
            args: Value,
        ) -> Result<Value, ApiError> {
            match id {
                $(
                    CapabilityId::$variant => {
                        let input: $input = parse_input(id, args)?;
                        serialize_output(id, $handler(ctx, input).await?)
                    }
                ),+
            }
        }
    };
}

define_catalog! {
    CapabilitiesList => "capabilities_list", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "List capabilities",
        description:
        "List every operation in the nod control-plane catalog with metadata and schemas.",
        group: CapabilityGroup::Meta,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<CapabilitiesListInput>(),
        output_schema: || envelope_schema::<CapabilitiesListOutput>(),
    }, handler: crate::operations::capabilities::capabilities_list, input: CapabilitiesListInput, output: CapabilitiesListOutput;
    FleetStatus => "fleet_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Fleet status",
        description: "Report discovered hosts and their live reachability.",
        group: CapabilityGroup::Fleet,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Optional,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status", "exec.probe"],
        feature: None,
        input_schema: || schema_of::<FleetStatusInput>(),
        output_schema: || envelope_schema::<FleetStatusOutput>(),
    }, handler: crate::operations::fleet::fleet_status, input: FleetStatusInput, output: FleetStatusOutput;
    FleetPlan => "fleet_plan", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Fleet plan",
        description:
        "Resolve closures and preview a deployment without building or activating any host.",
        group: CapabilityGroup::Fleet,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build"],
        feature: None,
        input_schema: || schema_of::<FleetPlanInput>(),
        output_schema: || envelope_schema::<FleetPlanOutput>(),
    }, handler: crate::operations::fleet::fleet_plan, input: FleetPlanInput, output: FleetPlanOutput;
    FleetDiff => "fleet_diff", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Fleet diff",
        description: "Compare each selected host's live closure with a freshly built closure.",
        group: CapabilityGroup::Fleet,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build", "exec.status"],
        feature: None,
        input_schema: || schema_of::<FleetDiffInput>(),
        output_schema: || envelope_schema::<FleetDiffOutput>(),
    }, handler: crate::operations::fleet::fleet_diff, input: FleetDiffInput, output: FleetDiffOutput;
    FleetDrift => "fleet_drift", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Fleet drift",
        description: "Detect configuration drift between live closures and the flake.",
        group: CapabilityGroup::Fleet,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build", "exec.status"],
        feature: None,
        input_schema: || schema_of::<FleetDriftInput>(),
        output_schema: || envelope_schema::<FleetDriftOutput>(),
    }, handler: crate::operations::fleet::fleet_drift, input: FleetDriftInput, output: FleetDriftOutput;
    DeployApply => "deploy_apply", {
        approval: ApprovalTargetPolicy::plan_required(),
        title: "Deploy fleet",
        description: "Rebuild and activate selected hosts with the configured rollout policy.",
        group: CapabilityGroup::Deploy,
        effect: Effect::Destructive,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build", "exec.activate", "exec.health"],
        feature: None,
        input_schema: || schema_of::<DeployApplyInput>(),
        output_schema: || envelope_schema::<DeploymentOutput>(),
    }, handler: crate::operations::fleet::deploy_apply, input: DeployApplyInput, output: DeploymentOutput;
    RollbackApply => "rollback_apply", {
        approval: ApprovalTargetPolicy::plan_forbidden(),
        title: "Rollback host",
        description: "Revert exactly one host to its previous NixOS profile generation.",
        group: CapabilityGroup::Deploy,
        effect: Effect::Destructive,
        scope: ScopeRequirement::SingleHost,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.rollback", "exec.health"],
        feature: None,
        input_schema: || schema_of::<RollbackApplyInput>(),
        output_schema: || envelope_schema::<RollbackOutput>(),
    }, handler: crate::operations::fleet::rollback_apply, input: RollbackApplyInput, output: RollbackOutput;
    SyncStatus => "sync_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Sync status",
        description: "Show the reconciler's revisions, stored state and optional per-host drift.",
        group: CapabilityGroup::Sync,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Optional,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["git.sync", "exec.status"],
        feature: None,
        input_schema: || schema_of::<SyncStatusInput>(),
        output_schema: || envelope_schema::<SyncStatus>(),
    }, handler: crate::operations::sync::sync_status, input: SyncStatusInput, output: SyncStatus;
    PullStatus => "pull_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Pull status",
        description: "Read the local target-side pull permit queue and latest execution result.",
        group: CapabilityGroup::Sync,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<PullStatusInput>(),
        output_schema: || envelope_schema::<PullPermitStatus>(),
    }, handler: crate::operations::sync::pull_status, input: PullStatusInput, output: PullPermitStatus;
    SyncPlan => "sync_plan", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Sync plan",
        description: "Run one dry-run reconciliation cycle and report what would change.",
        group: CapabilityGroup::Sync,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["git.sync", "exec.eval", "exec.build", "exec.status"],
        feature: None,
        input_schema: || schema_of::<SyncRunInput>(),
        output_schema: || envelope_schema::<SyncReport>(),
    }, handler: crate::operations::sync::sync_plan, input: SyncRunInput, output: SyncReport;
    SyncApply => "sync_apply", {
        approval: ApprovalTargetPolicy::plan_required(),
        title: "Sync apply",
        description: "Run one real reconciliation cycle; the same head is a no-op.",
        group: CapabilityGroup::Sync,
        effect: Effect::Destructive,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["git.sync", "exec.eval", "exec.build", "exec.activate", "exec.health"],
        feature: None,
        input_schema: || schema_of::<SyncRunInput>(),
        output_schema: || envelope_schema::<SyncReport>(),
    }, handler: crate::operations::sync::sync_apply, input: SyncRunInput, output: SyncReport;
    SyncRollback => "sync_rollback", {
        approval: ApprovalTargetPolicy::plan_required(),
        title: "Sync rollback",
        description: "Converge hosts and rollout-coupled integrations to the previous verified revision.",
        group: CapabilityGroup::Sync,
        effect: Effect::Destructive,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["git.sync", "exec.eval", "exec.build", "exec.activate", "exec.health"],
        feature: None,
        input_schema: || schema_of::<SyncRunInput>(),
        output_schema: || envelope_schema::<SyncReport>(),
    }, handler: crate::operations::sync::sync_rollback, input: SyncRunInput, output: SyncReport;
    DaemonStatus => "daemon_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon status",
        description: "Read a daemon's runtime snapshot.",
        group: CapabilityGroup::Daemon,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonStatusOutput>(),
    }, handler: crate::operations::daemon::daemon_status, input: DaemonTarget, output: DaemonStatusOutput;
    DaemonMetrics => "daemon_metrics", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon metrics",
        description: "Read a daemon's runtime counters and gauges.",
        group: CapabilityGroup::Daemon,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonMetricsOutput>(),
    }, handler: crate::operations::daemon::daemon_metrics, input: DaemonTarget, output: DaemonMetricsOutput;
    DaemonFleetStatus => "daemon_fleet_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon fleet status",
        description:
        "Query every discovered host's daemon concurrently and report per-host results.",
        group: CapabilityGroup::Daemon,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status", "exec.probe"],
        feature: None,
        input_schema: || schema_of::<DaemonFleetStatusInput>(),
        output_schema: || envelope_schema::<DaemonFleetStatusOutput>(),
    }, handler: crate::operations::daemon::daemon_fleet_status, input: DaemonFleetStatusInput, output: DaemonFleetStatusOutput;
    DaemonOwnership => "daemon_ownership", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon ownership",
        description: "Report declared daemon ownership scopes and conservative overlap conflicts.",
        group: CapabilityGroup::Daemon,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<DaemonOwnershipInput>(),
        output_schema: || envelope_schema::<DaemonOwnershipOutput>(),
    }, handler: crate::operations::daemon::daemon_ownership, input: DaemonOwnershipInput, output: DaemonOwnershipOutput;
    DaemonEvents => "daemon_events", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon events",
        description: "Read a page of sequenced events from a daemon journal.",
        group: CapabilityGroup::Daemon,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.events"],
        feature: None,
        input_schema: || schema_of::<DaemonEventsInput>(),
        output_schema: || envelope_schema::<EventsPage>(),
    }, handler: crate::operations::daemon::daemon_events, input: DaemonEventsInput, output: EventsPage;
    DaemonTrigger => "daemon_trigger", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon trigger",
        description: "Trigger a reconciliation sweep now, or queue it behind the active activity.",
        group: CapabilityGroup::Daemon,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonTriggerOutput>(),
    }, handler: crate::operations::daemon::daemon_trigger, input: DaemonTarget, output: DaemonTriggerOutput;
    DaemonPause => "daemon_pause", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon pause",
        description: "Pause new sweeps and integration runs.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonPauseOutput>(),
    }, handler: crate::operations::daemon::daemon_pause, input: DaemonTarget, output: DaemonPauseOutput;
    DaemonResume => "daemon_resume", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon resume",
        description: "Resume paused daemon scheduling.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonResumeOutput>(),
    }, handler: crate::operations::daemon::daemon_resume, input: DaemonTarget, output: DaemonResumeOutput;
    DaemonReload => "daemon_reload", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon reload",
        description: "Reload the daemon's integrations and fleet declaration.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonReloadOutput>(),
    }, handler: crate::operations::daemon::daemon_reload, input: DaemonTarget, output: DaemonReloadOutput;
    DaemonDrain => "daemon_drain", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Daemon drain",
        description: "Drain the daemon: finish the active activity and stop cleanly.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        feature: None,
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonDrainOutput>(),
    }, handler: crate::operations::daemon::daemon_drain, input: DaemonTarget, output: DaemonDrainOutput;
    CoordinatorStatus => "coordinator_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Coordinator status",
        description: "Read the coordinator worker snapshot with presence, queue, lease and audit state.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<CoordinatorStatusInput>(),
        output_schema: || envelope_schema::<CoordinatorStatusOutput>(),
    }, handler: crate::operations::coordinator::coordinator_status, input: CoordinatorStatusInput, output: CoordinatorStatusOutput;
    CoordinatorNodes => "coordinator_nodes", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Coordinator nodes",
        description: "List registered coordinator nodes, optionally filtered by tenant or online state.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<CoordinatorNodesInput>(),
        output_schema: || envelope_schema::<CoordinatorNodesOutput>(),
    }, handler: crate::operations::coordinator::coordinator_nodes, input: CoordinatorNodesInput, output: CoordinatorNodesOutput;
    CoordinatorQueue => "coordinator_queue", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Coordinator queue",
        description: "List desired-state offline queue entries, optionally filtered by node or state.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<CoordinatorQueueInput>(),
        output_schema: || envelope_schema::<CoordinatorQueueOutput>(),
    }, handler: crate::operations::coordinator::coordinator_queue, input: CoordinatorQueueInput, output: CoordinatorQueueOutput;
    CoordinatorLeases => "coordinator_leases", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Coordinator leases",
        description: "List tracked authority lease records, optionally filtered by node or state.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<CoordinatorLeasesInput>(),
        output_schema: || envelope_schema::<CoordinatorLeasesOutput>(),
    }, handler: crate::operations::coordinator::coordinator_leases, input: CoordinatorLeasesInput, output: CoordinatorLeasesOutput;
    IntegrationStatus => "integration_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Integration status",
        description: "Summarise every declared integration without applying changes.",
        group: CapabilityGroup::Integration,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        feature: None,
        input_schema: || schema_of::<IntegrationStatusInput>(),
        output_schema: || envelope_schema::<IntegrationStatusOutput>(),
    }, handler: crate::operations::integration::integration_status, input: IntegrationStatusInput, output: IntegrationStatusOutput;
    IntegrationPlan => "integration_plan", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Integration plan",
        description: "Observe and plan one declared integration without applying changes.",
        group: CapabilityGroup::Integration,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        feature: None,
        input_schema: || schema_of::<IntegrationPlanInput>(),
        output_schema: || envelope_schema::<IntegrationReconcileOutput>(),
    }, handler: crate::operations::integration::integration_plan, input: IntegrationPlanInput, output: IntegrationReconcileOutput;
    IntegrationApply => "integration_apply", {
        approval: ApprovalTargetPolicy::plan_required(),
        title: "Integration apply",
        description: "Converge one declared integration to its declared desired state.",
        group: CapabilityGroup::Integration,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        feature: None,
        input_schema: || schema_of::<IntegrationApplyInput>(),
        output_schema: || envelope_schema::<IntegrationReconcileOutput>(),
    }, handler: crate::operations::integration::integration_apply, input: IntegrationApplyInput, output: IntegrationReconcileOutput;
    IntegrationRollback => "integration_rollback", {
        approval: ApprovalTargetPolicy::plan_forbidden(),
        title: "Integration rollback",
        description: "Undo the last recorded plan for one declared integration.",
        group: CapabilityGroup::Integration,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        feature: None,
        input_schema: || schema_of::<IntegrationRollbackInput>(),
        output_schema: || envelope_schema::<IntegrationRollbackOutput>(),
    }, handler: crate::operations::integration::integration_rollback, input: IntegrationRollbackInput, output: IntegrationRollbackOutput;
    IntegrationCheck => "integration_check", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Integration check",
        description: "Check declarations, handshake, settings, desired state and env presence offline.",
        group: CapabilityGroup::Integration,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        feature: None,
        input_schema: || schema_of::<IntegrationCheckInput>(),
        output_schema: || envelope_schema::<IntegrationCheckOutput>(),
    }, handler: crate::operations::integration::integration_check, input: IntegrationCheckInput, output: IntegrationCheckOutput;
    AuditList => "audit_list", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Audit list",
        description: "Read recorded operational audit entries, newest first.",
        group: CapabilityGroup::Audit,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["sign.audit"],
        feature: None,
        input_schema: || schema_of::<AuditListInput>(),
        output_schema: || envelope_schema::<AuditListOutput>(),
    }, handler: crate::operations::audit::audit_list, input: AuditListInput, output: AuditListOutput;
    ApprovalRequest => "approval_request", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Request approval",
        description:
        "Create a pending approval request for a destructive capability; an approver can approve it by id.",
        group: CapabilityGroup::Approval,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["approvals.mediate"],
        feature: None,
        input_schema: || schema_of::<ApprovalRequestInput>(),
        output_schema: || envelope_schema::<ApprovalRequest>(),
    }, handler: crate::operations::approval::approval_request, input: ApprovalRequestInput, output: ApprovalRequest;
    StorePull => "store_pull", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Pull store closure",
        description:
        "Pull a pinned Nix store closure path-by-path from ordered Iroh sources over store-path-v1, verify signed closure pages/manifests/chunks and Nix trust, import only missing paths, register a GC root and return the delta report.",
        group: CapabilityGroup::Store,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["store.pull"],
        feature: None,
        input_schema: || schema_of::<StorePullInput>(),
        output_schema: || envelope_schema::<StorePullReport>(),
    }, handler: crate::operations::store::store_pull, input: StorePullInput, output: StorePullReport;
    StoreServe => "store_serve", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Serve store closure",
        description:
        "Publish explicit Nix store closure roots from the local store for path-by-path serving to explicitly granted peers over store-path-v1 and return closure digests and the local endpoint ticket.",
        group: CapabilityGroup::Store,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["store.serve"],
        feature: None,
        input_schema: || schema_of::<StoreServeInput>(),
        output_schema: || envelope_schema::<StoreServeOutput>(),
    }, handler: crate::operations::store::store_serve, input: StoreServeInput, output: StoreServeOutput;
    CacheServe => "cache_serve", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Serve local cache",
        description:
        "Expose explicitly named cached artifacts or blob hashes to trusted peers through the local artifact cache.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.serve"],
        feature: None,
        input_schema: || schema_of::<CacheServeInput>(),
        output_schema: || envelope_schema::<CacheServeOutput>(),
    }, handler: crate::operations::store::cache_serve, input: CacheServeInput, output: CacheServeOutput;
    CacheStatus => "cache_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Cache status",
        description:
        "Report namespace cache manifests, chunks, variants, pins, quotas, usage metrics and active uploads.",
        group: CapabilityGroup::Cache,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.status"],
        feature: None,
        input_schema: || schema_of::<CacheStatusInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheStatus>(),
    }, handler: crate::operations::cache::cache_status, input: CacheStatusInput, output: nod_domain::cache::model::CacheStatus;
    CachePush => "cache_push", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache push",
        description:
        "Push Nix store paths (or closures) into the namespace cache with hash verification, trust policy, conflict guard and server-side signing.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["cache.push"],
        feature: None,
        input_schema: || schema_of::<CachePushInput>(),
        output_schema: || envelope_schema::<CachePushOutput>(),
    }, handler: crate::operations::cache::cache_push, input: CachePushInput, output: CachePushOutput;
    CacheVerify => "cache_verify", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Cache verify",
        description:
        "Verify cache manifests, chunk encodings, NAR reconstruction and cached HTTP variants.",
        group: CapabilityGroup::Cache,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["cache.verify"],
        feature: None,
        input_schema: || schema_of::<CacheVerifyInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheVerifyReport>(),
    }, handler: crate::operations::cache::cache_verify, input: CacheVerifyInput, output: nod_domain::cache::model::CacheVerifyReport;
    CacheGc => "cache_gc", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache GC",
        description:
        "Compute or execute closure-aware cache garbage collection with pin/lease protection and commit-before-delete.",
        group: CapabilityGroup::Cache,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["cache.gc"],
        feature: None,
        input_schema: || schema_of::<CacheGcInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheGcReport>(),
    }, handler: crate::operations::cache::cache_gc, input: CacheGcInput, output: nod_domain::cache::model::CacheGcReport;
    CachePin => "cache_pin", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache pin",
        description: "Create a manual or rollout/generation pin for a cached store path or closure.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.pin"],
        feature: None,
        input_schema: || schema_of::<CachePinInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CachePinReport>(),
    }, handler: crate::operations::cache::cache_pin, input: CachePinInput, output: nod_domain::cache::model::CachePinReport;
    CacheUnpin => "cache_unpin", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache unpin",
        description: "Remove cache pins by id, store path or owner.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.unpin"],
        feature: None,
        input_schema: || schema_of::<CacheUnpinInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CachePinReport>(),
    }, handler: crate::operations::cache::cache_unpin, input: CacheUnpinInput, output: nod_domain::cache::model::CachePinReport;
    CacheExport => "cache_export", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache export",
        description: "Export namespace metadata, manifests, chunks and variants to a directory.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.export"],
        feature: None,
        input_schema: || schema_of::<CacheExportInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheExportReport>(),
    }, handler: crate::operations::cache::cache_export, input: CacheExportInput, output: nod_domain::cache::model::CacheExportReport;
    CacheDelete => "cache_delete", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache delete",
        description: "Delete cache store paths or a whole namespace with tombstones and physical cleanup.",
        group: CapabilityGroup::Cache,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: false,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.delete"],
        feature: None,
        input_schema: || schema_of::<CacheDeleteInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheDeleteReport>(),
    }, handler: crate::operations::cache::cache_delete, input: CacheDeleteInput, output: nod_domain::cache::model::CacheDeleteReport;
    CacheRebuildIndex => "cache_rebuild_index", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache rebuild index",
        description: "Rebuild namespace metadata from stored manifest/chunk objects.",
        group: CapabilityGroup::Cache,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.rebuild"],
        feature: None,
        input_schema: || schema_of::<CacheRebuildInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::model::CacheRebuildReport>(),
    }, handler: crate::operations::cache::cache_rebuild_index, input: CacheRebuildInput, output: nod_domain::cache::model::CacheRebuildReport;
    CachePeers => "cache_peers", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Cache peers",
        description:
        "List configured trusted cache peers, explicit namespace grants, TTL-bound availability hints, Tier 0/Tier 1 snapshots and source metrics.",
        group: CapabilityGroup::Cache,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.peers"],
        feature: None,
        input_schema: || schema_of::<CachePeersInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::peer::CachePeersReport>(),
    }, handler: crate::operations::cache::cache_peers, input: CachePeersInput, output: nod_domain::cache::peer::CachePeersReport;
    CacheFetch => "cache_fetch", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache fetch",
        description:
        "Fetch a store path or closure from authorized Tier 0/Tier 2 peers, local staging resume or explicit upstream HTTP caches, verify every chunk/manifest/signature and import it into the local Nix store.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["cache.fetch"],
        feature: None,
        input_schema: || schema_of::<CacheFetchInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::peer::CacheFetchReport>(),
    }, handler: crate::operations::cache::cache_fetch, input: CacheFetchInput, output: nod_domain::cache::peer::CacheFetchReport;
    CachePrefetch => "cache_prefetch", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache prefetch",
        description:
        "Explicitly prefetch store paths or closures into the configured local Nix store or bounded Tier 1b peer cache under policy, audit and metering events.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["cache.prefetch"],
        feature: None,
        input_schema: || schema_of::<CachePrefetchInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::peer::CachePrefetchReport>(),
    }, handler: crate::operations::cache::cache_prefetch, input: CachePrefetchInput, output: nod_domain::cache::peer::CachePrefetchReport;
    CacheKeys => "cache_keys", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Cache keys",
        description:
        "List loaded cache signing keys, primary/overlap active keys, retired keys and revoked key ids for a namespace without exposing secret material.",
        group: CapabilityGroup::Cache,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.keys"],
        feature: None,
        input_schema: || schema_of::<CacheKeysInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::keys::CacheKeysReport>(),
    }, handler: crate::operations::cache::cache_keys, input: CacheKeysInput, output: nod_domain::cache::keys::CacheKeysReport;
    CacheKeyRotate => "cache_key_rotate", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache key rotate",
        description:
        "Start signing-key rotation overlap by adding a new primary key while keeping existing active keys signing until retired.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.keys"],
        feature: None,
        input_schema: || schema_of::<CacheKeyRotateInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::keys::CacheKeysReport>(),
    }, handler: crate::operations::cache::cache_key_rotate, input: CacheKeyRotateInput, output: nod_domain::cache::keys::CacheKeysReport;
    CacheKeyRetire => "cache_key_retire", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache key retire",
        description:
        "Retire an active non-primary signing key after overlap propagation so new narinfos are signed only by remaining active keys.",
        group: CapabilityGroup::Cache,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.keys"],
        feature: None,
        input_schema: || schema_of::<CacheKeyRetireInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::keys::CacheKeysReport>(),
    }, handler: crate::operations::cache::cache_key_retire, input: CacheKeyRetireInput, output: nod_domain::cache::keys::CacheKeysReport;
    CacheKeyRevoke => "cache_key_revoke", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache key revoke",
        description:
        "Revoke a signing key id or trusted Nix key for a namespace fail-closed; revoked signatures are rejected before serve/import/build-through.",
        group: CapabilityGroup::Cache,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.keys"],
        feature: None,
        input_schema: || schema_of::<CacheKeyRevokeInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::keys::CacheKeysReport>(),
    }, handler: crate::operations::cache::cache_key_revoke, input: CacheKeyRevokeInput, output: nod_domain::cache::keys::CacheKeysReport;
    CacheScrub => "cache_scrub", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Cache scrub",
        description:
        "Run a non-destructive integrity scrub over cache manifests, chunks, variants and object/index consistency, reporting typed issues, orphan objects and scrub metrics.",
        group: CapabilityGroup::Cache,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.scrub"],
        feature: None,
        input_schema: || schema_of::<CacheScrubInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::scrub::CacheScrubReport>(),
    }, handler: crate::operations::cache::cache_scrub, input: CacheScrubInput, output: nod_domain::cache::scrub::CacheScrubReport;
    CacheRepair => "cache_repair", {
        approval: ApprovalTargetPolicy::open(),
        title: "Cache repair",
        description:
        "Repair cache integrity issues: rewrite missing manifest objects from the index, remove corrupt variants, quarantine corrupt chunks and mark unrecoverable paths unavailable with tombstones; supports dry-run.",
        group: CapabilityGroup::Cache,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["cache.repair"],
        feature: None,
        input_schema: || schema_of::<CacheRepairInput>(),
        output_schema: || envelope_schema::<nod_domain::cache::scrub::CacheRepairReport>(),
    }, handler: crate::operations::cache::cache_repair, input: CacheRepairInput, output: nod_domain::cache::scrub::CacheRepairReport;
    BuildPlan => "build_plan", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Build plan",
        description:
        "Preview a deterministic distributed build plan, graph summary and plan hash without building or activating.",
        group: CapabilityGroup::Build,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build"],
        feature: None,
        input_schema: || schema_of::<BuildPlanPreviewInput>(),
        output_schema: || envelope_schema::<BuildPlanPreviewOutput>(),
    }, handler: crate::operations::build::build_plan, input: BuildPlanPreviewInput, output: BuildPlanPreviewOutput;
    BuildStatus => "build_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Build status",
        description: "Read persisted distributed build campaign status and step counts.",
        group: CapabilityGroup::Build,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<BuildStatusInput>(),
        output_schema: || envelope_schema::<BuildStatusOutput>(),
    }, handler: crate::operations::build::build_status, input: BuildStatusInput, output: BuildStatusOutput;
    BuildCancel => "build_cancel", {
        approval: ApprovalTargetPolicy::open(),
        title: "Build cancel",
        description: "Cancel an active distributed build campaign, broadcast signed cancels and release GC roots.",
        group: CapabilityGroup::Build,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<BuildCancelInput>(),
        output_schema: || envelope_schema::<BuildCancelOutput>(),
    }, handler: crate::operations::build::build_cancel, input: BuildCancelInput, output: BuildCancelOutput;
    BuildBuilders => "build_builders", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Build builders",
        description: "List configured builder nodes, slots, capabilities and lease activity.",
        group: CapabilityGroup::Build,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<BuildBuildersInput>(),
        output_schema: || envelope_schema::<BuildBuildersOutput>(),
    }, handler: crate::operations::build::build_builders, input: BuildBuildersInput, output: BuildBuildersOutput;
    BuildQueue => "build_queue", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Build queue",
        description: "Show distributed build campaign step queues and status counts.",
        group: CapabilityGroup::Build,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<BuildQueueInput>(),
        output_schema: || envelope_schema::<BuildQueueOutput>(),
    }, handler: crate::operations::build::build_queue, input: BuildQueueInput, output: BuildQueueOutput;
    BuildLeases => "build_leases", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Build leases",
        description: "List distributed build lease ledger records and fencing tokens.",
        group: CapabilityGroup::Build,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<BuildLeasesInput>(),
        output_schema: || envelope_schema::<BuildLeasesOutput>(),
    }, handler: crate::operations::build::build_leases, input: BuildLeasesInput, output: BuildLeasesOutput;
    ConfigCheck => "config_check", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Check configuration change",
        description:
        "Compare a base revision with the candidate working tree using paired read-only configuration evaluation.",
        group: CapabilityGroup::Config,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigCheckInput>(),
        output_schema: || envelope_schema::<ConfigCheckOutput>(),
    }, handler: crate::operations::config::config_check, input: ConfigCheckInput, output: ConfigCheckOutput;
    ConfigExplain => "config_explain", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Explain configuration option",
        description:
        "Explain one exact option or value path with definitions, origins, derived states and reach across discovered systems.",
        group: CapabilityGroup::Config,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigExplainInput>(),
        output_schema: || envelope_schema::<ConfigExplainOutput>(),
    }, handler: crate::operations::config::config_explain, input: ConfigExplainInput, output: ConfigExplainOutput;
    ConfigPropose => "config_propose", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Propose configuration intent change",
        description:
        "Compile typed intent changes, prove them through levels 0-4, write/stage atomically and keep or revert.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigProposeInput>(),
        output_schema: || envelope_schema::<ConfigProposeOutput>(),
    }, handler: crate::operations::config::config_propose, input: ConfigProposeInput, output: ConfigProposeOutput;
    ConfigInit => "config_init", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Initialize configuration layer layout",
        description:
        "Scaffold nod-owned layout v1 files (loader and .gitkeep) or verify anchor coverage and inert proof read-only.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigInitInput>(),
        output_schema: || envelope_schema::<ConfigInitOutput>(),
    }, handler: crate::operations::config::config_init, input: ConfigInitInput, output: ConfigInitOutput;
    ConfigCommit => "config_commit", {
        approval: ApprovalTargetPolicy::plan_required(),
        title: "Commit configuration intent proposal",
        description:
        "Commit a proved intent proposal through local Git compare-and-set, optionally create a branch or reprove the working tree.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigCommitInput>(),
        output_schema: || envelope_schema::<ConfigCommitOutput>(),
    }, handler: crate::operations::config::config_commit, input: ConfigCommitInput, output: ConfigCommitOutput;
    ConfigFreeze => "config_freeze", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Freeze configuration intents",
        description:
        "Render intents into the hand-owned frozen standalone module and delete intent files after drvPath/assertion equivalence proof.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigFreezeInput>(),
        output_schema: || envelope_schema::<ConfigFreezeOutput>(),
    }, handler: crate::operations::config::config_freeze, input: ConfigFreezeInput, output: ConfigFreezeOutput;
    ConfigExport => "config_export", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Export configuration intents as Nix",
        description:
        "Render the frozen standalone module format from the snapshot intent set read-only, redacted, optionally writing an output file.",
        group: CapabilityGroup::Config,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigExportInput>(),
        output_schema: || envelope_schema::<ConfigExportOutput>(),
    }, handler: crate::operations::config::config_export, input: ConfigExportInput, output: ConfigExportOutput;
    ConfigGate => "config_gate", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Gate configuration rollout",
        description:
        "Prove a committed base-to-revision change with levels 0-4, four-evaluation I3 attribution and a deterministic gate record.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigGateInput>(),
        output_schema: || envelope_schema::<ConfigGateOutput>(),
    }, handler: crate::operations::config::config_gate, input: ConfigGateInput, output: ConfigGateOutput;
    ConfigHandover => "config_handover", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Release or detach hand configuration",
        description:
        "Apply a verified patch and move path ownership between hand Nix and intents with equivalence and ownership proof.",
        group: CapabilityGroup::Config,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["exec.eval"],
        feature: Some(crate::config_layer::CONFIG_LAYER_FEATURE),
        input_schema: || schema_of::<ConfigHandoverInput>(),
        output_schema: || envelope_schema::<ConfigHandoverOutput>(),
    }, handler: crate::operations::config::config_handover, input: ConfigHandoverInput, output: ConfigHandoverOutput;
    EnrollmentStatus => "enrollment_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Enrollment status",
        description:
        "Show coordinator enrollment enabled flag, bindings, counts, limits and metrics (no credentials).",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentStatusInput>(),
        output_schema: || envelope_schema::<EnrollmentStatusOutput>(),
    }, handler: crate::operations::enrollment::enrollment_status, input: EnrollmentStatusInput, output: EnrollmentStatusOutput;
    EnrollmentTokens => "enrollment_tokens", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Enrollment tokens",
        description: "List remote enrollment token metadata (never credentials, signatures or nonces).",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentTokensInput>(),
        output_schema: || envelope_schema::<EnrollmentTokensOutput>(),
    }, handler: crate::operations::enrollment::enrollment_tokens, input: EnrollmentTokensInput, output: EnrollmentTokensOutput;
    EnrollmentDevices => "enrollment_devices", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Enrollment devices",
        description: "List remote enrollment devices and pending entries (default pending, cleanup applied first).",
        group: CapabilityGroup::Coordinator,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentDevicesInput>(),
        output_schema: || envelope_schema::<EnrollmentDevicesOutput>(),
    }, handler: crate::operations::enrollment::enrollment_devices, input: EnrollmentDevicesInput, output: EnrollmentDevicesOutput;
    EnrollmentTokenIssue => "enrollment_token_issue", {
        approval: ApprovalTargetPolicy::open(),
        title: "Issue enrollment token",
        description:
        "Issue a signed single-device or batch enrollment token; returns the credential once and is never exposed over MCP.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: false,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentTokenIssueInput>(),
        output_schema: || envelope_schema::<EnrollmentTokenIssueOutput>(),
    }, handler: crate::operations::enrollment::enrollment_token_issue, input: EnrollmentTokenIssueInput, output: EnrollmentTokenIssueOutput;
    EnrollmentTokenRevoke => "enrollment_token_revoke", {
        approval: ApprovalTargetPolicy::open(),
        title: "Revoke enrollment token",
        description: "Revoke an enrollment token idempotently and cancel its pending uses; active devices stay active.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentTokenRevokeInput>(),
        output_schema: || envelope_schema::<EnrollmentTokenRevokeOutput>(),
    }, handler: crate::operations::enrollment::enrollment_token_revoke, input: EnrollmentTokenRevokeInput, output: EnrollmentTokenRevokeOutput;
    EnrollmentDeviceAccept => "enrollment_device_accept", {
        approval: ApprovalTargetPolicy::open(),
        title: "Accept enrollment device",
        description:
        "Accept a pending device, optionally assigning a hostname and existing profile reference; re-enrollment revokes the old key atomically.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentDeviceAcceptInput>(),
        output_schema: || envelope_schema::<EnrollmentDeviceAcceptOutput>(),
    }, handler: crate::operations::enrollment::enrollment_device_accept, input: EnrollmentDeviceAcceptInput, output: EnrollmentDeviceAcceptOutput;
    EnrollmentDeviceReject => "enrollment_device_reject", {
        approval: ApprovalTargetPolicy::open(),
        title: "Reject enrollment device",
        description: "Reject a pending device idempotently; re-enrollment leaves the old active key untouched.",
        group: CapabilityGroup::Coordinator,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.plan"],
        feature: None,
        input_schema: || schema_of::<EnrollmentDeviceRejectInput>(),
        output_schema: || envelope_schema::<EnrollmentDeviceRejectOutput>(),
    }, handler: crate::operations::enrollment::enrollment_device_reject, input: EnrollmentDeviceRejectInput, output: EnrollmentDeviceRejectOutput;
    ReleaseAuthorizationStatus => "release_authorization_status", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Release authorization status",
        description:
        "Read the local customer-held authorization mode, public keys, release floor, last authorization and local rollback outcomes.",
        group: CapabilityGroup::Sync,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<ReleaseAuthorizationStatusInput>(),
        output_schema: || envelope_schema::<ReleaseAuthorizationStatusOutput>(),
    }, handler: crate::operations::authority::release_authorization_status, input: ReleaseAuthorizationStatusInput, output: ReleaseAuthorizationStatusOutput;
    ReleaseAuthorizationVerify => "release_authorization_verify", {
        approval: ApprovalTargetPolicy::unsupported(),
        title: "Verify release authorization",
        description:
        "Verify a caller-supplied release authorization against local keys, binding, validity and release order without recording it.",
        group: CapabilityGroup::Sync,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: false,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["exec.status"],
        feature: None,
        input_schema: || schema_of::<ReleaseAuthorizationVerifyInput>(),
        output_schema: || envelope_schema::<ReleaseAuthorizationVerifyOutput>(),
    }, handler: crate::operations::authority::release_authorization_verify, input: ReleaseAuthorizationVerifyInput, output: ReleaseAuthorizationVerifyOutput;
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

/// Whether an operation changes nothing, changes state, or is destructive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// Observes only.
    ReadOnly,
    /// Changes state without destroying anything.
    StateChanging,
    /// May destroy or replace state / deploy configurations.
    Destructive,
}

/// How host scope is validated for an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScopeRequirement {
    /// No fleet host scope.
    None,
    /// Optional scope; empty has operation-specific default.
    Optional,
    /// Explicit scope is required.
    Required,
    /// Exactly one concrete host is required.
    SingleHost,
}

/// Whether repeating an operation has additional effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Idempotency {
    /// No side effects.
    Pure,
    /// Repeating converges to the same state.
    Idempotent,
    /// Repeating performs the action again.
    NonIdempotent,
}

/// Grouping used by documentation and UI listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityGroup {
    Meta,
    Fleet,
    Deploy,
    Sync,
    Daemon,
    Coordinator,
    Integration,
    Audit,
    Approval,
    Store,
    Cache,
    Build,
    /// Read-only configuration-layer operations (CFG-2).
    Config,
    /// CLI-only utility command or control-plane client operation.
    Cli,
}

/// MCP-style annotation mapping derived from a capability spec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityAnnotations {
    /// Operation does not modify state.
    pub read_only_hint: bool,
    /// Operation may destructively change state.
    pub destructive_hint: bool,
    /// Repeating the operation is idempotent.
    pub idempotent_hint: bool,
    /// Operation interacts with the outside world.
    pub open_world_hint: bool,
}

/// One catalog entry.
#[derive(Debug, Clone, Copy)]
pub struct CapabilitySpec {
    /// Operation id.
    pub id: CapabilityId,
    /// Human title.
    pub title: &'static str,
    /// Human description.
    pub description: &'static str,
    /// Group.
    pub group: CapabilityGroup,
    /// Effect class.
    pub effect: Effect,
    /// Scope requirement.
    pub scope: ScopeRequirement,
    /// Idempotency class.
    pub idempotency: Idempotency,
    /// Reaches hosts, closures, provider APIs or remote daemons.
    pub open_world: bool,
    /// May take a long time.
    pub long_running: bool,
    /// Can emit NDJSON event lines before the result.
    pub streaming_events: bool,
    /// Exposed as an MCP tool.
    pub mcp_exposed: bool,
    /// Node capabilities required to execute this operation.
    pub required_node_capabilities: &'static [&'static str],
    /// Optional feature flag required for this operation to be advertised.
    pub feature: Option<&'static str>,
    /// Approval/plan-binding metadata for this operation.
    pub approval: ApprovalTargetPolicy,
    /// Input JSON Schema generator.
    pub input_schema: fn() -> Value,
    /// Output envelope JSON Schema generator.
    pub output_schema: fn() -> Value,
}

impl CapabilitySpec {
    /// Derived MCP annotation hints.
    pub fn annotations(&self) -> CapabilityAnnotations {
        CapabilityAnnotations {
            read_only_hint: self.effect == Effect::ReadOnly,
            destructive_hint: self.effect == Effect::Destructive,
            idempotent_hint: self.idempotency != Idempotency::NonIdempotent,
            open_world_hint: self.open_world,
        }
    }

    /// Builds the serializable descriptor including generated schemas.
    pub fn descriptor(&self) -> CapabilityDescriptor {
        CapabilityDescriptor {
            id: self.id,
            title: self.title.to_string(),
            description: self.description.to_string(),
            group: self.group,
            effect: self.effect,
            scope: self.scope,
            idempotency: self.idempotency,
            open_world: self.open_world,
            long_running: self.long_running,
            streaming_events: self.streaming_events,
            mcp_exposed: self.mcp_exposed,
            required_node_capabilities: self
                .required_node_capabilities
                .iter()
                .map(|id| {
                    NodeCapabilityId::parse(id)
                        .expect("catalog required capability must be a valid node capability id")
                })
                .collect(),
            approval: self.approval,
            annotations: self.annotations(),
            input_schema: (self.input_schema)(),
            output_schema: (self.output_schema)(),
        }
    }
}

/// Serialized catalog entry returned by `capabilities_list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct CapabilityDescriptor {
    /// Operation id.
    pub id: CapabilityId,
    /// Human title.
    pub title: String,
    /// Human description.
    pub description: String,
    /// Group.
    pub group: CapabilityGroup,
    /// Effect class.
    pub effect: Effect,
    /// Scope requirement.
    pub scope: ScopeRequirement,
    /// Idempotency class.
    pub idempotency: Idempotency,
    /// Reaches hosts, closures, provider APIs or remote daemons.
    pub open_world: bool,
    /// May take a long time.
    pub long_running: bool,
    /// Can emit NDJSON event lines before the result.
    pub streaming_events: bool,
    /// Exposed as an MCP tool.
    pub mcp_exposed: bool,
    /// Node capabilities required to execute this operation.
    pub required_node_capabilities: Vec<NodeCapabilityId>,
    /// Approval/plan-binding metadata.
    pub approval: ApprovalTargetPolicy,
    /// Derived annotation hints.
    pub annotations: CapabilityAnnotations,
    /// JSON Schema of the operation input.
    pub input_schema: Value,
    /// JSON Schema of the `Envelope<Output>` result.
    pub output_schema: Value,
}

fn schema_of<T: JsonSchema>() -> Value {
    serde_json::to_value(schema_for!(T)).unwrap_or(Value::Null)
}

fn envelope_schema<T: JsonSchema>() -> Value {
    schema_of::<Envelope<T>>()
}

/// The full v1 catalog in deterministic order.
pub fn catalog() -> &'static [CapabilitySpec] {
    &CATALOG
}

/// Looks up one spec by id.
pub fn spec(id: CapabilityId) -> &'static CapabilitySpec {
    CATALOG
        .iter()
        .find(|entry| entry.id == id)
        .expect("every CapabilityId has a catalog entry")
}

/// Approval metadata for an operation id. Known catalog operations use their
/// descriptor metadata; open/plugin operation ids are accepted with an optional
/// plan hash.
pub fn approval_policy_for(capability: &str) -> ApprovalTargetPolicy {
    CapabilityId::from_str(capability)
        .map(|id| spec(id).approval)
        .unwrap_or_else(|_| ApprovalTargetPolicy::open())
}

/// Stable operation ids for CLI leaves that are not core catalog operations.
pub mod cli_ops {
    pub const APPROVE: &str = "approve";
    pub const APPROVALS: &str = "approvals";
    pub const AGENT_ADD: &str = "agent_add";
    pub const AGENT_LIST: &str = "agent_list";
    pub const AGENT_REVOKE: &str = "agent_revoke";
    pub const AGENT_ROTATE: &str = "agent_rotate";
    pub const MCP: &str = "mcp";
    pub const AUDIT_VERIFY: &str = "audit_verify";
    pub const DAEMON: &str = "daemon";
    pub const BUILD: &str = "build";
    pub const CHECK: &str = "check";
    pub const EXEC: &str = "exec";
    pub const DASHBOARD: &str = "dashboard";
    pub const INPUTS: &str = "inputs";
    pub const METADATA: &str = "metadata";
    pub const UPDATE: &str = "update";
    pub const GENERATIONS: &str = "generations";
    pub const GC: &str = "gc";
    pub const COPY: &str = "copy";
    pub const EVAL: &str = "eval";
    pub const INFO: &str = "info";
    pub const REBOOT: &str = "reboot";
    pub const SECRETS_CHECK: &str = "secrets_check";
    pub const SECRETS_REKEY: &str = "secrets_rekey";
    pub const PROVIDER_LIST: &str = "provider_list";
    pub const PROVIDER_INSPECT: &str = "provider_inspect";
    pub const PROVIDER_SCHEMA: &str = "provider_schema";
    pub const PROVIDER_TEST: &str = "provider_test";
    pub const INTEGRATION_ADOPT: &str = "integration_adopt";
    pub const CONFIG: &str = "config";
    pub const STORE_OPTIMIZE: &str = "store_optimize";
    pub const STORE_PUSH: &str = "store_push";
    pub const GRAPH: &str = "graph";
    pub const EXPORT: &str = "export";
    pub const INIT: &str = "init";
    pub const ISO: &str = "iso";
    pub const WATCH: &str = "watch";
    pub const AUTHORITY_KEYGEN: &str = "authority_keygen";
    pub const AUTHORITY_SIGN: &str = "authority_sign";
    pub const AUTHORITY_STATEMENT_SIGN: &str = "authority_statement_sign";
}

/// Metadata for a CLI leaf operation that is not a core catalog operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CliOperationSpec {
    /// Envelope operation id.
    pub operation: &'static str,
    /// Policy capability id.
    pub capability: &'static str,
    /// Layer that enforces policy for this operation.
    pub mechanism: &'static str,
    /// Human title.
    pub title: &'static str,
    /// Human description.
    pub description: &'static str,
    /// Grouping used for listings/documentation.
    pub group: CapabilityGroup,
    /// Effect class for policy and audit.
    pub effect: Effect,
    /// Approval/plan-binding metadata.
    pub approval: ApprovalTargetPolicy,
}

macro_rules! cli_operation {
    ($operation:expr, $capability:expr, $mechanism:expr, $title:expr, $description:expr, $group:expr, $effect:expr) => {
        CliOperationSpec {
            operation: $operation,
            capability: $capability,
            mechanism: $mechanism,
            title: $title,
            description: $description,
            group: $group,
            effect: $effect,
            approval: ApprovalTargetPolicy::unsupported(),
        }
    };
}

static CLI_OPERATIONS: &[CliOperationSpec] = &[
    cli_operation!(
        cli_ops::APPROVE,
        "approval.create",
        "daemon_control",
        "Approve capability",
        "Create an approval or approve a pending request.",
        CapabilityGroup::Approval,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::APPROVALS,
        "approval.list",
        "daemon_control",
        "List approvals",
        "List pending requests and recorded approvals.",
        CapabilityGroup::Approval,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::AGENT_ADD,
        "agent.add",
        "daemon_control",
        "Add agent",
        "Create a local agent credential.",
        CapabilityGroup::Daemon,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::AGENT_LIST,
        "agent.list",
        "daemon_control",
        "List agents",
        "List local agent credentials.",
        CapabilityGroup::Daemon,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::AGENT_REVOKE,
        "agent.revoke",
        "daemon_control",
        "Revoke agent",
        "Revoke a local agent credential.",
        CapabilityGroup::Daemon,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::AGENT_ROTATE,
        "agent.rotate",
        "daemon_control",
        "Rotate agent",
        "Rotate a local agent token.",
        CapabilityGroup::Daemon,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::MCP,
        "mcp",
        "mcp_tool_policy",
        "MCP server",
        "Run the MCP adapter over the shared catalog.",
        CapabilityGroup::Meta,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::AUDIT_VERIFY,
        "audit.verify",
        "daemon_control",
        "Verify audit",
        "Verify the daemon signed audit chain.",
        CapabilityGroup::Audit,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::DAEMON,
        "daemon",
        "daemon_runtime",
        "Daemon runtime",
        "Run or control the local node runtime daemon.",
        CapabilityGroup::Daemon,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::BUILD,
        "cli_build",
        "cli_policy",
        "Build",
        "Build host closures without activating them.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::CHECK,
        "cli_check",
        "cli_policy",
        "Check",
        "Validate configuration and fleet definitions.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::EXEC,
        "cli_exec",
        "cli_policy",
        "Exec",
        "Run an argv command on selected hosts.",
        CapabilityGroup::Cli,
        Effect::Destructive
    ),
    cli_operation!(
        cli_ops::DASHBOARD,
        "cli_dashboard",
        "cli_policy",
        "Dashboard",
        "Render the local fleet dashboard.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::INPUTS,
        "cli_inputs",
        "cli_policy",
        "Inputs",
        "Inspect flake inputs.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::METADATA,
        "cli_metadata",
        "cli_policy",
        "Metadata",
        "Inspect flake metadata.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::UPDATE,
        "cli_update",
        "cli_policy",
        "Update",
        "Update flake inputs.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::GENERATIONS,
        "cli_generations",
        "cli_policy",
        "Generations",
        "List system generations.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::GC,
        "cli_gc",
        "cli_policy",
        "Garbage collect",
        "Collect garbage on selected hosts.",
        CapabilityGroup::Cli,
        Effect::Destructive
    ),
    cli_operation!(
        cli_ops::COPY,
        "cli_copy",
        "cli_policy",
        "Copy closure",
        "Copy a closure to selected hosts.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::EVAL,
        "cli_eval",
        "cli_policy",
        "Eval",
        "Evaluate a flake expression.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::INFO,
        "cli_info",
        "cli_policy",
        "Info",
        "Show host information.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::REBOOT,
        "cli_reboot",
        "cli_policy",
        "Reboot",
        "Reboot selected hosts.",
        CapabilityGroup::Cli,
        Effect::Destructive
    ),
    cli_operation!(
        cli_ops::SECRETS_CHECK,
        "cli_secret",
        "cli_policy",
        "Check secrets",
        "Verify secret backend configuration.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::SECRETS_REKEY,
        "cli_secret",
        "cli_policy",
        "Rekey secrets",
        "Rekey secrets through configured backends.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::PROVIDER_LIST,
        "cli_provider",
        "cli_policy",
        "List providers",
        "List provider manifests.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::PROVIDER_INSPECT,
        "cli_provider",
        "cli_policy",
        "Inspect provider",
        "Print a provider handshake.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::PROVIDER_SCHEMA,
        "cli_provider",
        "cli_policy",
        "Provider schema",
        "Print a provider settings schema.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::PROVIDER_TEST,
        "cli_provider",
        "cli_policy",
        "Test provider",
        "Run provider protocol conformance checks.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::INTEGRATION_ADOPT,
        "cli_integration",
        "cli_policy",
        "Adopt integration resources",
        "Adopt existing integration resources into fleet ownership.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::CONFIG,
        "cli_config",
        "cli_policy",
        "Config",
        "Show effective operational configuration.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::STORE_OPTIMIZE,
        "cli_store",
        "cli_policy",
        "Optimize store",
        "Optimize and deduplicate the Nix store.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::STORE_PUSH,
        "cli_store",
        "cli_policy",
        "Push store cache",
        "Push closures to a remote binary cache.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::GRAPH,
        "cli_graph",
        "cli_policy",
        "Graph",
        "Render the fleet dependency graph.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::EXPORT,
        "cli_export",
        "cli_policy",
        "Export",
        "Export fleet inventory.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::INIT,
        "cli_init",
        "cli_policy",
        "Init",
        "Scaffold a new nod flake.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::ISO,
        "cli_iso",
        "cli_policy",
        "ISO",
        "Build an installation image.",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::WATCH,
        "cli_watch",
        "cli_policy",
        "Watch",
        "Watch flake evaluation output.",
        CapabilityGroup::Cli,
        Effect::ReadOnly
    ),
    cli_operation!(
        cli_ops::AUTHORITY_KEYGEN,
        "cli_authority_keygen",
        "cli_policy",
        "Authority keygen",
        "Create a local customer authorization key pair (CLI-only).",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::AUTHORITY_SIGN,
        "cli_authority_sign",
        "cli_policy",
        "Authority sign",
        "Sign a verified builder statement into a release authorization (CLI-only).",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
    cli_operation!(
        cli_ops::AUTHORITY_STATEMENT_SIGN,
        "cli_authority_statement_sign",
        "cli_policy",
        "Authority statement sign",
        "Sign a local builder release statement draft (CLI-only test/operator helper).",
        CapabilityGroup::Cli,
        Effect::StateChanging
    ),
];

/// All CLI-only/control operation metadata in table order.
pub fn cli_operations() -> &'static [CliOperationSpec] {
    CLI_OPERATIONS
}

/// Looks up CLI operation metadata by envelope operation id.
pub fn cli_operation(operation: &str) -> Option<&'static CliOperationSpec> {
    CLI_OPERATIONS
        .iter()
        .find(|entry| entry.operation == operation)
}

/// Looks up CLI operation metadata by policy capability id (first match).
pub fn cli_operation_by_capability(capability: &str) -> Option<&'static CliOperationSpec> {
    CLI_OPERATIONS
        .iter()
        .find(|entry| entry.capability == capability)
}

/// Builds the descriptor for one operation.
pub fn descriptor(id: CapabilityId) -> CapabilityDescriptor {
    spec(id).descriptor()
}

/// Builds descriptors for every operation in catalog order.
pub fn descriptors() -> Vec<CapabilityDescriptor> {
    catalog().iter().map(CapabilitySpec::descriptor).collect()
}

/// Whether a capability is enabled by the supplied feature set.
pub fn spec_enabled(spec: &CapabilitySpec, features: &crate::config_layer::FeatureSet) -> bool {
    spec.feature
        .map(|feature| features.enabled(feature))
        .unwrap_or(true)
}

/// Specifications advertised for the supplied feature set (deterministic
/// catalog order).
pub fn enabled_specs(features: &crate::config_layer::FeatureSet) -> Vec<&'static CapabilitySpec> {
    catalog()
        .iter()
        .filter(|spec| spec_enabled(spec, features))
        .collect()
}

/// Descriptors advertised for the supplied feature set.
pub fn enabled_descriptors(
    features: &crate::config_layer::FeatureSet,
) -> Vec<CapabilityDescriptor> {
    enabled_specs(features)
        .into_iter()
        .map(CapabilitySpec::descriptor)
        .collect()
}

/// Validates a target scope against a catalog scope requirement.
pub fn validate_scope(requirement: ScopeRequirement, scope: &TargetScope) -> Result<(), ApiError> {
    match requirement {
        ScopeRequirement::None | ScopeRequirement::Optional => Ok(()),
        ScopeRequirement::Required => {
            if scope.is_empty() {
                Err(ApiError::scope_required(
                    "a target scope is required (target, tag, role or all)",
                ))
            } else {
                Ok(())
            }
        }
        ScopeRequirement::SingleHost => {
            if scope.is_single_host() {
                Ok(())
            } else {
                Err(ApiError::scope_required(
                    "exactly one concrete host is required (no glob or filters)",
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn catalog_has_unique_ids_in_deterministic_order() {
        let entries = catalog();
        assert_eq!(entries.len(), 78);
        let ids: Vec<CapabilityId> = entries.iter().map(|entry| entry.id).collect();
        assert_eq!(
            ids,
            catalog().iter().map(|entry| entry.id).collect::<Vec<_>>()
        );
        let unique: HashSet<CapabilityId> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 78);

        let first = serde_json::to_string(&descriptors()).unwrap();
        let second = serde_json::to_string(&descriptors()).unwrap();
        assert_eq!(first, second);

        let default_features = crate::config_layer::FeatureSet::none();
        assert_eq!(enabled_specs(&default_features).len(), 69);
        assert_eq!(enabled_descriptors(&default_features).len(), 69);
        let enabled_features = crate::config_layer::FeatureSet::with_config_layer();
        assert_eq!(enabled_specs(&enabled_features).len(), 78);
        assert_eq!(enabled_descriptors(&enabled_features).len(), 78);
        assert!(!spec(CapabilityId::ConfigInit).mcp_exposed);
        assert!(!spec(CapabilityId::ConfigCommit).mcp_exposed);
        assert!(!spec(CapabilityId::ConfigFreeze).mcp_exposed);
        assert!(spec(CapabilityId::ConfigExport).mcp_exposed);
        assert_eq!(Effect::ReadOnly, spec(CapabilityId::ConfigExport).effect);
        assert_eq!(Effect::StateChanging, spec(CapabilityId::ConfigInit).effect);
        assert_eq!(
            Effect::StateChanging,
            spec(CapabilityId::ConfigCommit).effect
        );
        assert_eq!(
            Effect::StateChanging,
            spec(CapabilityId::ConfigFreeze).effect
        );
        assert!(!spec(CapabilityId::ConfigGate).mcp_exposed);
        assert_eq!(Effect::StateChanging, spec(CapabilityId::ConfigGate).effect);
        assert_eq!(
            spec(CapabilityId::ConfigGate).feature,
            Some(crate::config_layer::CONFIG_LAYER_FEATURE)
        );
        assert_eq!(
            spec(CapabilityId::ConfigGate).approval,
            ApprovalTargetPolicy::unsupported()
        );
        assert_eq!(
            spec(CapabilityId::ConfigCheck).feature,
            Some(crate::config_layer::CONFIG_LAYER_FEATURE)
        );
        assert_eq!(
            CapabilityGroup::Config,
            spec(CapabilityId::ConfigCheck).group
        );
        assert_eq!(Effect::ReadOnly, spec(CapabilityId::ConfigCheck).effect);
        assert_eq!(Effect::ReadOnly, spec(CapabilityId::ConfigExplain).effect);
        assert_eq!(
            ScopeRequirement::None,
            spec(CapabilityId::ConfigCheck).scope
        );
        assert_eq!(
            Idempotency::Pure,
            spec(CapabilityId::ConfigCheck).idempotency
        );
        assert!(spec(CapabilityId::ConfigCheck).open_world);
        assert!(spec(CapabilityId::ConfigCheck).long_running);
        assert!(!spec(CapabilityId::ConfigCheck).streaming_events);
        assert!(spec(CapabilityId::ConfigCheck).mcp_exposed);
        assert_eq!(
            spec(CapabilityId::ConfigPropose).feature,
            Some(crate::config_layer::CONFIG_LAYER_FEATURE)
        );
        assert_eq!(
            CapabilityGroup::Config,
            spec(CapabilityId::ConfigPropose).group
        );
        assert_eq!(
            Effect::StateChanging,
            spec(CapabilityId::ConfigPropose).effect
        );
        assert_eq!(
            ScopeRequirement::None,
            spec(CapabilityId::ConfigPropose).scope
        );
        assert_eq!(
            Idempotency::Idempotent,
            spec(CapabilityId::ConfigPropose).idempotency
        );
        assert!(spec(CapabilityId::ConfigPropose).open_world);
        assert!(spec(CapabilityId::ConfigPropose).long_running);
        assert!(!spec(CapabilityId::ConfigPropose).streaming_events);
        assert!(!spec(CapabilityId::ConfigPropose).mcp_exposed);
    }

    #[test]
    fn ids_are_valid_mcp_tool_names() {
        for entry in catalog() {
            let id = entry.id.as_str();
            assert!(
                !id.is_empty()
                    && id.len() <= 64
                    && id
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                "invalid tool name: {id}"
            );
            assert_eq!(entry.id.to_string(), id);
            assert_eq!(id.parse::<CapabilityId>().unwrap(), entry.id);
        }
    }

    #[test]
    fn mcp_exposure_matches_the_design() {
        for entry in catalog() {
            assert_eq!(
                entry.mcp_exposed,
                entry.id != CapabilityId::CapabilitiesList
                    && entry.id != CapabilityId::EnrollmentTokenIssue
                    && entry.id != CapabilityId::ConfigPropose
                    && entry.id != CapabilityId::ConfigInit
                    && entry.id != CapabilityId::ConfigCommit
                    && entry.id != CapabilityId::ConfigFreeze
                    && entry.id != CapabilityId::ConfigGate
                    && entry.id != CapabilityId::ConfigHandover,
                "unexpected mcp_exposed for {}",
                entry.id
            );
        }
        assert_eq!(
            catalog().iter().filter(|entry| entry.mcp_exposed).count(),
            70
        );
        assert_eq!(
            enabled_specs(&crate::config_layer::FeatureSet::none())
                .into_iter()
                .filter(|entry| entry.mcp_exposed)
                .count(),
            67
        );
        assert_eq!(
            enabled_specs(&crate::config_layer::FeatureSet::with_config_layer())
                .into_iter()
                .filter(|entry| entry.mcp_exposed)
                .count(),
            70
        );
        assert!(!spec(CapabilityId::EnrollmentTokenIssue).mcp_exposed);
        for id in [
            CapabilityId::EnrollmentStatus,
            CapabilityId::EnrollmentTokens,
            CapabilityId::EnrollmentDevices,
            CapabilityId::EnrollmentTokenRevoke,
            CapabilityId::EnrollmentDeviceAccept,
            CapabilityId::EnrollmentDeviceReject,
        ] {
            assert!(spec(id).mcp_exposed, "{id} must be MCP-exposed");
        }
    }

    #[test]
    fn mutating_fleet_operations_require_explicit_scope_or_single_host() {
        for entry in catalog() {
            if entry.effect != Effect::ReadOnly
                && matches!(
                    entry.group,
                    CapabilityGroup::Fleet | CapabilityGroup::Deploy | CapabilityGroup::Sync
                )
            {
                assert!(
                    matches!(
                        entry.scope,
                        ScopeRequirement::Required | ScopeRequirement::SingleHost
                    ),
                    "{} must require explicit scope or a single host",
                    entry.id
                );
            }
        }
        assert_eq!(
            spec(CapabilityId::DeployApply).scope,
            ScopeRequirement::Required
        );
        assert_eq!(
            spec(CapabilityId::SyncApply).scope,
            ScopeRequirement::Required
        );
        assert_eq!(
            spec(CapabilityId::RollbackApply).scope,
            ScopeRequirement::SingleHost
        );
    }

    #[test]
    fn open_world_matches_the_design() {
        let closed: HashSet<CapabilityId> = [
            CapabilityId::CapabilitiesList,
            CapabilityId::IntegrationCheck,
            CapabilityId::AuditList,
            CapabilityId::ApprovalRequest,
            CapabilityId::CoordinatorStatus,
            CapabilityId::CoordinatorNodes,
            CapabilityId::CoordinatorQueue,
            CapabilityId::CoordinatorLeases,
            CapabilityId::CacheStatus,
            CapabilityId::CacheVerify,
            CapabilityId::CacheGc,
            CapabilityId::CachePin,
            CapabilityId::CacheUnpin,
            CapabilityId::CacheExport,
            CapabilityId::CacheDelete,
            CapabilityId::CacheRebuildIndex,
            CapabilityId::CachePeers,
            CapabilityId::CacheKeys,
            CapabilityId::CacheKeyRotate,
            CapabilityId::CacheKeyRetire,
            CapabilityId::CacheKeyRevoke,
            CapabilityId::CacheScrub,
            CapabilityId::CacheRepair,
            CapabilityId::PullStatus,
            CapabilityId::ReleaseAuthorizationStatus,
            CapabilityId::ReleaseAuthorizationVerify,
            CapabilityId::BuildStatus,
            CapabilityId::BuildBuilders,
            CapabilityId::BuildQueue,
            CapabilityId::BuildLeases,
            CapabilityId::EnrollmentStatus,
            CapabilityId::EnrollmentTokens,
            CapabilityId::EnrollmentDevices,
            CapabilityId::EnrollmentTokenIssue,
            CapabilityId::EnrollmentTokenRevoke,
            CapabilityId::EnrollmentDeviceAccept,
            CapabilityId::EnrollmentDeviceReject,
        ]
        .into_iter()
        .collect();
        for entry in catalog() {
            assert_eq!(
                entry.open_world,
                !closed.contains(&entry.id),
                "unexpected open_world for {}",
                entry.id
            );
        }
        assert!(spec(CapabilityId::SyncStatus).open_world);
    }

    #[test]
    fn streaming_events_cover_long_running_operations() {
        let streaming: HashSet<CapabilityId> = catalog()
            .iter()
            .filter(|entry| entry.streaming_events)
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            streaming,
            [
                CapabilityId::FleetPlan,
                CapabilityId::FleetDiff,
                CapabilityId::FleetDrift,
                CapabilityId::DeployApply,
                CapabilityId::RollbackApply,
                CapabilityId::SyncPlan,
                CapabilityId::SyncApply,
                CapabilityId::SyncRollback,
                CapabilityId::IntegrationPlan,
                CapabilityId::IntegrationApply,
                CapabilityId::StorePull,
                CapabilityId::StoreServe,
                CapabilityId::CachePush,
                CapabilityId::CacheVerify,
                CapabilityId::CacheGc,
                CapabilityId::CacheFetch,
                CapabilityId::CachePrefetch,
                CapabilityId::BuildPlan,
            ]
            .into_iter()
            .collect()
        );
        assert!(!spec(CapabilityId::DaemonEvents).streaming_events);
        assert!(!spec(CapabilityId::FleetStatus).streaming_events);
        assert!(!spec(CapabilityId::IntegrationStatus).streaming_events);
    }

    #[test]
    fn annotations_derive_from_effect_idempotency_and_open_world() {
        let deploy = spec(CapabilityId::DeployApply);
        let annotations = deploy.annotations();
        assert!(!annotations.read_only_hint);
        assert!(annotations.destructive_hint);
        assert!(!annotations.idempotent_hint);
        assert!(annotations.open_world_hint);

        let status = spec(CapabilityId::FleetStatus).annotations();
        assert!(status.read_only_hint);
        assert!(!status.destructive_hint);
        assert!(status.idempotent_hint);
        assert!(status.open_world_hint);

        let audit = spec(CapabilityId::AuditList).annotations();
        assert!(audit.read_only_hint);
        assert!(!audit.open_world_hint);
    }

    #[test]
    fn scope_validation_helpers_enforce_required_and_single_host() {
        let empty = TargetScope::default();
        assert!(validate_scope(ScopeRequirement::Optional, &empty).is_ok());
        assert!(validate_scope(ScopeRequirement::Required, &empty).is_err());
        let all = TargetScope {
            all: true,
            ..Default::default()
        };
        assert!(validate_scope(ScopeRequirement::Required, &all).is_ok());
        assert!(validate_scope(ScopeRequirement::SingleHost, &all).is_err());
        let one = TargetScope::from_host("atlas");
        assert!(validate_scope(ScopeRequirement::SingleHost, &one).is_ok());
        let glob = TargetScope::from_host("web-*");
        assert!(validate_scope(ScopeRequirement::SingleHost, &glob).is_err());
    }

    #[test]
    fn cli_operation_registry_is_complete_unique_and_resolvable() {
        let mut operations = HashSet::new();
        for entry in cli_operations() {
            assert!(
                operations.insert(entry.operation),
                "duplicate {}",
                entry.operation
            );
            assert!(!entry.capability.is_empty());
            assert!(!entry.mechanism.is_empty());
            assert_eq!(
                cli_operation(entry.operation).map(|found| found.operation),
                Some(entry.operation)
            );
            assert_eq!(
                cli_operation_by_capability(entry.capability).map(|found| found.capability),
                Some(entry.capability)
            );
            if entry.mechanism == "cli_policy" {
                assert!(entry.capability.starts_with("cli_"), "{}", entry.capability);
            }
        }
        for operation in [
            cli_ops::APPROVE,
            cli_ops::APPROVALS,
            cli_ops::AGENT_ADD,
            cli_ops::AGENT_LIST,
            cli_ops::AGENT_REVOKE,
            cli_ops::AGENT_ROTATE,
            cli_ops::MCP,
            cli_ops::AUDIT_VERIFY,
            cli_ops::DAEMON,
            cli_ops::BUILD,
            cli_ops::CHECK,
            cli_ops::EXEC,
            cli_ops::DASHBOARD,
            cli_ops::INPUTS,
            cli_ops::METADATA,
            cli_ops::UPDATE,
            cli_ops::GENERATIONS,
            cli_ops::GC,
            cli_ops::COPY,
            cli_ops::EVAL,
            cli_ops::INFO,
            cli_ops::REBOOT,
            cli_ops::SECRETS_CHECK,
            cli_ops::SECRETS_REKEY,
            cli_ops::PROVIDER_LIST,
            cli_ops::PROVIDER_INSPECT,
            cli_ops::PROVIDER_SCHEMA,
            cli_ops::PROVIDER_TEST,
            cli_ops::INTEGRATION_ADOPT,
            cli_ops::CONFIG,
            cli_ops::STORE_OPTIMIZE,
            cli_ops::STORE_PUSH,
            cli_ops::GRAPH,
            cli_ops::EXPORT,
            cli_ops::INIT,
            cli_ops::ISO,
            cli_ops::WATCH,
            cli_ops::AUTHORITY_KEYGEN,
            cli_ops::AUTHORITY_SIGN,
            cli_ops::AUTHORITY_STATEMENT_SIGN,
        ] {
            assert!(cli_operation(operation).is_some(), "missing {operation}");
        }
    }

    #[test]
    fn open_operation_ids_use_optional_approval_policy() {
        assert_eq!(
            approval_policy_for("plugin.custom_action"),
            ApprovalTargetPolicy::open()
        );
        assert_eq!(
            approval_policy_for("config_commit"),
            ApprovalTargetPolicy::plan_required()
        );
        assert_eq!(
            approval_policy_for("deploy_apply"),
            ApprovalTargetPolicy::plan_required()
        );
        assert_eq!(
            approval_policy_for("rollback_apply"),
            ApprovalTargetPolicy::plan_forbidden()
        );
        assert_eq!(
            approval_policy_for("fleet_status"),
            ApprovalTargetPolicy::unsupported()
        );
    }

    #[test]
    fn every_schema_is_valid_2020_12_with_resolving_refs() {
        for entry in catalog() {
            let descriptor = entry.descriptor();
            for (label, schema) in [
                ("input", &descriptor.input_schema),
                ("output", &descriptor.output_schema),
            ] {
                assert_eq!(
                    schema.get("$schema").and_then(Value::as_str),
                    Some("https://json-schema.org/draft/2020-12/schema"),
                    "{} {label} schema must declare 2020-12",
                    entry.id
                );
                let defs = schema
                    .get("$defs")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                validate_refs(schema, &defs, &entry.id, label);
            }
        }
    }

    fn validate_refs(
        value: &Value,
        defs: &serde_json::Map<String, Value>,
        id: &CapabilityId,
        label: &str,
    ) {
        match value {
            Value::Object(map) => {
                if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                    if let Some(name) = reference.strip_prefix("#/$defs/") {
                        assert!(
                            defs.contains_key(name),
                            "{id} {label} schema has dangling ref {reference}"
                        );
                    }
                }
                for child in map.values() {
                    validate_refs(child, defs, id, label);
                }
            }
            Value::Array(items) => {
                for child in items {
                    validate_refs(child, defs, id, label);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn every_operation_maps_to_registered_node_capabilities() {
        let registry = nod_domain::capability::NodeCapabilitySet::builtin();
        for entry in catalog() {
            assert!(
                !entry.required_node_capabilities.is_empty(),
                "{} must map to at least one node capability",
                entry.id
            );
            let descriptor = entry.descriptor();
            assert_eq!(
                descriptor.required_node_capabilities.len(),
                entry.required_node_capabilities.len()
            );
            for id in &descriptor.required_node_capabilities {
                assert!(
                    registry.contains(id),
                    "{} requires unknown node capability {id}",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn node_capability_mapping_covers_the_fleet_operations() {
        let required = |id| {
            descriptor(id)
                .required_node_capabilities
                .into_iter()
                .map(|cap| cap.as_str().to_string())
                .collect::<Vec<_>>()
        };
        assert!(required(CapabilityId::FleetPlan).contains(&"exec.eval".to_string()));
        assert!(required(CapabilityId::DeployApply).contains(&"exec.activate".to_string()));
        assert!(required(CapabilityId::IntegrationApply).contains(&"provider.run".to_string()));
        assert!(required(CapabilityId::AuditList).contains(&"sign.audit".to_string()));
        assert!(required(CapabilityId::ApprovalRequest).contains(&"approvals.mediate".to_string()));
        assert!(required(CapabilityId::StorePull).contains(&"store.pull".to_string()));
        assert!(required(CapabilityId::StoreServe).contains(&"store.serve".to_string()));
        assert!(required(CapabilityId::CacheServe).contains(&"cache.serve".to_string()));
    }

    #[test]
    fn capabilities_descriptor_has_expected_metadata_and_schemas() {
        let fleet_status = descriptor(CapabilityId::FleetStatus);
        assert_eq!(fleet_status.id.as_str(), "fleet_status");
        assert_eq!(fleet_status.group, CapabilityGroup::Fleet);
        assert_eq!(fleet_status.effect, Effect::ReadOnly);
        assert_eq!(fleet_status.scope, ScopeRequirement::Optional);
        assert_eq!(fleet_status.idempotency, Idempotency::Pure);
        assert!(fleet_status.input_schema.is_object());
        assert!(fleet_status.output_schema.is_object());
        let json = serde_json::to_string(&fleet_status).unwrap();
        assert!(json.contains("\"read_only_hint\":true"));

        let ownership = descriptor(CapabilityId::DaemonOwnership);
        assert_eq!(ownership.id.as_str(), "daemon_ownership");
        assert_eq!(ownership.group, CapabilityGroup::Daemon);
        assert_eq!(ownership.effect, Effect::ReadOnly);
        assert_eq!(ownership.scope, ScopeRequirement::None);
        assert_eq!(ownership.idempotency, Idempotency::Pure);
        assert!(ownership.open_world);
        assert!(ownership.mcp_exposed);
        assert!(!ownership.streaming_events);
    }
}
