//! The v1 capability catalog: the single source of truth for machine-facing
//! operations, their metadata, scope rules, annotations and JSON Schemas.

use std::fmt;
use std::str::FromStr;

use schemars::{schema_for, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::contract::{ApiError, Envelope};
use crate::operations::approval::ApprovalRequestInput;
use crate::operations::audit::{AuditListInput, AuditListOutput};
use crate::operations::capabilities::{CapabilitiesListInput, CapabilitiesListOutput};
use crate::operations::daemon::{
    DaemonDrainOutput, DaemonEventsInput, DaemonFleetStatusInput, DaemonFleetStatusOutput,
    DaemonMetricsOutput, DaemonOwnershipInput, DaemonOwnershipOutput, DaemonPauseOutput,
    DaemonReloadOutput, DaemonResumeOutput, DaemonStatusOutput, DaemonTriggerOutput,
};
use crate::operations::fleet::{
    DeployApplyInput, DeploymentOutput, FleetDiffInput, FleetDiffOutput, FleetDriftInput,
    FleetDriftOutput, FleetPlanInput, FleetPlanOutput, FleetStatusInput, FleetStatusOutput,
    RollbackApplyInput, RollbackOutput,
};
use crate::operations::inputs::{DaemonTarget, SyncRunInput, TargetScope};
use crate::operations::provider::{
    ProviderApplyInput, ProviderPlanInput, ProviderReconcileOutput, ProviderRollbackInput,
    ProviderRollbackOutput, ProviderStatusInput, ProviderStatusOutput,
};
use crate::operations::store::{
    CacheServeInput, CacheServeOutput, StorePullInput, StoreServeInput, StoreServeOutput,
};
use crate::operations::sync::SyncStatusInput;
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::event::EventsPage;
use nod_domain::ports::approval_store::ApprovalRequest;
use nod_domain::sync::{SyncReport, SyncStatus};

/// Stable identifier of one catalog operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityId {
    CapabilitiesList,
    FleetStatus,
    FleetPlan,
    FleetDiff,
    FleetDrift,
    DeployApply,
    RollbackApply,
    SyncStatus,
    SyncPlan,
    SyncApply,
    DaemonStatus,
    DaemonMetrics,
    DaemonFleetStatus,
    DaemonOwnership,
    DaemonEvents,
    DaemonTrigger,
    DaemonPause,
    DaemonResume,
    DaemonReload,
    DaemonDrain,
    ProviderStatus,
    ProviderPlan,
    ProviderApply,
    ProviderRollback,
    AuditList,
    ApprovalRequest,
    StorePull,
    StoreServe,
    CacheServe,
}

impl CapabilityId {
    /// Every capability in catalog order.
    pub const ALL: [CapabilityId; 29] = [
        CapabilityId::CapabilitiesList,
        CapabilityId::FleetStatus,
        CapabilityId::FleetPlan,
        CapabilityId::FleetDiff,
        CapabilityId::FleetDrift,
        CapabilityId::DeployApply,
        CapabilityId::RollbackApply,
        CapabilityId::SyncStatus,
        CapabilityId::SyncPlan,
        CapabilityId::SyncApply,
        CapabilityId::DaemonStatus,
        CapabilityId::DaemonMetrics,
        CapabilityId::DaemonFleetStatus,
        CapabilityId::DaemonOwnership,
        CapabilityId::DaemonEvents,
        CapabilityId::DaemonTrigger,
        CapabilityId::DaemonPause,
        CapabilityId::DaemonResume,
        CapabilityId::DaemonReload,
        CapabilityId::DaemonDrain,
        CapabilityId::ProviderStatus,
        CapabilityId::ProviderPlan,
        CapabilityId::ProviderApply,
        CapabilityId::ProviderRollback,
        CapabilityId::AuditList,
        CapabilityId::ApprovalRequest,
        CapabilityId::StorePull,
        CapabilityId::StoreServe,
        CapabilityId::CacheServe,
    ];

    /// The stable operation id / MCP tool name.
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityId::CapabilitiesList => "capabilities_list",
            CapabilityId::FleetStatus => "fleet_status",
            CapabilityId::FleetPlan => "fleet_plan",
            CapabilityId::FleetDiff => "fleet_diff",
            CapabilityId::FleetDrift => "fleet_drift",
            CapabilityId::DeployApply => "deploy_apply",
            CapabilityId::RollbackApply => "rollback_apply",
            CapabilityId::SyncStatus => "sync_status",
            CapabilityId::SyncPlan => "sync_plan",
            CapabilityId::SyncApply => "sync_apply",
            CapabilityId::DaemonStatus => "daemon_status",
            CapabilityId::DaemonMetrics => "daemon_metrics",
            CapabilityId::DaemonFleetStatus => "daemon_fleet_status",
            CapabilityId::DaemonOwnership => "daemon_ownership",
            CapabilityId::DaemonEvents => "daemon_events",
            CapabilityId::DaemonTrigger => "daemon_trigger",
            CapabilityId::DaemonPause => "daemon_pause",
            CapabilityId::DaemonResume => "daemon_resume",
            CapabilityId::DaemonReload => "daemon_reload",
            CapabilityId::DaemonDrain => "daemon_drain",
            CapabilityId::ProviderStatus => "provider_status",
            CapabilityId::ProviderPlan => "provider_plan",
            CapabilityId::ProviderApply => "provider_apply",
            CapabilityId::ProviderRollback => "provider_rollback",
            CapabilityId::AuditList => "audit_list",
            CapabilityId::ApprovalRequest => "approval_request",
            CapabilityId::StorePull => "store_pull",
            CapabilityId::StoreServe => "store_serve",
            CapabilityId::CacheServe => "cache_serve",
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
        CapabilityId::ALL
            .into_iter()
            .find(|id| id.as_str() == value)
            .ok_or_else(|| NodError::config(format!("unknown capability '{value}'")))
    }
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
    Provider,
    Audit,
    Approval,
    Store,
    Cache,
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

static CATALOG: [CapabilitySpec; 29] = [
    CapabilitySpec {
        id: CapabilityId::CapabilitiesList,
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
        input_schema: || schema_of::<CapabilitiesListInput>(),
        output_schema: || envelope_schema::<CapabilitiesListOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::FleetStatus,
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
        input_schema: || schema_of::<FleetStatusInput>(),
        output_schema: || envelope_schema::<FleetStatusOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::FleetPlan,
        title: "Fleet plan",
        description:
            "Build toplevel closures and preview a deployment without activating any host.",
        group: CapabilityGroup::Fleet,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::Required,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["exec.eval", "exec.build"],
        input_schema: || schema_of::<FleetPlanInput>(),
        output_schema: || envelope_schema::<FleetPlanOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::FleetDiff,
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
        input_schema: || schema_of::<FleetDiffInput>(),
        output_schema: || envelope_schema::<FleetDiffOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::FleetDrift,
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
        input_schema: || schema_of::<FleetDriftInput>(),
        output_schema: || envelope_schema::<FleetDriftOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DeployApply,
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
        input_schema: || schema_of::<DeployApplyInput>(),
        output_schema: || envelope_schema::<DeploymentOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::RollbackApply,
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
        input_schema: || schema_of::<RollbackApplyInput>(),
        output_schema: || envelope_schema::<RollbackOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::SyncStatus,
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
        input_schema: || schema_of::<SyncStatusInput>(),
        output_schema: || envelope_schema::<SyncStatus>(),
    },
    CapabilitySpec {
        id: CapabilityId::SyncPlan,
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
        input_schema: || schema_of::<SyncRunInput>(),
        output_schema: || envelope_schema::<SyncReport>(),
    },
    CapabilitySpec {
        id: CapabilityId::SyncApply,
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
        input_schema: || schema_of::<SyncRunInput>(),
        output_schema: || envelope_schema::<SyncReport>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonStatus,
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
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonStatusOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonMetrics,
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
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonMetricsOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonFleetStatus,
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
        input_schema: || schema_of::<DaemonFleetStatusInput>(),
        output_schema: || envelope_schema::<DaemonFleetStatusOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonOwnership,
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
        input_schema: || schema_of::<DaemonOwnershipInput>(),
        output_schema: || envelope_schema::<DaemonOwnershipOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonEvents,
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
        input_schema: || schema_of::<DaemonEventsInput>(),
        output_schema: || envelope_schema::<EventsPage>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonTrigger,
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
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonTriggerOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonPause,
        title: "Daemon pause",
        description: "Pause new sweeps and provider runs.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonPauseOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonResume,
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
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonResumeOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonReload,
        title: "Daemon reload",
        description: "Reload the daemon's providers and fleet declaration.",
        group: CapabilityGroup::Daemon,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["coordinate.sync"],
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonReloadOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::DaemonDrain,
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
        input_schema: || schema_of::<DaemonTarget>(),
        output_schema: || envelope_schema::<DaemonDrainOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::ProviderStatus,
        title: "Provider status",
        description: "Summarise every declared provider without applying changes.",
        group: CapabilityGroup::Provider,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: false,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        input_schema: || schema_of::<ProviderStatusInput>(),
        output_schema: || envelope_schema::<ProviderStatusOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::ProviderPlan,
        title: "Provider plan",
        description: "Observe and plan one declared provider without applying changes.",
        group: CapabilityGroup::Provider,
        effect: Effect::ReadOnly,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Pure,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        input_schema: || schema_of::<ProviderPlanInput>(),
        output_schema: || envelope_schema::<ProviderReconcileOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::ProviderApply,
        title: "Provider apply",
        description: "Converge one declared provider to its declared desired state.",
        group: CapabilityGroup::Provider,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        input_schema: || schema_of::<ProviderApplyInput>(),
        output_schema: || envelope_schema::<ProviderReconcileOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::ProviderRollback,
        title: "Provider rollback",
        description: "Undo the last recorded plan for one declared provider.",
        group: CapabilityGroup::Provider,
        effect: Effect::Destructive,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::NonIdempotent,
        open_world: true,
        long_running: true,
        streaming_events: false,
        mcp_exposed: true,
        required_node_capabilities: &["provider.run"],
        input_schema: || schema_of::<ProviderRollbackInput>(),
        output_schema: || envelope_schema::<ProviderRollbackOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::AuditList,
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
        input_schema: || schema_of::<AuditListInput>(),
        output_schema: || envelope_schema::<AuditListOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::ApprovalRequest,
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
        input_schema: || schema_of::<ApprovalRequestInput>(),
        output_schema: || envelope_schema::<ApprovalRequest>(),
    },
    CapabilitySpec {
        id: CapabilityId::StorePull,
        title: "Pull store artifact",
        description:
            "Pull a content-addressed artifact or Nix store closure over Iroh blobs, verify hashes, signatures and closure completeness, and import it into the local Nix store.",
        group: CapabilityGroup::Store,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["store.pull"],
        input_schema: || schema_of::<StorePullInput>(),
        output_schema: || envelope_schema::<nod_domain::artifact::ArtifactPullReport>(),
    },
    CapabilitySpec {
        id: CapabilityId::StoreServe,
        title: "Serve store artifact",
        description:
            "Export explicit Nix store closures into the content-addressed cache and allow trusted peers to fetch them over Iroh blobs.",
        group: CapabilityGroup::Store,
        effect: Effect::StateChanging,
        scope: ScopeRequirement::None,
        idempotency: Idempotency::Idempotent,
        open_world: true,
        long_running: true,
        streaming_events: true,
        mcp_exposed: true,
        required_node_capabilities: &["store.serve"],
        input_schema: || schema_of::<StoreServeInput>(),
        output_schema: || envelope_schema::<StoreServeOutput>(),
    },
    CapabilitySpec {
        id: CapabilityId::CacheServe,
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
        input_schema: || schema_of::<CacheServeInput>(),
        output_schema: || envelope_schema::<CacheServeOutput>(),
    },
];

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

/// Builds the descriptor for one operation.
pub fn descriptor(id: CapabilityId) -> CapabilityDescriptor {
    spec(id).descriptor()
}

/// Builds descriptors for every operation in catalog order.
pub fn descriptors() -> Vec<CapabilityDescriptor> {
    catalog().iter().map(CapabilitySpec::descriptor).collect()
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
        assert_eq!(entries.len(), 29);
        let ids: Vec<CapabilityId> = entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, CapabilityId::ALL.to_vec());
        let unique: HashSet<CapabilityId> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 29);

        let first = serde_json::to_string(&descriptors()).unwrap();
        let second = serde_json::to_string(&descriptors()).unwrap();
        assert_eq!(first, second);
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
                entry.id != CapabilityId::CapabilitiesList,
                "unexpected mcp_exposed for {}",
                entry.id
            );
        }
        assert_eq!(
            catalog().iter().filter(|entry| entry.mcp_exposed).count(),
            28
        );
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
            CapabilityId::AuditList,
            CapabilityId::ApprovalRequest,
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
                CapabilityId::ProviderPlan,
                CapabilityId::ProviderApply,
                CapabilityId::StorePull,
                CapabilityId::StoreServe,
            ]
            .into_iter()
            .collect()
        );
        assert!(!spec(CapabilityId::DaemonEvents).streaming_events);
        assert!(!spec(CapabilityId::FleetStatus).streaming_events);
        assert!(!spec(CapabilityId::ProviderStatus).streaming_events);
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
        assert!(required(CapabilityId::ProviderApply).contains(&"provider.run".to_string()));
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
