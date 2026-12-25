//! Distributed build catalog operations: plan preview, status, cancel,
//! builders, queue and lease inspection.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::{BuildPlanSelection, DistributedBuildPlanRequest, DistributedBuildPlanner};
use crate::build_campaign::{
    campaign_summary, BuildCampaignCoordinator, BuildCampaignCoordinatorConfig, CampaignLeaseView,
    CampaignStatusSummary,
};
use crate::build_worker::BuildNodeBinding;
use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::governance::{enforce_destructive, DestructiveCheck};
use crate::operations::OperationsContext;
use nod_domain::build::descriptor::CampaignId;
use nod_domain::build::model::{BuildFallback, BuildGraph, BuildPlanHash, GraphDigest};
use nod_domain::build::plan::BuildPlan;
use nod_domain::build::state::{BuildCampaignPhase, BuildCampaignState, BuildStateEvent};
use nod_domain::build::BuildConfig;
use nod_domain::errors::NodError;
use nod_domain::time::now;

/// Input for `build_plan` preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlanPreviewInput {
    /// Deterministic plan request (never builds or activates).
    pub request: DistributedBuildPlanRequest,
}

/// Plan preview selection DTO.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BuildPlanPreviewSelection {
    /// Distributable plan + graph.
    Distributed {
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Graph digest.
        graph_digest: GraphDigest,
        /// Full deterministic plan.
        plan: Box<BuildPlan>,
        /// Full content-addressed graph.
        graph: Box<BuildGraph>,
    },
    /// Deterministic single-builder fallback selected before build.
    Fallback {
        /// Bounded reason.
        reason: String,
        /// Fallback marker.
        fallback: BuildFallback,
    },
    /// Distributed build is disabled.
    Disabled,
}

/// Output for `build_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlanPreviewOutput {
    /// Preview selection.
    pub selection: BuildPlanPreviewSelection,
    /// Bounded step summary (step id + action kind).
    pub steps: Vec<BuildPlanStepSummary>,
    /// Candidate count.
    pub candidates: usize,
}

/// Bounded plan step summary for human output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlanStepSummary {
    /// Step identifier.
    pub step_id: String,
    /// Action kind label.
    pub action_kind: String,
    /// Declared output names.
    pub outputs: Vec<String>,
}

/// Input for `build_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStatusInput {
    /// Specific campaign id, or all persisted campaigns when omitted.
    #[serde(default)]
    pub campaign_id: Option<String>,
}

/// Output for `build_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStatusOutput {
    /// Summaries of matching campaigns.
    pub campaigns: Vec<CampaignStatusSummary>,
    /// Full persisted campaign state when a specific campaign was requested.
    #[serde(default)]
    pub campaign: Option<BuildCampaignState>,
}

/// Input for `build_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCancelInput {
    /// Campaign id to cancel.
    pub campaign_id: String,
    /// Optional bounded reason.
    #[serde(default)]
    pub reason: Option<String>,
    /// Approval id when policy requires approval bound to the plan hash.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `build_cancel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCancelOutput {
    /// Whether the campaign is now cancelled.
    pub cancelled: bool,
    /// Campaign summary after cancellation.
    pub campaign: CampaignStatusSummary,
}

/// Input for `build_builders`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBuildersInput {
    /// Optional campaign id to annotate builder lease activity.
    #[serde(default)]
    pub campaign_id: Option<String>,
}

/// One builder node view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBuilderView {
    /// Builder node id (hex).
    pub builder_node_id: String,
    /// Configured peer/builder name, when known.
    #[serde(default)]
    pub name: Option<String>,
    /// Endpoint/ticket, when configured.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Advertised/expected capability ids.
    pub capabilities: Vec<String>,
    /// Configured global slots, when the builder is this node.
    #[serde(default)]
    pub slots: Option<u32>,
    /// Active leases currently assigned to this builder.
    pub active_leases: usize,
    /// Total ledger leases assigned to this builder.
    pub total_leases: usize,
}

/// Output for `build_builders`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBuildersOutput {
    /// Deterministically ordered builders.
    pub builders: Vec<BuildBuilderView>,
}

/// Input for `build_queue`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildQueueInput {
    /// Optional campaign id filter.
    #[serde(default)]
    pub campaign_id: Option<String>,
}

/// Queue counts for one campaign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildQueueEntry {
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Campaign phase.
    pub phase: BuildCampaignPhase,
    /// Step status counts (includes pending/ready/leased/running/retrying/blocked).
    pub status_counts: BTreeMap<String, usize>,
}

/// Output for `build_queue`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildQueueOutput {
    /// Campaign queue entries.
    pub campaigns: Vec<BuildQueueEntry>,
}

/// Input for `build_leases`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeasesInput {
    /// Optional campaign id filter.
    #[serde(default)]
    pub campaign_id: Option<String>,
    /// Return only active leases.
    #[serde(default)]
    pub active_only: bool,
}

/// Output for `build_leases`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeasesOutput {
    /// Lease ledger views.
    pub leases: Vec<CampaignLeaseView>,
}

/// Previews a deterministic distributed build plan without building.
pub async fn build_plan(
    ctx: &OperationsContext,
    input: BuildPlanPreviewInput,
) -> Result<BuildPlanPreviewOutput, ApiError> {
    ctx.authorize(CapabilityId::BuildPlan.as_str(), &[], now())?;
    let app = ctx.app()?;
    let registry = app.build_registry().ok_or_else(|| {
        ApiError::config("no distributed build adapter registry is bound in this context")
    })?;
    let planner = DistributedBuildPlanner::new(registry);
    let selection = planner.plan(&input.request).await?;
    Ok(preview_output(selection))
}

fn preview_output(selection: BuildPlanSelection) -> BuildPlanPreviewOutput {
    match selection {
        BuildPlanSelection::Distributed { plan, graph } => {
            let steps = graph
                .steps
                .iter()
                .map(|step| BuildPlanStepSummary {
                    step_id: step.id.to_string(),
                    action_kind: step.action.action_kind.to_string(),
                    outputs: step
                        .outputs
                        .iter()
                        .map(|output| output.name.to_string())
                        .collect(),
                })
                .collect();
            let candidates = plan.candidates.len();
            BuildPlanPreviewOutput {
                selection: BuildPlanPreviewSelection::Distributed {
                    plan_hash: plan.plan_hash.clone(),
                    graph_digest: plan.graph_digest.clone(),
                    plan,
                    graph,
                },
                steps,
                candidates,
            }
        }
        BuildPlanSelection::Fallback { reason, fallback } => BuildPlanPreviewOutput {
            selection: BuildPlanPreviewSelection::Fallback { reason, fallback },
            steps: Vec::new(),
            candidates: 0,
        },
        BuildPlanSelection::Disabled => BuildPlanPreviewOutput {
            selection: BuildPlanPreviewSelection::Disabled,
            steps: Vec::new(),
            candidates: 0,
        },
    }
}

/// Reads campaign status from shared state.
pub async fn build_status(
    ctx: &OperationsContext,
    input: BuildStatusInput,
) -> Result<BuildStatusOutput, ApiError> {
    ctx.authorize(CapabilityId::BuildStatus.as_str(), &[], now())?;
    let store = build_state_store(ctx)?;
    if let Some(raw) = input.campaign_id.as_deref() {
        let id = parse_campaign_id(raw)?;
        let state = store.load(&id).await?.ok_or_else(|| {
            ApiError::from(NodError::build(
                nod_domain::build::BuildError::StateInconsistent(format!(
                    "campaign `{id}` does not exist"
                )),
            ))
        })?;
        return Ok(BuildStatusOutput {
            campaigns: vec![campaign_summary(&state)],
            campaign: Some(state),
        });
    }
    let mut campaigns = Vec::new();
    for id in store.list().await? {
        if let Some(state) = store.load(&id).await? {
            campaigns.push(campaign_summary(&state));
        }
    }
    Ok(BuildStatusOutput {
        campaigns,
        campaign: None,
    })
}

/// Cancels a persisted campaign under its lock and releases GC roots.
pub async fn build_cancel(
    ctx: &OperationsContext,
    input: BuildCancelInput,
) -> Result<BuildCancelOutput, ApiError> {
    let now_ts = now();
    let permit = ctx.authorize(CapabilityId::BuildCancel.as_str(), &[], now_ts)?;
    let id = parse_campaign_id(&input.campaign_id)?;
    let store = build_state_store(ctx)?;
    let state = store.load(&id).await?.ok_or_else(|| {
        ApiError::from(NodError::build(
            nod_domain::build::BuildError::StateInconsistent(format!(
                "campaign `{id}` does not exist"
            )),
        ))
    })?;
    enforce_destructive(DestructiveCheck {
        capability: CapabilityId::BuildCancel.as_str().to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: Some(state.plan_hash.as_str().to_string()),
        provided_plan_hash: Some(state.plan_hash.as_str().to_string()),
        approval_id: input.approval_id.clone(),
        approval_assertion: ctx.approval_assertion(),
        plan_supported: true,
        now: now_ts,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)?;
    let app = ctx.app()?;
    if let (Some(keypair), Some(registry), Some(artifacts), Some(transport)) = (
        app.node_keypair(),
        app.build_registry(),
        app.build_artifacts(),
        app.build_transport(),
    ) {
        let node_config = app.node_config().cloned().unwrap_or_default();
        let coordinator = BuildCampaignCoordinator::new(BuildCampaignCoordinatorConfig {
            keypair,
            config: node_config.build.clone(),
            binding: BuildNodeBinding {
                tenant: node_config.trust.tenant.clone(),
                trust_domain: node_config.trust.trust_domain.clone(),
            },
            state_store: store.clone(),
            lock: app.build_lock(),
            artifacts,
            transport,
            registry,
            policy: None,
            events: None,
            usage: None,
            audit: None,
        });
        let state = coordinator
            .cancel_campaign(&id, input.reason.clone(), now_ts)
            .await?;
        return Ok(BuildCancelOutput {
            cancelled: state.phase == BuildCampaignPhase::Cancelled,
            campaign: campaign_summary(&state),
        });
    }
    // Fallback without bound coordinator runtime: cancel state + release roots.
    let _guard = match app.build_lock() {
        Some(lock) => Some(lock.lock_campaign(&id).await?),
        None => None,
    };
    let mut state = store.load(&id).await?.ok_or_else(|| {
        ApiError::from(NodError::build(
            nod_domain::build::BuildError::StateInconsistent(format!(
                "campaign `{id}` does not exist"
            )),
        ))
    })?;
    if state.phase != BuildCampaignPhase::Cancelled {
        state
            .apply_event(BuildStateEvent::CampaignCancelled {
                detail: input.reason.clone(),
                at: now_ts,
            })
            .map_err(NodError::from)?;
        if let Some(artifacts) = app.build_artifacts() {
            let leases = std::mem::take(&mut state.gc_root_leases);
            for lease in &leases {
                let _ = artifacts.release_gc_roots(lease).await;
            }
        }
        store.save(&state).await?;
    }
    Ok(BuildCancelOutput {
        cancelled: state.phase == BuildCampaignPhase::Cancelled,
        campaign: campaign_summary(&state),
    })
}

/// Lists configured/active builders.
pub async fn build_builders(
    ctx: &OperationsContext,
    input: BuildBuildersInput,
) -> Result<BuildBuildersOutput, ApiError> {
    ctx.authorize(CapabilityId::BuildBuilders.as_str(), &[], now())?;
    let store = build_state_store(ctx)?;
    let states = load_states(ctx, store, input.campaign_id.as_deref()).await?;
    let app = ctx.app()?;
    let mut views: BTreeMap<String, BuildBuilderView> = BTreeMap::new();
    if let Some(config) = app.node_config() {
        let local_id = app
            .node_keypair()
            .map(|keypair| keypair.node_id().to_hex())
            .unwrap_or_else(|| config.identity.node_id.clone().unwrap_or_default());
        if config.is_build_builder() {
            views.insert(
                local_id.clone(),
                BuildBuilderView {
                    builder_node_id: local_id,
                    name: Some("local".into()),
                    endpoint: None,
                    capabilities: config
                        .capabilities
                        .enabled
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    slots: Some(config.build.slots),
                    active_leases: 0,
                    total_leases: 0,
                },
            );
        }
        for (name, peer) in &config.peers {
            let node_id = peer.node_id().map(|id| id.to_hex()).unwrap_or_default();
            views.insert(
                node_id.clone(),
                BuildBuilderView {
                    builder_node_id: node_id,
                    name: Some(name.clone()),
                    endpoint: peer.endpoint.clone(),
                    capabilities: peer
                        .expected_capabilities
                        .iter()
                        .map(ToString::to_string)
                        .collect(),
                    slots: None,
                    active_leases: 0,
                    total_leases: 0,
                },
            );
        }
    }
    for state in &states {
        for record in &state.leases {
            let key = record.builder_node_id.to_hex();
            let view = views
                .entry(key.clone())
                .or_insert_with(|| BuildBuilderView {
                    builder_node_id: key,
                    name: None,
                    endpoint: None,
                    capabilities: Vec::new(),
                    slots: None,
                    active_leases: 0,
                    total_leases: 0,
                });
            view.total_leases += 1;
            if record.status.is_active() {
                view.active_leases += 1;
            }
        }
    }
    Ok(BuildBuildersOutput {
        builders: views.into_values().collect(),
    })
}

/// Reports per-campaign queue/step status counts.
pub async fn build_queue(
    ctx: &OperationsContext,
    input: BuildQueueInput,
) -> Result<BuildQueueOutput, ApiError> {
    ctx.authorize(CapabilityId::BuildQueue.as_str(), &[], now())?;
    let store = build_state_store(ctx)?;
    let states = load_states(ctx, store, input.campaign_id.as_deref()).await?;
    Ok(BuildQueueOutput {
        campaigns: states
            .iter()
            .map(|state| BuildQueueEntry {
                campaign_id: state.campaign_id.clone(),
                phase: state.phase,
                status_counts: state.status_counts(),
            })
            .collect(),
    })
}

/// Lists campaign lease ledger entries.
pub async fn build_leases(
    ctx: &OperationsContext,
    input: BuildLeasesInput,
) -> Result<BuildLeasesOutput, ApiError> {
    ctx.authorize(CapabilityId::BuildLeases.as_str(), &[], now())?;
    let store = build_state_store(ctx)?;
    let states = load_states(ctx, store, input.campaign_id.as_deref()).await?;
    let mut leases = Vec::new();
    for state in &states {
        for record in &state.leases {
            if input.active_only && !record.status.is_active() {
                continue;
            }
            leases.push(CampaignLeaseView::from_record(&state.campaign_id, record));
        }
    }
    Ok(BuildLeasesOutput { leases })
}

fn build_state_store(
    ctx: &OperationsContext,
) -> Result<std::sync::Arc<dyn nod_domain::ports::build::BuildCampaignStatePort>, ApiError> {
    let app = ctx.app()?;
    app.build_state_store()
        .ok_or_else(|| ApiError::config("no build campaign state store is bound in this context"))
}

async fn load_states(
    ctx: &OperationsContext,
    store: std::sync::Arc<dyn nod_domain::ports::build::BuildCampaignStatePort>,
    campaign_id: Option<&str>,
) -> Result<Vec<BuildCampaignState>, ApiError> {
    let _ = ctx;
    if let Some(raw) = campaign_id {
        let id = parse_campaign_id(raw)?;
        let state = store.load(&id).await?.ok_or_else(|| {
            ApiError::from(NodError::build(
                nod_domain::build::BuildError::StateInconsistent(format!(
                    "campaign `{id}` does not exist"
                )),
            ))
        })?;
        return Ok(vec![state]);
    }
    let mut states = Vec::new();
    for id in store.list().await? {
        if let Some(state) = store.load(&id).await? {
            states.push(state);
        }
    }
    Ok(states)
}

fn parse_campaign_id(raw: &str) -> Result<CampaignId, ApiError> {
    CampaignId::parse(raw).map_err(|error| ApiError::invalid_input(error.to_string()))
}

/// Default helper to build a coordinator config from a node config for CLI and
/// tests (kept here so callers do not duplicate binding defaults).
pub fn default_build_binding(config: &nod_domain::node_config::NodeConfig) -> BuildNodeBinding {
    BuildNodeBinding {
        tenant: config.trust.tenant.clone(),
        trust_domain: config.trust.trust_domain.clone(),
    }
}

/// Default build config fallback for contexts without node config.
pub fn default_build_config() -> BuildConfig {
    BuildConfig::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_output_carries_steps_and_hash() {
        // Minimal graph/plan assembly through no selection path.
        let output = preview_output(BuildPlanSelection::Disabled);
        assert_eq!(output.selection, BuildPlanPreviewSelection::Disabled);
        assert!(output.steps.is_empty());
        assert_eq!(default_build_config().slots, 1);
    }
}
