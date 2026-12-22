//! Fleet observation and deployment operations.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::application::catalog::ScopeRequirement;
use crate::application::concurrency::{map_bounded, DEFAULT_QUERY_CONCURRENCY};
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::governance::{enforce_destructive, policy_hosts, DestructiveCheck};
use crate::application::observability::OperationEvents;
use crate::application::operations::{
    apply_config_to_hosts, discover_hosts, require_selected, select_hosts, validate_scope,
    OperationsContext,
};
use crate::application::selection::{DefaultScope, TargetRequirement};
use crate::application::use_cases::deploy_fleet::DeployFleetUseCase;
use crate::application::use_cases::detect_drift::DetectDriftUseCase;
use crate::application::use_cases::generate_plan::GeneratePlanUseCase;
use crate::application::use_cases::rollback::RollbackUseCase;
use crate::domain::audit::{AuditEntry, AuditOperation};
use crate::domain::deployment::{DeploymentState, HostOutcomeDto};
use crate::domain::errors::NodError;
use crate::domain::event::RunId;
use crate::domain::governance::{plan_hash, DeployPlanDigest, PlanHostDigest};
use crate::domain::host::HostEntity;
use crate::domain::plan::{DeploymentAction, DeploymentOptions, DeploymentPlan, RolloutStrategy};
use crate::domain::time::now;

use super::inputs::{FleetAction, TargetScope};

/// Input for `fleet_status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetStatusInput {
    /// Optional scope; empty means the whole fleet.
    #[serde(default)]
    pub scope: Option<TargetScope>,
}

/// One host row in `fleet_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FleetHostStatus {
    /// Host name.
    pub host: String,
    /// Connect address.
    pub target: String,
    /// Functional role.
    pub role: String,
    /// Operator tags.
    pub tags: Vec<String>,
    /// Whether the reachability probe succeeded.
    pub online: bool,
}

/// Output for `fleet_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FleetStatusOutput {
    /// Selected hosts and their reachability.
    pub hosts: Vec<FleetHostStatus>,
}

/// Reports the reachability matrix of discovered hosts.
pub async fn fleet_status(
    ctx: &OperationsContext,
    input: FleetStatusInput,
) -> Result<FleetStatusOutput, ApiError> {
    let app = ctx.app()?;
    let scope = input.scope.unwrap_or_default();
    let hosts = discover_hosts(ctx).await?;
    let selected = select_hosts(
        hosts,
        &scope,
        DefaultScope::All,
        TargetRequirement::Reachability,
    );
    if selected.is_empty() {
        return Err(ApiError::config(
            "no hosts matched the given target/tag/role filters",
        ));
    }
    ctx.authorize("fleet_status", &policy_hosts(&selected), now())?;

    let app_for_tasks = app.clone();
    let statuses = map_bounded(selected, DEFAULT_QUERY_CONCURRENCY, move |host| {
        let app = app_for_tasks.clone();
        async move {
            let deployer = app.deployer_for(&host);
            let online = deployer.check_reachability(&host).await.unwrap_or(false);
            FleetHostStatus {
                host: host.name.clone(),
                target: host.target_host.clone(),
                role: host.role.to_str(),
                tags: host.tags.clone(),
                online,
            }
        }
    })
    .await;
    Ok(FleetStatusOutput { hosts: statuses })
}

/// Input for `fleet_plan`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetPlanInput {
    /// Host scope (required).
    pub scope: TargetScope,
    /// Action to preview; defaults to `switch`.
    #[serde(default)]
    pub action: Option<FleetAction>,
}

/// One host in a fleet plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostPlanDto {
    /// Host name.
    pub host: String,
    /// Action to perform.
    pub action: DeploymentAction,
    /// Current live closure, when known.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Newly built closure, when built.
    #[serde(default)]
    pub new_closure: Option<String>,
    /// Whether the closure changed.
    pub changed: bool,
    /// Hosts that must be deployed before this one.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// Output for `fleet_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FleetPlanOutput {
    /// Planned hosts in precedence order.
    pub hosts: Vec<HostPlanDto>,
    /// Deterministic digest of the plan, accepted by `deploy_apply`.
    pub plan_hash: String,
}

/// Builds the deterministic digest hash for a staged deployment plan.
fn deploy_plan_hash(plan: &DeploymentPlan) -> String {
    let hosts = plan
        .targets
        .iter()
        .map(|target| PlanHostDigest {
            host: target.host_name.clone(),
            current_closure: target
                .current_closure
                .as_ref()
                .map(|path| path.display().to_string()),
            target_closure: target
                .new_closure
                .as_ref()
                .map(|path| path.display().to_string()),
        })
        .collect();
    let digest = DeployPlanDigest::new(plan.options.action.to_str(), hosts);
    plan_hash(&digest)
}

/// Recomputes the deployment plan (building closures, cached by Nix) and its
/// digest. `fleet_plan` and `deploy_apply` share this exact builder.
async fn build_deploy_plan(
    ctx: &OperationsContext,
    app: &Arc<AppContext>,
    hosts: Vec<HostEntity>,
    action: DeploymentAction,
) -> Result<(DeploymentPlan, String), ApiError> {
    let options = DeploymentOptions {
        dry_run: true,
        concurrency: DEFAULT_QUERY_CONCURRENCY,
        strategy: RolloutStrategy::All,
        batch_size: 0,
        fail_fast: false,
        auto_rollback: false,
        action,
        verbose: ctx.verbose(),
        out_link: None,
        builder: None,
        run_id: None,
        canary_hold_secs: 0,
        require_canary_healthy: false,
    };
    let plan = GeneratePlanUseCase::new(app.clone())
        .plan(hosts, options, ctx.flake_path())
        .await?;
    let hash = deploy_plan_hash(&plan);
    Ok((plan, hash))
}

/// Builds closures and previews a deployment without activating.
pub async fn fleet_plan(
    ctx: &OperationsContext,
    input: FleetPlanInput,
) -> Result<FleetPlanOutput, ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let selected = require_selected(
        select_hosts(
            hosts,
            &input.scope,
            DefaultScope::Local,
            TargetRequirement::Closure,
        ),
        &input.scope,
    )?;
    let staged = apply_config_to_hosts(ctx, selected).await?;
    ctx.authorize("fleet_plan", &policy_hosts(&staged), now())?;

    let action = input.action.unwrap_or_default().to_deployment_action();
    let options = DeploymentOptions {
        dry_run: true,
        concurrency: DEFAULT_QUERY_CONCURRENCY,
        strategy: RolloutStrategy::All,
        batch_size: 0,
        fail_fast: false,
        auto_rollback: false,
        action,
        verbose: ctx.verbose(),
        out_link: None,
        builder: None,
        run_id: None,
        canary_hold_secs: 0,
        require_canary_healthy: false,
    };
    let events = OperationEvents::start(
        &app,
        "fleet_plan",
        staged.iter().map(|host| host.name.clone()).collect(),
    );
    let result: Result<FleetPlanOutput, ApiError> = async {
        let use_case = GeneratePlanUseCase::new(app);
        let progress = |host: &str, step: &str| events.progress(Some(host), step, None);
        let plan = use_case
            .plan_with_progress(staged, options, ctx.flake_path(), &progress)
            .await?;
        let diffs: HashMap<String, bool> = use_case
            .diffs(plan.clone())
            .into_iter()
            .map(|diff| (diff.host_name, diff.changed))
            .collect();
        let plan_hash = deploy_plan_hash(&plan);
        let hosts = plan
            .targets
            .into_iter()
            .map(|target| HostPlanDto {
                changed: diffs.get(&target.host_name).copied().unwrap_or(true),
                host: target.host_name,
                action: target.action,
                current_closure: target
                    .current_closure
                    .map(|path| path.display().to_string()),
                new_closure: target.new_closure.map(|path| path.display().to_string()),
                depends_on: target.depends_on,
            })
            .collect();
        Ok(FleetPlanOutput { hosts, plan_hash })
    }
    .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

/// Input for `fleet_diff`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetDiffInput {
    /// Host scope (required).
    pub scope: TargetScope,
}

/// Classification of one host's closure comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HostDiffStatus {
    /// Live closure already equals the new closure.
    InSync,
    /// Live closure differs (or changed, with or without rendered diff text).
    Changed,
    /// No live closure could be read.
    NoActiveClosure,
}

/// One host in `fleet_diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HostDiffDto {
    /// Host name.
    pub host: String,
    /// Live closure, when known.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Newly built closure.
    pub new_closure: String,
    /// Comparison status.
    pub status: HostDiffStatus,
    /// Rendered diff text, when a tool produced one.
    #[serde(default)]
    pub diff: Option<String>,
    /// Human-readable note (no changes, tool error, initial deployment).
    #[serde(default)]
    pub message: Option<String>,
}

/// Output for `fleet_diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FleetDiffOutput {
    /// Per-host diff results.
    pub hosts: Vec<HostDiffDto>,
}

/// Compares each selected host's live closure with a freshly built closure.
pub async fn fleet_diff(
    ctx: &OperationsContext,
    input: FleetDiffInput,
) -> Result<FleetDiffOutput, ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let selected = require_selected(
        select_hosts(
            hosts,
            &input.scope,
            DefaultScope::Local,
            TargetRequirement::Closure,
        ),
        &input.scope,
    )?;
    let staged = apply_config_to_hosts(ctx, selected).await?;
    ctx.authorize("fleet_diff", &policy_hosts(&staged), now())?;
    let events = OperationEvents::start(
        &app,
        "fleet_diff",
        staged.iter().map(|host| host.name.clone()).collect(),
    );
    let result: Result<FleetDiffOutput, ApiError> = async {
        let diff_port = app.closure_diff()?;
        let flake = ctx.flake_path().to_path_buf();
        let verbose = ctx.verbose();
        let app_for_tasks = app.clone();
        let events_for_tasks = events.clone();
        let tasks = map_bounded(staged, DEFAULT_QUERY_CONCURRENCY, move |host| {
            let app = app_for_tasks.clone();
            let diff_port = diff_port.clone();
            let events = events_for_tasks.clone();
            let flake = flake.clone();
            async move {
                events.progress(Some(&host.name), "build", None);
                let new_closure = app
                    .evaluator()
                    .build_toplevel(&flake, &host.name, host.closure_attr.clone(), None, verbose)
                    .await?;
                events.progress(Some(&host.name), "compare", None);
                let deployer = app.deployer_for(&host);
                let profile = app.resolved_profile(&host).await?;
                let current_closure = deployer.current_closure(&host, &profile).await?;

                let dto = match current_closure {
                    Some(current) if current == new_closure => HostDiffDto {
                        host: host.name.clone(),
                        current_closure: Some(current.display().to_string()),
                        new_closure: new_closure.display().to_string(),
                        status: HostDiffStatus::InSync,
                        diff: None,
                        message: Some(
                            "System is already in sync with target closure (no package changes)."
                                .to_string(),
                        ),
                    },
                    Some(current) => {
                        let comparison = diff_port.diff(&current, &new_closure).await?;
                        let (diff, message) = if let Some(text) = comparison.text {
                            (Some(text), None)
                        } else if let Some(error) = comparison.tool_error {
                            (None, Some(error))
                        } else {
                            (
                                None,
                                Some(
                                    "No package version changes detected between closures."
                                        .to_string(),
                                ),
                            )
                        };
                        HostDiffDto {
                            host: host.name.clone(),
                            current_closure: Some(current.display().to_string()),
                            new_closure: new_closure.display().to_string(),
                            status: HostDiffStatus::Changed,
                            diff,
                            message,
                        }
                    }
                    None => HostDiffDto {
                        host: host.name.clone(),
                        current_closure: None,
                        new_closure: new_closure.display().to_string(),
                        status: HostDiffStatus::NoActiveClosure,
                        diff: None,
                        message: Some(format!(
                            "No active closure detected on {} (initial deployment). Target: {}",
                            host.name,
                            new_closure.display()
                        )),
                    },
                };
                events.progress(Some(&host.name), "done", None);
                Ok::<HostDiffDto, ApiError>(dto)
            }
        })
        .await;
        let mut results = Vec::with_capacity(tasks.len());
        for task in tasks {
            results.push(task?);
        }
        Ok(FleetDiffOutput { hosts: results })
    }
    .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

/// Input for `fleet_drift`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FleetDriftInput {
    /// Host scope (required).
    pub scope: TargetScope,
}

/// One host row in `fleet_drift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DriftRow {
    /// Host name.
    pub host: String,
    /// Active closure, when read.
    #[serde(default)]
    pub active: Option<String>,
    /// Flake closure, when built.
    #[serde(default)]
    pub flake: Option<String>,
    /// Whether the host drifted (or could not be checked).
    pub drifted: bool,
    /// Per-host error, when the check failed.
    #[serde(default)]
    pub error: Option<String>,
}

/// Output for `fleet_drift`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FleetDriftOutput {
    /// Per-host drift rows.
    pub rows: Vec<DriftRow>,
}

/// Compares live closures against the flake per host.
pub async fn fleet_drift(
    ctx: &OperationsContext,
    input: FleetDriftInput,
) -> Result<FleetDriftOutput, ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let selected = require_selected(
        select_hosts(
            hosts,
            &input.scope,
            DefaultScope::Local,
            TargetRequirement::RunningSystem,
        ),
        &input.scope,
    )?;
    let staged = apply_config_to_hosts(ctx, selected).await?;
    ctx.authorize("fleet_drift", &policy_hosts(&staged), now())?;
    let events = OperationEvents::start(
        &app,
        "fleet_drift",
        staged.iter().map(|host| host.name.clone()).collect(),
    );
    let result: Result<FleetDriftOutput, ApiError> = async {
        let flake = ctx.flake_path().to_path_buf();
        let verbose = ctx.verbose();
        let app_for_tasks = app.clone();
        let events_for_tasks = events.clone();
        let rows = map_bounded(staged, DEFAULT_QUERY_CONCURRENCY, move |host| {
            let app = app_for_tasks.clone();
            let events = events_for_tasks.clone();
            let flake = flake.clone();
            async move {
                events.progress(Some(&host.name), "check", None);
                let row = match DetectDriftUseCase::new(app)
                    .execute(&host, &flake, verbose)
                    .await
                {
                    Ok(report) => DriftRow {
                        host: host.name.clone(),
                        active: report.active_closure.map(|path| path.display().to_string()),
                        flake: report.flake_closure.map(|path| path.display().to_string()),
                        drifted: report.drifted,
                        error: None,
                    },
                    Err(error) => DriftRow {
                        host: host.name.clone(),
                        active: None,
                        flake: None,
                        drifted: true,
                        error: Some(error.to_string()),
                    },
                };
                events.progress(Some(&host.name), "done", None);
                row
            }
        })
        .await;
        Ok(FleetDriftOutput { rows })
    }
    .await;
    match &result {
        Ok(_) => events.finish(true, None),
        Err(error) => events.finish(false, Some(error.to_string())),
    }
    result
}

/// Input for `deploy_apply`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeployApplyInput {
    /// Host scope (required).
    pub scope: TargetScope,
    /// Deployment action; defaults to `switch`.
    #[serde(default)]
    pub action: Option<FleetAction>,
    /// Rollout strategy: `all`, `canary` or `batch`.
    #[serde(default)]
    pub strategy: Option<String>,
    /// Wave size for the batch strategy.
    #[serde(default)]
    pub batch_size: Option<usize>,
    /// Maximum in-flight hosts.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Abort on the first failed host.
    #[serde(default)]
    pub fail_fast: Option<bool>,
    /// Attempt a rollback before failing a host.
    #[serde(default)]
    pub auto_rollback: Option<bool>,
    /// Plan hash returned by `fleet_plan`; verified before deploying.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
    /// Seconds to hold the canary before promoting remaining waves.
    #[serde(default)]
    pub canary_hold_secs: u64,
    /// Require the canary host to be healthy before promoting remaining waves.
    #[serde(default)]
    pub require_canary_healthy: bool,
}

/// Output for `deploy_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DeploymentOutput {
    /// Deployment run identifier.
    pub run_id: RunId,
    /// Whether the rollout aborted early.
    pub aborted: bool,
    /// Why the rollout aborted early, when known.
    #[serde(default)]
    pub abort_reason: Option<String>,
    /// Per-host outcomes.
    pub outcomes: Vec<HostOutcomeDto>,
}

/// Runs one fleet deployment.
pub async fn deploy_apply(
    ctx: &OperationsContext,
    input: DeployApplyInput,
) -> Result<DeploymentOutput, ApiError> {
    let (output, error) = deploy_apply_inner(ctx, input, false).await?;
    match error {
        Some(error) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        None => Ok(output),
    }
}

/// Runs one fleet deployment, returning the output alongside an optional
/// failure error so a human renderer can still show the summary.
pub async fn deploy_apply_inner(
    ctx: &OperationsContext,
    input: DeployApplyInput,
    dry_run: bool,
) -> Result<(DeploymentOutput, Option<ApiError>), ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let app = ctx.app()?;
    let hosts = discover_hosts(ctx).await?;
    let selected = require_selected(
        select_hosts(
            hosts,
            &input.scope,
            DefaultScope::Local,
            TargetRequirement::Closure,
        ),
        &input.scope,
    )?;
    let staged = apply_config_to_hosts(ctx, selected).await?;
    let now = now();
    let permit = ctx.authorize("deploy_apply", &policy_hosts(&staged), now)?;
    let action = input.action.unwrap_or_default().to_deployment_action();
    if !dry_run {
        let needs_plan = permit.constraints.plan_required
            || input.plan_hash.is_some()
            || input.approval_id.is_some();
        let computed_plan_hash = if needs_plan {
            let (_, hash) = build_deploy_plan(ctx, &app, staged.clone(), action.clone()).await?;
            Some(hash)
        } else {
            None
        };
        ctx.preflight_audit().await?;
        enforce_destructive(DestructiveCheck {
            capability: "deploy_apply".to_string(),
            permit: permit.clone(),
            approvers: ctx.approvers(),
            computed_plan_hash,
            provided_plan_hash: input.plan_hash.clone(),
            approval_id: input.approval_id.clone(),
            plan_supported: true,
            now,
            approvals: ctx.approvals(),
        })
        .await
        .map_err(ApiError::from)?;
    }

    let (canary_hold_secs, require_canary_healthy) = permit
        .constraints
        .effective_canary_gate(input.canary_hold_secs, input.require_canary_healthy);
    let strategy_name = input.strategy.as_deref().unwrap_or("batch");
    let strategy = RolloutStrategy::parse(strategy_name).ok_or_else(|| {
        ApiError::from(NodError::config(format!(
            "unknown rollout strategy '{}'",
            strategy_name
        )))
    })?;
    let concurrency = input.concurrency.unwrap_or(4);
    if concurrency == 0 {
        return Err(ApiError::from(NodError::config(
            "--concurrency must be at least 1",
        )));
    }
    let run_id = RunId::generate();
    let options = DeploymentOptions {
        dry_run,
        concurrency,
        strategy,
        batch_size: input.batch_size.unwrap_or(0),
        fail_fast: input.fail_fast.unwrap_or(false),
        auto_rollback: input.auto_rollback.unwrap_or(false),
        action,
        verbose: ctx.verbose(),
        out_link: None,
        builder: None,
        run_id: Some(run_id.clone()),
        canary_hold_secs,
        require_canary_healthy,
    };
    let started = Instant::now();
    let summary = DeployFleetUseCase::new(app)
        .execute(staged, options, ctx.flake_path())
        .await?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let outcomes: Vec<HostOutcomeDto> = summary
        .outcomes
        .iter()
        .map(|outcome| outcome.to_dto())
        .collect();

    let mut audit_error: Option<ApiError> = None;
    if !dry_run {
        for outcome in &summary.outcomes {
            let outcome_label = match outcome.state {
                DeploymentState::Completed => "completed",
                DeploymentState::RolledBack => "rolled_back",
                _ => "failed",
            };
            let mut entry =
                AuditEntry::new(&outcome.host_name, AuditOperation::Deploy, outcome_label)
                    .with_duration_ms(outcome.duration_ms.unwrap_or(duration_ms))
                    .with_actor(Some(ctx.actor()))
                    .with_run_id(Some(run_id.clone()));
            if let Some(failure) = &outcome.failure {
                entry = entry.with_detail(failure.clone());
            }
            if let Err(error) = super::audit::record_strict(ctx, entry).await {
                audit_error.get_or_insert(error);
            }
        }
    }

    let output = DeploymentOutput {
        run_id,
        aborted: summary.aborted,
        abort_reason: summary.abort_reason.clone(),
        outcomes,
    };
    let unsuccessful = output.outcomes.iter().filter(|outcome| !outcome.ok).count();
    let error = if let Some(reason) = summary.abort_reason.clone() {
        let details = serde_json::to_value(&output).unwrap_or(serde_json::Value::Null);
        Some(ApiError::from(NodError::deployment(reason)).with_details(details))
    } else if unsuccessful > 0 {
        let details = serde_json::to_value(&output).unwrap_or(serde_json::Value::Null);
        if let Some(busy) = summary.outcomes.iter().find_map(|outcome| {
            matches!(outcome.error, Some(NodError::Busy { .. }))
                .then(|| outcome.error.clone())
                .flatten()
        }) {
            Some(ApiError::from(busy).with_details(details))
        } else {
            Some(
                ApiError::from(NodError::deployment(format!(
                    "{} of {} host(s) did not complete successfully",
                    unsuccessful,
                    output.outcomes.len()
                )))
                .with_details(details),
            )
        }
    } else {
        None
    };
    let error = super::audit::merge_completion_error(error, audit_error);
    Ok((output, error))
}

/// Input for `rollback_apply`.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RollbackApplyInput {
    /// Exact host name to roll back.
    pub host: String,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Output for `rollback_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RollbackOutput {
    /// Host that was rolled back.
    pub host: String,
    /// Whether the rollback completed.
    pub rolled_back: bool,
}

/// Reverts exactly one host to its previous generation.
pub async fn rollback_apply(
    ctx: &OperationsContext,
    input: RollbackApplyInput,
) -> Result<RollbackOutput, ApiError> {
    let scope = TargetScope::from_host(input.host.clone());
    validate_scope(ScopeRequirement::SingleHost, &scope)?;
    let app = ctx.app()?;
    let hosts = app
        .evaluator()
        .discover_hosts_strict(ctx.flake_path(), ctx.verbose())
        .await?;
    let host = hosts
        .into_iter()
        .find(|host| host.name == input.host)
        .ok_or_else(|| {
            ApiError::scope_unknown_host(format!("no hosts matched target '{}'", input.host))
        })?;
    rollback_host_with_approval(ctx, &host, input.approval_id.as_deref()).await
}

/// Reverts one already-resolved host to its previous generation.
pub async fn rollback_host(
    ctx: &OperationsContext,
    host: &crate::domain::host::HostEntity,
) -> Result<RollbackOutput, ApiError> {
    rollback_host_with_approval(ctx, host, None).await
}

/// Reverts one host with an optional policy approval id.
pub async fn rollback_host_with_approval(
    ctx: &OperationsContext,
    host: &crate::domain::host::HostEntity,
    approval_id: Option<&str>,
) -> Result<RollbackOutput, ApiError> {
    let app = ctx.app()?;
    let now = now();
    let permit = ctx.authorize(
        "rollback_apply",
        &[crate::domain::governance::PolicyHost::from_host(host)],
        now,
    )?;
    ctx.preflight_audit().await?;
    enforce_destructive(DestructiveCheck {
        capability: "rollback_apply".to_string(),
        permit,
        approvers: ctx.approvers(),
        computed_plan_hash: None,
        provided_plan_hash: None,
        approval_id: approval_id.map(str::to_string),
        plan_supported: false,
        now,
        approvals: ctx.approvals(),
    })
    .await
    .map_err(ApiError::from)?;
    let started = Instant::now();
    let run_id = RunId::generate();
    RollbackUseCase::new(app)
        .execute_with_run_id(host, run_id.clone())
        .await?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    super::audit::record_strict(
        ctx,
        AuditEntry::new(&host.name, AuditOperation::Rollback, "rolled_back")
            .with_duration_ms(duration_ms)
            .with_actor(Some(ctx.actor()))
            .with_run_id(Some(run_id)),
    )
    .await?;
    Ok(RollbackOutput {
        host: host.name.clone(),
        rolled_back: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::context::AppContext;
    use crate::application::operations::TargetScope;
    use crate::domain::actor::Actor;
    use crate::domain::config::{FleetDefaults, HostOverrides};
    use crate::domain::errors::NodError;
    use crate::domain::governance::{PolicyDocument, PolicyEffect, PolicyRule, PolicySet};
    use crate::domain::health::{DeploymentReport, HealthVerdict};
    use crate::domain::host::{BuilderHost, HostEntity, SshProfile};
    use crate::domain::ports::approval_store::{
        validate_approval, Approval, ApprovalCheck, ApprovalError, ApprovalStorePort,
    };
    use crate::domain::ports::audit_store::AuditStorePort;
    use crate::domain::ports::closure_diff::{ClosureDiff, ClosureDiffPort};
    use crate::domain::ports::config_store::ConfigStorePort;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use async_trait::async_trait;
    use mockall::mock;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    mock! {
        FakeDeployer {}
        #[async_trait]
        impl DeployerPort for FakeDeployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity, profile: &SshProfile) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, profile: &SshProfile, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity, profile: &SshProfile) -> Result<(), NodError>;
            async fn observe_health(&self, host: &HostEntity, profile: &SshProfile) -> Result<HealthVerdict, NodError>;
        }
    }

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

    mock! {
        FakeConfigStore {}
        #[async_trait]
        impl ConfigStorePort for FakeConfigStore {
            async fn resolve(&self, host: &HostEntity) -> Result<SshProfile, NodError>;
            async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError>;
            async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError>;
            async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError>;
        }
    }

    mock! {
        FakeClosureDiff {}
        #[async_trait]
        impl ClosureDiffPort for FakeClosureDiff {
            async fn diff(&self, current: &Path, new: &Path) -> Result<ClosureDiff, NodError>;
        }
    }

    mock! {
        FakeAuditStore {}
        #[async_trait]
        impl AuditStorePort for FakeAuditStore {
            async fn record(&self, entry: crate::domain::audit::AuditEntry) -> Result<(), NodError>;
            async fn entries(&self, host: Option<String>, limit: Option<usize>) -> Result<Vec<crate::domain::audit::AuditEntry>, NodError>;
        }
    }

    fn ctx(app: AppContext) -> OperationsContext {
        OperationsContext::new(Arc::new(app), "/flake")
    }

    fn empty_ctx() -> OperationsContext {
        ctx(AppContext::new(
            Arc::new(MockFakeEvaluator::new()),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        ))
    }

    fn test_actor() -> Actor {
        Actor {
            uid: 1001,
            user: "bob".to_string(),
            groups: vec!["ops".to_string()],

            agent: None,
        }
    }

    fn policy(raw: &str) -> Arc<PolicySet> {
        Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(raw).unwrap(),
        ))
    }

    struct MemoryApprovals {
        approvals: std::sync::Mutex<Vec<Approval>>,
    }

    impl MemoryApprovals {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                approvals: std::sync::Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl ApprovalStorePort for MemoryApprovals {
        async fn create(&self, approval: Approval) -> Result<(), NodError> {
            self.approvals.lock().unwrap().push(approval);
            Ok(())
        }

        async fn consume(&self, check: ApprovalCheck) -> Result<Approval, ApprovalError> {
            let mut approvals = self.approvals.lock().unwrap();
            let approval = approvals
                .iter_mut()
                .find(|entry| entry.id == check.approval_id)
                .ok_or_else(|| ApprovalError::NotFound(check.approval_id.to_string()))?;
            validate_approval(approval, &check)?;
            approval.used_at = Some(check.now);
            Ok(approval.clone())
        }

        async fn list(&self) -> Result<Vec<Approval>, NodError> {
            Ok(self.approvals.lock().unwrap().clone())
        }
    }

    fn approval(capability: &str, plan_hash: Option<&str>, approver: &str) -> Approval {
        let created_at = crate::domain::time::now();
        Approval {
            id: uuid::Uuid::new_v4(),
            capability: capability.to_string(),
            plan_hash: plan_hash.map(str::to_string),
            created_by: Actor {
                uid: 1000,
                user: approver.to_string(),
                groups: Vec::new(),

                agent: None,
            },
            created_at,
            expires_at: created_at + chrono::Duration::hours(1),
            used_at: None,
        }
    }

    #[tokio::test]
    async fn fleet_status_reports_each_hosts_reachability() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("jello", "jello-machine", true),
                HostEntity::new("atlas", "10.0.0.8", false),
            ])
        });
        let mut local = MockFakeDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        let mut ssh = MockFakeDeployer::new();
        ssh.expect_check_reachability().returning(|_| Ok(false));

        let app = AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(ssh));
        let output = fleet_status(&ctx(app), FleetStatusInput { scope: None })
            .await
            .unwrap();
        assert_eq!(output.hosts.len(), 2);
        assert!(
            output
                .hosts
                .iter()
                .find(|h| h.host == "jello")
                .unwrap()
                .online
        );
        assert!(
            !output
                .hosts
                .iter()
                .find(|h| h.host == "atlas")
                .unwrap()
                .online
        );
    }

    #[tokio::test]
    async fn fleet_plan_requires_an_explicit_scope() {
        let error = fleet_plan(
            &empty_ctx(),
            FleetPlanInput {
                scope: TargetScope::default(),
                action: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "scope.required");
        assert_eq!(error.exit_code(), 2);
    }

    #[tokio::test]
    async fn fleet_plan_builds_typed_host_plan() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/plan")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let output = fleet_plan(
            &ctx(app),
            FleetPlanInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Test),
            },
        )
        .await
        .unwrap();
        assert_eq!(output.hosts.len(), 1);
        assert_eq!(output.hosts[0].host, "jello");
        assert_eq!(output.hosts[0].action, DeploymentAction::Test);
        assert_eq!(
            output.hosts[0].new_closure.as_deref(),
            Some("/nix/store/plan")
        );
        assert!(output.hosts[0].changed);
    }

    #[tokio::test]
    async fn fleet_diff_renders_changed_closures() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("atlas", "10.0.0.8", false)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/new")));
        let mut ssh = MockFakeDeployer::new();
        ssh.expect_current_closure()
            .returning(|_, _| Ok(Some(PathBuf::from("/nix/store/old"))));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut diff = MockFakeClosureDiff::new();
        diff.expect_diff().returning(|_, _| {
            Ok(ClosureDiff {
                text: Some("- old\n+ new".to_string()),
                tool_error: None,
            })
        });
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(ssh),
        )
        .with_config_store(Arc::new(store))
        .with_closure_diff(Arc::new(diff));
        let output = fleet_diff(
            &ctx(app),
            FleetDiffInput {
                scope: TargetScope::from_host("atlas"),
            },
        )
        .await
        .unwrap();
        assert_eq!(output.hosts[0].status, HostDiffStatus::Changed);
        assert_eq!(output.hosts[0].diff.as_deref(), Some("- old\n+ new"));
    }

    #[tokio::test]
    async fn deploy_apply_returns_output_and_records_audit() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut audit = MockFakeAuditStore::new();
        audit
            .expect_record()
            .times(1)
            .withf(|entry| {
                entry.host == "jello"
                    && entry.operation == crate::domain::audit::AuditOperation::Deploy
                    && entry.outcome == "completed"
                    && entry.duration_ms.is_some()
                    && entry
                        .actor
                        .as_ref()
                        .is_some_and(|actor| actor.user == "alice")
                    && entry.run_id.is_some()
            })
            .returning(|_| Ok(()));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store))
        .with_audit_store(Arc::new(audit));
        let op_ctx = ctx(app).with_actor(Actor {
            uid: 1000,
            user: "alice".to_string(),
            groups: Vec::new(),

            agent: None,
        });
        let output = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(output.outcomes.len(), 1);
        assert!(output.outcomes[0].ok);
        assert_eq!(
            uuid::Uuid::parse_str(output.run_id.as_str())
                .unwrap()
                .get_version_num(),
            4
        );
    }

    #[tokio::test]
    async fn deploy_apply_surfaces_audit_append_failure() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut audit = MockFakeAuditStore::new();
        audit.expect_record().times(1).returning(|_| {
            Err(NodError::policy(
                "audit.unavailable",
                "daemon audit is down",
                true,
            ))
        });
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store))
        .with_audit_store(Arc::new(audit));
        let error = deploy_apply(
            &ctx(app),
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "audit.unavailable");
        assert!(error.body.details.is_some());
    }

    #[tokio::test]
    async fn deploy_apply_preflight_audit_failure_blocks_mutation() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        struct PreflightFailingAudit;
        #[async_trait]
        impl AuditStorePort for PreflightFailingAudit {
            async fn record(
                &self,
                _entry: crate::domain::audit::AuditEntry,
            ) -> Result<(), NodError> {
                Ok(())
            }
            async fn entries(
                &self,
                _host: Option<String>,
                _limit: Option<usize>,
            ) -> Result<Vec<crate::domain::audit::AuditEntry>, NodError> {
                Ok(Vec::new())
            }
            async fn preflight(&self) -> Result<(), NodError> {
                Err(NodError::policy(
                    "audit.unavailable",
                    "daemon audit is down",
                    true,
                ))
            }
        }
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store))
        .with_audit_store(Arc::new(PreflightFailingAudit));
        let error = deploy_apply(
            &ctx(app),
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "audit.unavailable");
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::Unavailable
        );
    }

    #[tokio::test]
    async fn deploy_apply_failed_host_is_an_error_with_details() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .returning(|_, _, _, _, _| Err(NodError::deployment("boom")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let error = deploy_apply(
            &ctx(app),
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::Deployment
        );
        assert_eq!(error.exit_code(), 1);
        let details = error.body.details.unwrap();
        assert_eq!(details["outcomes"][0]["host"], "jello");
        assert_eq!(details["outcomes"][0]["ok"], false);
    }

    #[tokio::test]
    async fn deploy_apply_busy_host_is_host_busy_with_exit_four() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .returning(|_, _, _, _, _| Err(NodError::busy("host jello is busy")));
        local.expect_rollback().times(0);
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let error = deploy_apply(
            &ctx(app),
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(true),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::Busy
        );
        assert_eq!(error.body.code, "host.busy");
        assert!(error.body.retryable);
        assert_eq!(error.exit_code(), 4);
        let details = error.body.details.unwrap();
        assert_eq!(details["outcomes"][0]["host"], "jello");
        assert_eq!(details["outcomes"][0]["ok"], false);
    }

    #[tokio::test]
    async fn rollback_apply_requires_one_concrete_host() {
        let error = rollback_apply(
            &empty_ctx(),
            RollbackApplyInput {
                host: "web-*".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "scope.required");
    }

    #[tokio::test]
    async fn rollback_apply_rolls_back_the_named_host() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("rollins", "100.126.5.72", true)]));
        let mut local = MockFakeDeployer::new();
        local.expect_rollback().returning(|_, _| Ok(()));
        let mut audit = MockFakeAuditStore::new();
        audit
            .expect_record()
            .times(1)
            .withf(|entry| {
                entry.host == "rollins"
                    && entry.operation == crate::domain::audit::AuditOperation::Rollback
                    && entry.outcome == "rolled_back"
                    && entry.duration_ms.is_some()
            })
            .returning(|_| Ok(()));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_audit_store(Arc::new(audit));
        let output = rollback_apply(
            &ctx(app),
            RollbackApplyInput {
                host: "rollins".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap();
        assert_eq!(output.host, "rollins");
        assert!(output.rolled_back);
    }

    struct RollbackRecordingSink {
        events: std::sync::Mutex<Vec<crate::domain::event::Event>>,
    }

    impl crate::domain::ports::events::EventSink for RollbackRecordingSink {
        fn emit(&self, event: crate::domain::event::Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn rollback_emits_deployment_and_host_events() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("rollins", "100.126.5.72", true)]));
        let mut local = MockFakeDeployer::new();
        local.expect_rollback().returning(|_, _| Ok(()));
        let sink = Arc::new(RollbackRecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_event_sink(sink.clone());
        let output = rollback_apply(
            &ctx(app),
            RollbackApplyInput {
                host: "rollins".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap();
        assert!(output.rolled_back);
        let events = sink.events.lock().unwrap();
        assert!(matches!(
            &events[0],
            crate::domain::event::Event::DeploymentStarted {
                action: crate::domain::plan::DeploymentAction::Rollback,
                dry_run: false,
                hosts,
                ..
            } if hosts == &vec!["rollins".to_string()]
        ));
        let states: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                crate::domain::event::Event::HostStateChanged { host, state, .. }
                    if host == "rollins" =>
                {
                    Some(state.clone())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            states,
            vec![
                crate::domain::deployment::DeploymentState::RollbackTriggered,
                crate::domain::deployment::DeploymentState::RolledBack
            ]
        );
        match events.last().unwrap() {
            crate::domain::event::Event::DeploymentFinished {
                outcomes,
                duration_ms,
                ..
            } => {
                assert_eq!(
                    outcomes[0].state,
                    crate::domain::deployment::DeploymentState::RolledBack
                );
                assert!(outcomes[0].rolled_back);
                assert!(outcomes[0].duration_ms.is_some());
                assert!(duration_ms.is_some());
            }
            other => panic!("unexpected last event: {other:?}"),
        }
    }
    #[tokio::test]
    async fn fleet_status_policy_denial_window_and_max_hosts() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("a", "10.0.0.1", false),
                HostEntity::new("b", "10.0.0.2", false),
            ])
        });
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        );
        let base = OperationsContext::new(Arc::new(app), "/flake").with_actor(test_actor());

        let denied = fleet_status(
            &base
                .clone()
                .with_policy(Some(policy("version = 1\ndefault = \"deny\"\n"))),
            FleetStatusInput { scope: None },
        )
        .await
        .unwrap_err();
        assert_eq!(denied.body.code, "policy.denied");
        assert_eq!(denied.exit_code(), 3);

        let max_hosts = fleet_status(
            &base.clone().with_policy(Some(policy(
                r#"version = 1
default = "allow"

[[rules]]
id = "one-host"
actors = ["*"]
capabilities = ["fleet_status"]
effect = "allow"
max_hosts = 1
"#,
            ))),
            FleetStatusInput { scope: None },
        )
        .await
        .unwrap_err();
        assert_eq!(max_hosts.body.code, "policy.max_hosts");
        assert_eq!(max_hosts.exit_code(), 3);

        let today = {
            use chrono::Datelike;
            chrono::Utc::now().weekday()
        };
        let closed_day = if today == chrono::Weekday::Mon {
            "Tue"
        } else {
            "Mon"
        };
        let window_policy = policy(&format!(
            r#"version = 1
default = "allow"

[[rules]]
id = "maintenance"
actors = ["*"]
capabilities = ["fleet_status"]
effect = "allow"
windows = [{{ days = ["{closed_day}"], start = "00:00", end = "23:59", timezone = "UTC" }}]
"#
        ));
        let window = fleet_status(
            &base.with_policy(Some(window_policy)),
            FleetStatusInput { scope: None },
        )
        .await
        .unwrap_err();
        assert_eq!(window.body.code, "policy.window_closed");
        assert!(window.body.retryable);
        assert_eq!(window.exit_code(), 3);
        assert!(window.body.details.unwrap()["next_open"].as_str().is_some());
    }

    #[tokio::test]
    async fn deploy_apply_requires_plan_and_rejects_mismatch_before_deploying() {
        let require_plan = policy(
            r#"version = 1
default = "allow"

[[rules]]
id = "plan-first"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
require_plan = true
"#,
        );
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/plan")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        let mut local = MockFakeDeployer::new();
        local.expect_deploy_and_activate().times(0);
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let op_ctx = OperationsContext::new(Arc::new(app), "/flake")
            .with_actor(test_actor())
            .with_policy(Some(require_plan));

        let missing = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(missing.body.code, "plan.required");
        assert_eq!(missing.exit_code(), 3);

        let mismatch = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: Some("sha256:stale".to_string()),
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(mismatch.body.code, "plan.mismatch");
        assert_eq!(mismatch.exit_code(), 3);
    }

    #[tokio::test]
    async fn deploy_apply_requires_approval_and_consumes_it_on_success() {
        let approval_policy = policy(
            r#"version = 1
default = "allow"
approvers = ["user:alice"]

[[rules]]
id = "approved-deploy"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "require_approval"
require_plan = true
"#,
        );
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/plan")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let approvals = MemoryApprovals::new();
        let op_ctx = OperationsContext::new(Arc::new(app), "/flake")
            .with_actor(test_actor())
            .with_policy(Some(approval_policy))
            .with_approvals(Some(approvals.clone()));

        let plan = fleet_plan(
            &op_ctx,
            FleetPlanInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
            },
        )
        .await
        .unwrap();

        let missing = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: Some(plan.plan_hash.clone()),
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(missing.body.code, "policy.approval_required");

        let approval = approval("deploy_apply", Some(&plan.plan_hash), "alice");
        let approval_id = approval.id.to_string();
        approvals.create(approval).await.unwrap();
        let output = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope::from_host("jello"),
                action: Some(FleetAction::Switch),
                strategy: Some("all".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: Some(plan.plan_hash),
                approval_id: Some(approval_id),
                canary_hold_secs: 0,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap();
        assert!(output.outcomes[0].ok);
        let used = approvals.list().await.unwrap();
        assert!(used[0].used_at.is_some(), "approval must be single-use");
    }

    #[tokio::test]
    async fn rollback_apply_rejects_a_policy_plan_requirement() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("rollins", "100.126.5.72", true)]));
        let mut local = MockFakeDeployer::new();
        local.expect_rollback().times(0);
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        );
        // A policy file with this rule is rejected at load time; build the
        // document directly to keep the operation's defense-in-depth check
        // covered for programmatic policies too.
        let plan_policy = Arc::new(PolicySet::from_document(PolicyDocument {
            version: 1,
            default: PolicyEffect::Allow,
            approvers: Vec::new(),
            rules: vec![PolicyRule {
                id: "rollback-plan".into(),
                actors: vec!["*".into()],
                capabilities: vec!["rollback_apply".into()],
                scope: None,
                effect: PolicyEffect::Allow,
                require_plan: true,
                max_hosts: None,
                windows: vec![],
                canary_hold_secs: None,
                require_canary_healthy: false,
            }],
        }));
        let unsupported = rollback_apply(
            &OperationsContext::new(Arc::new(app), "/flake")
                .with_actor(test_actor())
                .with_policy(Some(plan_policy)),
            RollbackApplyInput {
                host: "rollins".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(unsupported.body.code, "plan.unsupported");
        assert_eq!(unsupported.exit_code(), 3);
    }

    #[tokio::test]
    async fn rollback_apply_requires_and_consumes_approval() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("rollins", "100.126.5.72", true)]));
        let mut local = MockFakeDeployer::new();
        local.expect_rollback().times(1).returning(|_, _| Ok(()));
        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        );
        let approval_policy = policy(
            r#"version = 1
default = "allow"
approvers = ["user:alice"]

[[rules]]
id = "rollback-approval"
actors = ["*"]
capabilities = ["rollback_apply"]
effect = "require_approval"
"#,
        );
        let approvals = MemoryApprovals::new();
        let op_ctx = OperationsContext::new(Arc::new(app), "/flake")
            .with_actor(test_actor())
            .with_policy(Some(approval_policy))
            .with_approvals(Some(approvals.clone()));
        let missing = rollback_apply(
            &op_ctx,
            RollbackApplyInput {
                host: "rollins".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(missing.body.code, "policy.approval_required");

        let approval = approval("rollback_apply", None, "alice");
        let approval_id = approval.id.to_string();
        approvals.create(approval).await.unwrap();
        let output = rollback_apply(
            &op_ctx,
            RollbackApplyInput {
                host: "rollins".to_string(),
                approval_id: Some(approval_id),
            },
        )
        .await
        .unwrap();
        assert!(output.rolled_back);
        assert!(approvals.list().await.unwrap()[0].used_at.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn deploy_apply_policy_canary_constraints_are_minimums() {
        let canary_policy = policy(
            r#"version = 1
default = "allow"

[[rules]]
id = "canary-gate"
actors = ["*"]
capabilities = ["deploy_apply"]
effect = "allow"
canary_hold_secs = 3
require_canary_healthy = true
"#,
        );
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("canary", "canary-host", true),
                HostEntity::new("rest", "rest-host", true),
            ])
        });
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(2)
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
        local
            .expect_observe_health()
            .times(1)
            .returning(|_, _| Ok(HealthVerdict::Healthy));

        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let op_ctx = ctx(app)
            .with_actor(test_actor())
            .with_policy(Some(canary_policy));

        let started = tokio::time::Instant::now();
        let output = deploy_apply(
            &op_ctx,
            DeployApplyInput {
                scope: TargetScope {
                    all: true,
                    ..Default::default()
                },
                action: Some(FleetAction::Switch),
                strategy: Some("canary".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 1,
                require_canary_healthy: false,
            },
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(3),
            "policy hold (3s) must override the shorter CLI hold (1s)"
        );
        assert!(!output.aborted);
        assert!(output.abort_reason.is_none());
        assert_eq!(output.outcomes.len(), 2);
        assert!(output.outcomes.iter().all(|outcome| outcome.ok));
    }

    #[tokio::test]
    async fn deploy_apply_canary_gate_failure_returns_error_with_details() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("canary", "canary-host", true),
                HostEntity::new("rest", "rest-host", true),
            ])
        });
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_resolve()
            .returning(|host| Ok(SshProfile::for_host(host)));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _, _| Ok(DeploymentReport::unverified("no probes")));
        local.expect_observe_health().times(0);

        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_config_store(Arc::new(store));
        let error = deploy_apply(
            &ctx(app),
            DeployApplyInput {
                scope: TargetScope {
                    all: true,
                    ..Default::default()
                },
                action: Some(FleetAction::Switch),
                strategy: Some("canary".to_string()),
                batch_size: Some(0),
                concurrency: Some(1),
                fail_fast: Some(false),
                auto_rollback: Some(false),
                plan_hash: None,
                approval_id: None,
                canary_hold_secs: 0,
                require_canary_healthy: true,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::Deployment
        );
        let details = error.body.details.unwrap();
        assert_eq!(details["aborted"], true);
        let reason = details["abort_reason"].as_str().unwrap();
        assert!(reason.starts_with("canary gate failed:"), "{reason}");
        assert_eq!(details["outcomes"].as_array().unwrap().len(), 1);
        assert_eq!(details["outcomes"][0]["host"], "canary");
        assert_eq!(details["outcomes"][0]["ok"], true);
    }

    #[derive(Clone)]
    struct ConcurrencyEvaluator {
        hosts: Vec<HostEntity>,
        active: Arc<std::sync::atomic::AtomicUsize>,
        maximum: Arc<std::sync::atomic::AtomicUsize>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
        delay: Option<std::time::Duration>,
        fail_host: Option<String>,
    }

    impl ConcurrencyEvaluator {
        fn new(hosts: Vec<HostEntity>) -> Self {
            Self {
                hosts,
                active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                maximum: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                barrier: None,
                delay: None,
                fail_host: None,
            }
        }

        fn with_barrier(mut self, parties: usize) -> Self {
            self.barrier = Some(Arc::new(tokio::sync::Barrier::new(parties)));
            self
        }

        fn with_delay(mut self, delay: std::time::Duration) -> Self {
            self.delay = Some(delay);
            self
        }

        fn failing(mut self, host: &str) -> Self {
            self.fail_host = Some(host.to_string());
            self
        }

        fn maximum(&self) -> usize {
            self.maximum.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn active(&self) -> usize {
            self.active.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl EvaluatorPort for ConcurrencyEvaluator {
        async fn discover_hosts(
            &self,
            _flake_path: &Path,
            _verbose: bool,
        ) -> Result<Vec<HostEntity>, NodError> {
            Ok(self.hosts.clone())
        }

        async fn build_toplevel<'a>(
            &self,
            _flake_path: &Path,
            host_name: &str,
            _closure_attr: Option<String>,
            _builder: Option<&'a BuilderHost>,
            _verbose: bool,
        ) -> Result<PathBuf, NodError> {
            use std::sync::atomic::Ordering;
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(current, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            if self.fail_host.as_deref() == Some(host_name) {
                Err(NodError::evaluation(format!(
                    "mock eval failed for {host_name}"
                )))
            } else {
                Ok(PathBuf::from(format!("/nix/store/{host_name}")))
            }
        }
    }

    #[derive(Clone)]
    struct ConcurrencyDeployer {
        active: Arc<std::sync::atomic::AtomicUsize>,
        maximum: Arc<std::sync::atomic::AtomicUsize>,
        barrier: Option<Arc<tokio::sync::Barrier>>,
        error_host: Option<String>,
        reachable: bool,
    }

    impl ConcurrencyDeployer {
        fn new() -> Self {
            Self {
                active: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                maximum: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                barrier: None,
                error_host: None,
                reachable: true,
            }
        }

        fn with_barrier(mut self, parties: usize) -> Self {
            self.barrier = Some(Arc::new(tokio::sync::Barrier::new(parties)));
            self
        }

        fn failing_current_closure(mut self, host: &str) -> Self {
            self.error_host = Some(host.to_string());
            self
        }

        fn maximum(&self) -> usize {
            self.maximum.load(std::sync::atomic::Ordering::SeqCst)
        }

        fn active(&self) -> usize {
            self.active.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl DeployerPort for ConcurrencyDeployer {
        async fn check_reachability(&self, _host: &HostEntity) -> Result<bool, NodError> {
            use std::sync::atomic::Ordering;
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(current, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(self.reachable)
        }

        async fn current_closure(
            &self,
            host: &HostEntity,
            _profile: &SshProfile,
        ) -> Result<Option<PathBuf>, NodError> {
            if self.error_host.as_deref() == Some(host.name.as_str()) {
                Err(NodError::deployment(format!(
                    "current closure failed for {}",
                    host.name
                )))
            } else {
                Ok(Some(PathBuf::from(format!(
                    "/nix/store/live-{}",
                    host.name
                ))))
            }
        }

        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _profile: &SshProfile,
            _closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Ok(DeploymentReport::healthy())
        }

        async fn rollback(
            &self,
            _host: &HostEntity,
            _profile: &SshProfile,
        ) -> Result<(), NodError> {
            Ok(())
        }
    }

    struct NoopConfigStore;

    #[async_trait]
    impl ConfigStorePort for NoopConfigStore {
        async fn resolve(&self, host: &HostEntity) -> Result<SshProfile, NodError> {
            Ok(SshProfile::for_host(host))
        }

        async fn host_overrides(&self, _name: &str) -> Result<HostOverrides, NodError> {
            Ok(HostOverrides::default())
        }

        async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError> {
            Ok(FleetDefaults::default())
        }

        async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError> {
            Ok(host)
        }
    }

    struct ConcurrentDiff;

    #[async_trait]
    impl ClosureDiffPort for ConcurrentDiff {
        async fn diff(&self, _current: &Path, _new: &Path) -> Result<ClosureDiff, NodError> {
            Ok(ClosureDiff {
                text: Some("- old\n+ new".to_string()),
                tool_error: None,
            })
        }
    }

    fn many_hosts(count: usize) -> Vec<HostEntity> {
        (0..count)
            .map(|index| {
                HostEntity::new(format!("h{index}"), format!("10.0.0.{}", index + 1), false)
            })
            .collect()
    }

    fn concurrency_app(
        evaluator: ConcurrencyEvaluator,
        deployer: ConcurrencyDeployer,
    ) -> AppContext {
        let deployer = Arc::new(deployer);
        AppContext::new(Arc::new(evaluator), deployer.clone(), deployer)
            .with_config_store(Arc::new(NoopConfigStore))
            .with_closure_diff(Arc::new(ConcurrentDiff))
    }

    #[tokio::test]
    async fn fleet_status_probes_concurrently_with_bounded_concurrency_and_order() {
        let hosts = many_hosts(6);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).with_barrier(2);
        let deployer = ConcurrencyDeployer::new().with_barrier(2);
        let maximum = deployer.maximum.clone();
        let active = deployer.active.clone();
        let app = concurrency_app(evaluator, deployer);
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fleet_status(
                &ctx(app),
                FleetStatusInput {
                    scope: Some(TargetScope {
                        all: true,
                        ..Default::default()
                    }),
                },
            ),
        )
        .await
        .expect("status probes must run concurrently")
        .unwrap();
        let names: Vec<&str> = output.hosts.iter().map(|host| host.host.as_str()).collect();
        assert_eq!(names, vec!["h0", "h1", "h2", "h3", "h4", "h5"]);
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "at least two probes must overlap: {max}");
        assert!(max <= 4, "default query concurrency is four: {max}");
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn generate_plan_builds_concurrently_with_configured_concurrency() {
        let hosts = many_hosts(6);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).with_barrier(2);
        let maximum = evaluator.maximum.clone();
        let active = evaluator.active.clone();
        let ctx = Arc::new(AppContext::new(
            Arc::new(evaluator),
            Arc::new(ConcurrencyDeployer::new()),
            Arc::new(ConcurrencyDeployer::new()),
        ));
        let mut options = DeploymentOptions::default_policy();
        options.concurrency = 2;
        let plan = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            GeneratePlanUseCase::new(ctx).plan(hosts, options, Path::new("/flake")),
        )
        .await
        .expect("plan builds must run concurrently")
        .unwrap();
        let names: Vec<&str> = plan
            .targets
            .iter()
            .map(|target| target.host_name.as_str())
            .collect();
        assert_eq!(names, vec!["h0", "h1", "h2", "h3", "h4", "h5"]);
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "builds must overlap: {max}");
        assert!(max <= 2, "configured concurrency must be respected: {max}");
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn fleet_plan_builds_concurrently_and_preserves_order() {
        let hosts = many_hosts(6);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).with_barrier(2);
        let maximum = evaluator.maximum.clone();
        let app = AppContext::new(
            Arc::new(evaluator),
            Arc::new(ConcurrencyDeployer::new()),
            Arc::new(ConcurrencyDeployer::new()),
        )
        .with_config_store(Arc::new(NoopConfigStore));
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fleet_plan(
                &ctx(app),
                FleetPlanInput {
                    scope: TargetScope {
                        all: true,
                        ..Default::default()
                    },
                    action: None,
                },
            ),
        )
        .await
        .expect("fleet plan builds must run concurrently")
        .unwrap();
        let names: Vec<&str> = output.hosts.iter().map(|host| host.host.as_str()).collect();
        assert_eq!(names, vec!["h0", "h1", "h2", "h3", "h4", "h5"]);
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "builds must overlap: {max}");
        assert!(max <= 4, "default query concurrency is four: {max}");
    }

    #[tokio::test]
    async fn fleet_diff_builds_concurrently_and_preserves_order() {
        let hosts = many_hosts(6);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).with_barrier(2);
        let maximum = evaluator.maximum.clone();
        let app = concurrency_app(evaluator, ConcurrencyDeployer::new());
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fleet_diff(
                &ctx(app),
                FleetDiffInput {
                    scope: TargetScope {
                        all: true,
                        ..Default::default()
                    },
                },
            ),
        )
        .await
        .expect("fleet diff builds must run concurrently")
        .unwrap();
        let names: Vec<&str> = output.hosts.iter().map(|host| host.host.as_str()).collect();
        assert_eq!(names, vec!["h0", "h1", "h2", "h3", "h4", "h5"]);
        assert!(output
            .hosts
            .iter()
            .all(|host| host.status == HostDiffStatus::Changed));
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "builds must overlap: {max}");
        assert!(max <= 4, "default query concurrency is four: {max}");
    }

    #[tokio::test]
    async fn fleet_diff_returns_the_first_host_error_deterministically() {
        let hosts = many_hosts(4);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).failing("h1");
        let app = concurrency_app(evaluator, ConcurrencyDeployer::new());
        let error = fleet_diff(
            &ctx(app),
            FleetDiffInput {
                scope: TargetScope {
                    all: true,
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.body.kind,
            crate::application::contract::ErrorKind::Evaluation
        );
        assert!(error.to_string().contains("h1"), "{error}");
    }

    #[tokio::test]
    async fn fleet_drift_checks_concurrently_and_reports_per_host_errors_in_order() {
        let hosts = many_hosts(6);
        let evaluator = ConcurrencyEvaluator::new(hosts.clone()).with_barrier(2);
        let maximum = evaluator.maximum.clone();
        let deployer = ConcurrencyDeployer::new().failing_current_closure("h1");
        let app = concurrency_app(evaluator, deployer);
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            fleet_drift(
                &ctx(app),
                FleetDriftInput {
                    scope: TargetScope {
                        all: true,
                        ..Default::default()
                    },
                },
            ),
        )
        .await
        .expect("drift checks must run concurrently")
        .unwrap();
        let names: Vec<&str> = output.rows.iter().map(|row| row.host.as_str()).collect();
        assert_eq!(names, vec!["h0", "h1", "h2", "h3", "h4", "h5"]);
        let failed = output.rows.iter().find(|row| row.host == "h1").unwrap();
        assert!(failed.drifted);
        assert!(failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("current closure failed")));
        assert!(output
            .rows
            .iter()
            .filter(|row| row.host != "h1")
            .all(|row| row.error.is_none() && row.drifted));
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "drift checks must overlap: {max}");
        assert!(max <= 4, "default query concurrency is four: {max}");
    }

    #[tokio::test]
    async fn fleet_plan_parallel_measurement() {
        let hosts = many_hosts(8);
        let delay = std::time::Duration::from_millis(20);

        let sequential_eval = ConcurrencyEvaluator::new(hosts.clone()).with_delay(delay);
        let sequential_ctx = Arc::new(AppContext::new(
            Arc::new(sequential_eval),
            Arc::new(ConcurrencyDeployer::new()),
            Arc::new(ConcurrencyDeployer::new()),
        ));
        let mut sequential_options = DeploymentOptions::default_policy();
        sequential_options.concurrency = 1;
        let sequential_started = tokio::time::Instant::now();
        GeneratePlanUseCase::new(sequential_ctx)
            .plan(hosts.clone(), sequential_options, Path::new("/flake"))
            .await
            .unwrap();
        let sequential = sequential_started.elapsed();

        let parallel_eval = ConcurrencyEvaluator::new(hosts.clone()).with_delay(delay);
        let parallel_max = parallel_eval.maximum.clone();
        let parallel_ctx = Arc::new(AppContext::new(
            Arc::new(parallel_eval),
            Arc::new(ConcurrencyDeployer::new()),
            Arc::new(ConcurrencyDeployer::new()),
        ));
        let mut parallel_options = DeploymentOptions::default_policy();
        parallel_options.concurrency = 4;
        let parallel_started = tokio::time::Instant::now();
        GeneratePlanUseCase::new(parallel_ctx)
            .plan(hosts, parallel_options, Path::new("/flake"))
            .await
            .unwrap();
        let parallel = parallel_started.elapsed();
        let max = parallel_max.load(std::sync::atomic::Ordering::SeqCst);
        eprintln!(
            "fleet_plan measurement (8 hosts x 20ms mock eval): sequential={sequential:?}, parallel(4)={parallel:?}, max_in_flight={max}"
        );
        assert!(max > 1 && max <= 4, "parallel measurement max: {max}");
    }
}
