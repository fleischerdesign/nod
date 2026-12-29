//! Integration status, plan, apply, rollback and check operations.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::observability::OperationEvents;
use crate::operations::OperationsContext;
use crate::provider_settings::validate_settings;
use crate::use_cases::integration_execution::{
    is_verified_apply, local_snapshot_revision, record_verified_revision, resolve_declarations,
    resolved_from_verified_revision,
};
use crate::use_cases::reconcile::{self, ReconcileGuard, ReconcileOptions};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::errors::NodError;
use nod_domain::event::RunId;
use nod_domain::ownership::{NoopSink, Ownership, OwnershipSink};
use nod_domain::policy::Policy;
use nod_domain::ports::integration_runtime::IntegrationStatePort;
use nod_domain::provider::{Condition, RollbackPlan};
use nod_domain::sync::now_secs;
use nod_domain::time::now;

/// Input for `integration_status` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationStatusInput {}

/// One integration's status summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationStatusRow {
    /// Integration name.
    pub integration: String,
    /// Provider adapter implementation version.
    pub version: String,
    /// Resources the provider reported.
    pub observed: usize,
    /// Matching resources that lack the fleet ownership marker.
    pub unowned: usize,
    /// Declared resources.
    pub desired: usize,
    /// Resources materialised by declared derivations.
    pub derived: usize,
    /// Changes the provider proposed.
    pub planned: usize,
    /// Changes refused by policy.
    pub refused: usize,
    /// Declared resources that match after observation.
    pub verified: usize,
    /// Deletions the declaration authorized.
    pub declared_deletions: usize,
    /// Deletions proposed without a declaration.
    pub implicit_deletions: usize,
    /// Skip note (for example no desired state declared).
    #[serde(default)]
    pub note: Option<String>,
    /// Error why the provider could not be summarised.
    #[serde(default)]
    pub error: Option<String>,
    /// Conditions reported by the provider.
    #[serde(default)]
    pub conditions: Vec<Condition>,
}

impl IntegrationStatusRow {
    fn failed(name: &str, error: impl Into<String>) -> Self {
        Self {
            integration: name.to_string(),
            version: String::new(),
            observed: 0,
            unowned: 0,
            desired: 0,
            derived: 0,
            planned: 0,
            refused: 0,
            verified: 0,
            declared_deletions: 0,
            implicit_deletions: 0,
            note: None,
            error: Some(error.into()),
            conditions: Vec::new(),
        }
    }

    fn skipped(name: &str, note: impl Into<String>) -> Self {
        Self {
            integration: name.to_string(),
            version: String::new(),
            observed: 0,
            unowned: 0,
            desired: 0,
            derived: 0,
            planned: 0,
            refused: 0,
            verified: 0,
            declared_deletions: 0,
            implicit_deletions: 0,
            note: Some(note.into()),
            error: None,
            conditions: Vec::new(),
        }
    }
}

/// Output for `integration_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationStatusOutput {
    /// One row per declared integration in name order.
    pub integrations: Vec<IntegrationStatusRow>,
}

/// Internal options for integration status (CLI filtering/state overrides).
#[derive(Debug, Clone)]
pub struct IntegrationStatusRequest {
    /// Restrict to one integration.
    pub integration: Option<String>,
    /// Directory holding ownership state.
    pub state_dir: PathBuf,
    /// Explicit configuration file, overriding flake discovery.
    pub config: Option<PathBuf>,
}

/// Summarises every declared integration, or one by name.
pub async fn integration_status(
    ctx: &OperationsContext,
    _input: IntegrationStatusInput,
) -> Result<IntegrationStatusOutput, ApiError> {
    integration_status_with(
        ctx,
        IntegrationStatusRequest {
            integration: None,
            state_dir: ctx.integration_state_dir().to_path_buf(),
            config: ctx.integration_config().map(PathBuf::from),
        },
    )
    .await
}

/// Integration status with CLI-provided filters and state directory.
pub async fn integration_status_with(
    ctx: &OperationsContext,
    request: IntegrationStatusRequest,
) -> Result<IntegrationStatusOutput, ApiError> {
    ctx.authorize(CapabilityId::IntegrationStatus.as_str(), &[], now())?;
    let app = ctx.app()?;
    let declarations_port = app.integration_declarations()?;
    let state_port = app.integration_state()?;
    let declarations = declarations_port
        .declarations(ctx.flake_path(), request.config.as_deref())
        .await?;

    let mut rows = Vec::new();
    for declaration in &declarations {
        if request
            .integration
            .as_deref()
            .is_some_and(|wanted| wanted != declaration.name)
        {
            continue;
        }
        rows.push(
            summarise_declaration(
                declaration,
                declarations_port.as_ref(),
                state_port.as_ref(),
                &request.state_dir,
                app.provider_factory().ok(),
            )
            .await,
        );
    }

    if rows.is_empty() {
        return Err(ApiError::config(match request.integration {
            Some(name) => format!("integration `{name}` is not declared in the fleet declaration"),
            None => "the fleet declares no integrations".to_string(),
        }));
    }
    Ok(IntegrationStatusOutput { integrations: rows })
}

async fn summarise_declaration(
    declaration: &nod_domain::ports::integration_runtime::IntegrationDeclaration,
    declarations_port: &dyn nod_domain::ports::integration_runtime::IntegrationDeclarationPort,
    state_port: &dyn IntegrationStatePort,
    state_dir: &Path,
    provider_factory: Option<Arc<dyn nod_domain::ports::integration_runtime::ProviderFactoryPort>>,
) -> IntegrationStatusRow {
    let Some(source) = &declaration.desired else {
        return IntegrationStatusRow::skipped(
            &declaration.name,
            "no desired state declared; not scheduled",
        );
    };
    let desired = match declarations_port.resolve_desired(source) {
        Ok(desired) => desired,
        Err(error) => return IntegrationStatusRow::failed(&declaration.name, error.to_string()),
    };
    let settings = declaration.settings_or_empty();
    let ownership = match state_port.load_ownership(state_dir, &declaration.name) {
        Ok(record) => record,
        Err(error) => return IntegrationStatusRow::failed(&declaration.name, error.to_string()),
    };
    let timeout = Duration::from_secs(declaration.timeout_secs);
    let Some(provider_factory) = provider_factory else {
        return IntegrationStatusRow::failed(&declaration.name, "ProviderFactoryPort is not bound");
    };

    match reconcile::execute_with_env_files(
        provider_factory.as_ref(),
        &declaration.command,
        &settings,
        &desired,
        &ownership,
        &NoopSink,
        ReconcileOptions { apply: false },
        &declaration.policy,
        &declaration.env,
        &declaration.env_files,
        timeout,
    )
    .await
    {
        Ok(report) => IntegrationStatusRow {
            integration: declaration.name.clone(),
            version: report.version,
            observed: report.observed,
            unowned: report.unowned,
            desired: report.desired,
            derived: report.derived,
            planned: report.planned,
            refused: report.refused.len(),
            verified: report.verified,
            declared_deletions: report.declared_deletions,
            implicit_deletions: report.implicit_deletions,
            note: None,
            error: None,
            conditions: report.conditions,
        },
        Err(error) => IntegrationStatusRow::failed(&declaration.name, error.to_string()),
    }
}

/// Input for `integration_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationPlanInput {
    /// Integration name declared in the fleet.
    pub integration: String,
}

/// Input for `integration_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationApplyInput {
    /// Integration name declared in the fleet.
    pub integration: String,
    /// Plan hash returned by `integration_plan`; verified before writing.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `integration_rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationRollbackInput {
    /// Integration name declared in the fleet.
    pub integration: String,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// One derived resource in a reconcile report.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct DerivedResourceDto {
    /// Resource kind.
    pub kind: String,
    /// Resource id.
    pub id: String,
    /// Provider-specific attributes.
    pub attributes: serde_json::Value,
    /// Rule that produced it.
    pub rule: String,
    /// Member that produced it.
    pub member: String,
}

/// Output for `integration_plan` and `integration_apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationReconcileOutput {
    /// Integration name.
    pub integration: String,
    /// Declaration snapshot revision label.
    #[serde(default)]
    pub revision: String,
    /// Provider adapter implementation version.
    pub version: String,
    /// Deterministic digest of the planned changes.
    #[serde(default)]
    pub plan_hash: String,
    /// Observed resources.
    pub observed: usize,
    /// Unowned matching resources.
    pub unowned: usize,
    /// Desired resources (including derived).
    pub desired: usize,
    /// Proposed changes.
    pub planned: usize,
    /// Approved changes.
    pub approved: usize,
    /// Refusals with reasons.
    pub refused: Vec<String>,
    /// Applied changes.
    pub applied: usize,
    /// Failed changes with reasons.
    pub failed: Vec<String>,
    /// Verified desired resources.
    pub verified: usize,
    /// Derived resources count.
    pub derived: usize,
    /// Derived resource details.
    pub derived_resources: Vec<DerivedResourceDto>,
    /// Deletions authorized by declaration.
    pub declared_deletions: usize,
    /// Deletions not authorized by declaration.
    pub implicit_deletions: usize,
    /// Conditions reported by the provider.
    pub conditions: Vec<Condition>,
    /// Whether a rollback plan was recorded.
    pub rollback_recorded: bool,
}

/// Output for an integration rollback run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationRollbackOutput {
    /// Integration name.
    pub integration: String,
    /// Provider adapter implementation version.
    pub version: String,
    /// Revision the rollback started from, when history is available.
    #[serde(default)]
    pub from_revision: Option<String>,
    /// Revision the rollback converged to, when history is available.
    #[serde(default)]
    pub to_revision: Option<String>,
    /// Plan hash of the convergence run, when a plan was produced.
    #[serde(default)]
    pub plan_hash: String,
    /// Changes restored (legacy plan fallback) or applied (convergence).
    pub restored: usize,
    /// Changes the convergence run proposed.
    #[serde(default)]
    pub planned: usize,
    /// Changes the policy approved.
    #[serde(default)]
    pub approved: usize,
    /// Changes applied by the convergence run.
    #[serde(default)]
    pub applied: usize,
    /// Desired resources verified after convergence.
    #[serde(default)]
    pub verified: usize,
    /// Refusals with reasons.
    pub refused: Vec<String>,
    /// Failed changes with reasons.
    pub failed: Vec<String>,
}

/// Output of the CLI reconcile helper (normal reconcile or rollback).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IntegrationCommandOutput {
    /// Observe/plan/apply report.
    Reconcile(IntegrationReconcileOutput),
    /// Rollback report.
    Rollback(IntegrationRollbackOutput),
}

/// Internal request carrying the full CLI reconcile surface.
#[derive(Debug, Clone)]
pub struct IntegrationReconcileRequest {
    /// Integration name declared in the fleet.
    pub integration: Option<String>,
    /// Ad-hoc provider adapter executable override.
    pub command: Option<PathBuf>,
    /// JSON settings file override.
    pub settings: Option<PathBuf>,
    /// Desired-state file override.
    pub desired: Option<PathBuf>,
    /// Apply the approved changes.
    pub apply: bool,
    /// Undo the last recorded plan.
    pub rollback: bool,
    /// State directory.
    pub state_dir: PathBuf,
    /// Configuration file override.
    pub config: Option<PathBuf>,
    /// Extra protect patterns.
    pub protect: Vec<String>,
    /// Lower the deletion cap.
    pub max_deletions: Option<usize>,
    /// Extra environment variable names.
    pub env: Vec<String>,
    /// Plan hash supplied by a destructive caller.
    pub plan_hash: Option<String>,
    /// Approval id supplied by a destructive caller.
    pub approval_id: Option<String>,
    /// Optional run identifier shared with operation events and audit.
    pub run_id: Option<RunId>,
}

/// Runs `integration_plan` (observe + plan, no apply).
pub async fn integration_plan(
    ctx: &OperationsContext,
    input: IntegrationPlanInput,
) -> Result<IntegrationReconcileOutput, ApiError> {
    if input.integration.trim().is_empty() {
        return Err(ApiError::invalid_input("integration must not be empty"));
    }
    let request = IntegrationReconcileRequest {
        integration: Some(input.integration),
        command: None,
        settings: None,
        desired: None,
        apply: false,
        rollback: false,
        state_dir: ctx.integration_state_dir().to_path_buf(),
        config: ctx.integration_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: None,
        approval_id: None,
        run_id: None,
    };
    let (output, error) = reconcile_integration(ctx, request).await?;
    match (output, error) {
        (IntegrationCommandOutput::Reconcile(output), None) => Ok(output),
        (IntegrationCommandOutput::Reconcile(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (IntegrationCommandOutput::Rollback(_), _) => Err(ApiError::internal(
            "integration_plan produced a rollback output",
        )),
    }
}

/// Runs `integration_apply` (observe + plan + apply).
pub async fn integration_apply(
    ctx: &OperationsContext,
    input: IntegrationApplyInput,
) -> Result<IntegrationReconcileOutput, ApiError> {
    if input.integration.trim().is_empty() {
        return Err(ApiError::invalid_input("integration must not be empty"));
    }
    let request = IntegrationReconcileRequest {
        integration: Some(input.integration),
        command: None,
        settings: None,
        desired: None,
        apply: true,
        rollback: false,
        state_dir: ctx.integration_state_dir().to_path_buf(),
        config: ctx.integration_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: input.plan_hash,
        approval_id: input.approval_id,
        run_id: None,
    };
    let (output, error) = reconcile_integration(ctx, request).await?;
    match (output, error) {
        (IntegrationCommandOutput::Reconcile(output), None) => Ok(output),
        (IntegrationCommandOutput::Reconcile(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (IntegrationCommandOutput::Rollback(_), _) => Err(ApiError::internal(
            "integration_apply produced a rollback output",
        )),
    }
}

/// Undoes the last recorded plan for one declared integration.
pub async fn integration_rollback(
    ctx: &OperationsContext,
    input: IntegrationRollbackInput,
) -> Result<IntegrationRollbackOutput, ApiError> {
    if input.integration.trim().is_empty() {
        return Err(ApiError::invalid_input("integration must not be empty"));
    }
    let request = IntegrationReconcileRequest {
        integration: Some(input.integration),
        command: None,
        settings: None,
        desired: None,
        apply: false,
        rollback: true,
        state_dir: ctx.integration_state_dir().to_path_buf(),
        config: ctx.integration_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: None,
        approval_id: input.approval_id,
        run_id: None,
    };
    let (output, error) = reconcile_integration(ctx, request).await?;
    match (output, error) {
        (IntegrationCommandOutput::Rollback(output), None) => Ok(output),
        (IntegrationCommandOutput::Rollback(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (IntegrationCommandOutput::Reconcile(_), _) => Err(ApiError::internal(
            "integration_rollback produced a reconcile output",
        )),
    }
}

struct PortOwnershipSink<'a> {
    state: &'a dyn IntegrationStatePort,
    state_dir: &'a Path,
}

impl OwnershipSink for PortOwnershipSink<'_> {
    fn persist(&self, record: &Ownership) -> Result<(), NodError> {
        self.state.save_ownership(self.state_dir, record)
    }
}

/// Runs one integration plan/apply or rollback command and returns the output
/// plus an optional post-run failure (failed changes during apply).
///
/// Plan/apply runs emit operation events with the same run id as the audit
/// entry. Rollback keeps its existing reconcile audit behavior.
pub async fn reconcile_integration(
    ctx: &OperationsContext,
    mut request: IntegrationReconcileRequest,
) -> Result<(IntegrationCommandOutput, Option<ApiError>), ApiError> {
    let run_id = request.run_id.clone().unwrap_or_else(RunId::generate);
    request.run_id = Some(run_id.clone());
    let operation = if request.rollback {
        None
    } else if request.apply {
        Some(CapabilityId::IntegrationApply.as_str())
    } else {
        Some(CapabilityId::IntegrationPlan.as_str())
    };
    let events = match (operation, ctx.app_opt()) {
        (Some(operation), Some(app)) => Some(OperationEvents::start_with_run_id(
            &app,
            run_id,
            operation,
            Vec::new(),
        )),
        _ => None,
    };
    let result = reconcile_integration_inner(ctx, request, events.as_ref()).await;
    if let Some(events) = &events {
        match &result {
            Ok((_, Some(error))) => events.finish(false, Some(error.to_string())),
            Ok((_, None)) => events.finish(true, None),
            Err(error) => events.finish(false, Some(error.to_string())),
        }
    }
    result
}

async fn reconcile_integration_inner(
    ctx: &OperationsContext,
    request: IntegrationReconcileRequest,
    events: Option<&OperationEvents>,
) -> Result<(IntegrationCommandOutput, Option<ApiError>), ApiError> {
    let capability = if request.rollback {
        CapabilityId::IntegrationRollback.as_str()
    } else if request.apply {
        CapabilityId::IntegrationApply.as_str()
    } else {
        CapabilityId::IntegrationPlan.as_str()
    };
    let now = now();
    let permit = ctx.authorize(capability, &[], now)?;
    let run_id = request.run_id.clone().unwrap_or_else(RunId::generate);
    let app = ctx.app()?;
    let declarations_port = app.integration_declarations()?;
    let state_port = app.integration_state()?;

    let declarations = if request.integration.is_some() {
        declarations_port
            .declarations(ctx.flake_path(), request.config.as_deref())
            .await?
    } else {
        Vec::new()
    };
    let configured = request
        .integration
        .as_deref()
        .and_then(|name| declarations.iter().find(|entry| entry.name == name));
    let resolved = if declarations.is_empty() {
        Vec::new()
    } else {
        resolve_declarations(declarations_port.as_ref(), declarations.clone())?
    };
    let revision = if resolved.is_empty() {
        String::new()
    } else {
        local_snapshot_revision(&resolved)
    };
    let resolved_configured = request
        .integration
        .as_deref()
        .and_then(|name| resolved.iter().find(|entry| entry.name == name));
    if !request.rollback {
        if let Some(name) = request.integration.as_deref() {
            if configured.is_none() {
                return Err(ApiError::config(format!(
                    "integration `{name}` is not declared in the fleet declaration"
                )));
            }
        }
    }

    let started = Instant::now();
    if request.rollback {
        if request.plan_hash.is_some() {
            return Err(ApiError::plan_unsupported(
                "integration rollback cannot be bound to a plan hash",
            ));
        }
        ctx.preflight_audit().await?;
        crate::governance::enforce_destructive(crate::governance::DestructiveCheck {
            capability: CapabilityId::IntegrationRollback.as_str().to_string(),
            permit,
            approvers: ctx.approvers(),
            computed_plan_hash: None,
            provided_plan_hash: None,
            approval_id: request.approval_id.clone(),
            approval_assertion: ctx.approval_assertion(),
            plan_supported: false,
            now,
            approvals: ctx.approvals(),
        })
        .await
        .map_err(ApiError::from)?;
        let name = request.integration.as_deref().ok_or_else(|| {
            ApiError::config("--rollback needs an integration name to find its plan")
        })?;
        // Hold the per-integration lock from reading the history through
        // convergence/truncation so another writer cannot race the snapshot.
        let _lock = state_port.acquire_lock(&request.state_dir, name)?;
        let history = state_port.load_revisions(&request.state_dir, name)?;
        if let Some(mut history) = history.filter(|history| !history.entries.is_empty()) {
            let Some(target) = history.rollback_target() else {
                return Err(ApiError::config(format!(
                    "no previous verified declaration for integration `{name}`"
                )));
            };
            let from_revision = history.active().map(|entry| entry.revision.clone());
            let to_revision = target.revision.clone();
            let mut target_entry = resolved_from_verified_revision(name, target);
            for env_name in &request.env {
                if !target_entry.env.contains(env_name) {
                    target_entry.env.push(env_name.clone());
                }
            }
            let provider_factory = app.provider_factory()?;
            let mut ownership = state_port.load_ownership(&request.state_dir, name)?;
            ownership.integration = name.to_string();
            let sink = PortOwnershipSink {
                state: state_port.as_ref(),
                state_dir: &request.state_dir,
            };
            let desired = target_entry
                .desired
                .as_ref()
                .expect("verified history snapshots carry desired state");
            let report = reconcile::execute_guarded_with_observer_and_env_files(
                provider_factory.as_ref(),
                &target_entry.command,
                &target_entry.settings,
                desired,
                &ownership,
                &sink,
                ReconcileOptions { apply: true },
                &target_entry.policy,
                &target_entry.env,
                &target_entry.env_files,
                Duration::from_secs(target_entry.timeout_secs),
                None,
                None,
            )
            .await?;
            let complete = is_verified_apply(true, &report);
            let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let detail = if !report.failed.is_empty() {
                Some(report.failed.join("; "))
            } else if !report.refused.is_empty() {
                Some(report.refused.join("; "))
            } else if !complete {
                Some(format!(
                    "rollback verified {}/{} desired resources",
                    report.verified, report.desired
                ))
            } else {
                None
            };
            if complete {
                let mut saved = report.ownership.clone();
                saved.integration = name.to_string();
                state_port.save_ownership(&request.state_dir, &saved)?;
                if report.inverse.is_empty() {
                    state_port.clear_plan(&request.state_dir, name)?;
                } else {
                    state_port.save_plan(
                        &request.state_dir,
                        &RollbackPlan {
                            integration: name.to_string(),
                            applied_at: now_secs(),
                            changes: report.inverse.clone(),
                            revision: Some(to_revision.clone()),
                        },
                    )?;
                }
                if !history.truncate_to(&to_revision) {
                    return Err(ApiError::config(format!(
                        "revision `{to_revision}` disappeared from integration `{name}` history"
                    )));
                }
                state_port.save_revisions(&request.state_dir, &history)?;
            }
            let outcome = if complete {
                "rolled-back"
            } else if !report.refused.is_empty() {
                "rollback-refused"
            } else {
                "rollback-failed"
            };
            let mut entry = AuditEntry::new(name, AuditOperation::reconcile(), outcome)
                .with_duration_ms(duration_ms)
                .with_actor(Some(ctx.actor()))
                .with_run_id(Some(run_id.clone()));
            if !to_revision.is_empty() {
                entry = entry.with_revision(to_revision.clone());
            }
            if !report.plan_hash.is_empty() {
                entry = entry.with_plan_hash(&report.plan_hash);
            }
            if let Some(detail) = &detail {
                entry = entry.with_detail(detail.clone());
            }
            super::audit::record_strict(ctx, entry).await?;
            let output = IntegrationRollbackOutput {
                integration: name.to_string(),
                version: report.version.clone(),
                from_revision,
                to_revision: Some(to_revision),
                plan_hash: report.plan_hash.clone(),
                restored: report.applied,
                planned: report.planned,
                approved: report.approved.len(),
                applied: report.applied,
                verified: report.verified,
                refused: report.refused.clone(),
                failed: report.failed.clone(),
            };
            if complete {
                return Ok((IntegrationCommandOutput::Rollback(output), None));
            }
            let error = if !report.refused.is_empty() {
                NodError::refused(detail.unwrap_or_else(|| "rollback refused".to_string()))
            } else {
                NodError::provider(
                    detail.unwrap_or_else(|| "rollback failed verification".to_string()),
                )
            };
            return Ok((
                IntegrationCommandOutput::Rollback(output),
                Some(ApiError::from(error)),
            ));
        }

        // Legacy inverse-plan fallback for pre-B2 state with no previous
        // verified declaration snapshot.
        let command_path = request
            .command
            .clone()
            .or_else(|| configured.map(|entry| entry.command.clone()))
            .ok_or_else(|| {
                ApiError::config(
                    "pass an integration name declared in the config, or --command <path>",
                )
            })?;
        let settings = match &request.settings {
            Some(path) => read_json(app.input_files()?.as_ref(), path)?,
            None => configured
                .map(|entry| entry.settings_or_empty())
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        };
        let policy = configured
            .map(|entry| entry.policy.clone())
            .unwrap_or_default()
            .narrowed(&request.protect, request.max_deletions);
        let environment = {
            let mut names = configured
                .map(|entry| entry.env.clone())
                .unwrap_or_default();
            for env_name in &request.env {
                if !names.contains(env_name) {
                    names.push(env_name.clone());
                }
            }
            names
        };
        let env_files = configured
            .map(|entry| entry.env_files.clone())
            .unwrap_or_default();
        let timeout = Duration::from_secs(configured.map(|entry| entry.timeout_secs).unwrap_or(60));
        let plan = state_port
            .load_plan(&request.state_dir, name)?
            .ok_or_else(|| {
                ApiError::config(format!("no recorded plan for integration `{name}`"))
            })?;
        let provider_factory = app.provider_factory()?;
        let report = reconcile::rollback_with_env_files(
            provider_factory.as_ref(),
            &command_path,
            &settings,
            &plan,
            &policy,
            &environment,
            &env_files,
            timeout,
        )
        .await?;
        let complete = report.refused.is_empty()
            && report.failed.is_empty()
            && report.restored == plan.changes.len();
        if complete {
            state_port.clear_plan(&request.state_dir, name)?;
        }
        let outcome = if complete {
            "rolled-back"
        } else if !report.refused.is_empty() {
            "rollback-refused"
        } else {
            "rollback-failed"
        };
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let detail = if !report.failed.is_empty() {
            Some(report.failed.join("; "))
        } else if !report.refused.is_empty() {
            Some(report.refused.join("; "))
        } else {
            None
        };
        let mut entry = AuditEntry::new(name, AuditOperation::reconcile(), outcome)
            .with_duration_ms(duration_ms)
            .with_actor(Some(ctx.actor()))
            .with_run_id(Some(run_id.clone()));
        if let Some(detail) = detail {
            entry = entry.with_detail(detail);
        }
        super::audit::record_strict(ctx, entry).await?;
        return Ok((
            IntegrationCommandOutput::Rollback(IntegrationRollbackOutput {
                integration: name.to_string(),
                version: report.version,
                from_revision: None,
                to_revision: None,
                plan_hash: String::new(),
                restored: report.restored,
                planned: 0,
                approved: 0,
                applied: report.restored,
                verified: 0,
                refused: report.refused,
                failed: report.failed,
            }),
            None,
        ));
    }

    let command_path = request
        .command
        .clone()
        .or_else(|| configured.map(|entry| entry.command.clone()))
        .ok_or_else(|| {
            ApiError::config("pass an integration name declared in the config, or --command <path>")
        })?;

    let _lock = match request.integration.as_deref() {
        Some(name) => Some(state_port.acquire_lock(&request.state_dir, name)?),
        None => None,
    };

    let settings = match &request.settings {
        Some(path) => read_json(app.input_files()?.as_ref(), path)?,
        None => configured
            .map(|entry| entry.settings_or_empty())
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
    };

    let policy = configured
        .map(|entry| entry.policy.clone())
        .unwrap_or_default()
        .narrowed(&request.protect, request.max_deletions);

    let environment = {
        let mut names = configured
            .map(|entry| entry.env.clone())
            .unwrap_or_default();
        for name in &request.env {
            if !names.contains(name) {
                names.push(name.clone());
            }
        }
        names
    };

    let env_files = configured
        .map(|entry| entry.env_files.clone())
        .unwrap_or_default();
    let timeout = Duration::from_secs(configured.map(|entry| entry.timeout_secs).unwrap_or(60));

    let desired = match &request.desired {
        Some(path) => {
            let raw = app.input_files()?.read_text(path).map_err(ApiError::from)?;
            reconcile::parse_desired(&raw)?
        }
        None => {
            let source = configured
                .and_then(|entry| entry.desired.as_ref())
                .ok_or_else(|| {
                    ApiError::config("pass --desired or declare `desired` for the integration")
                })?;
            declarations_port.resolve_desired(source)?
        }
    };

    let ownership = match request.integration.as_deref() {
        Some(name) => {
            let mut record = state_port.load_ownership(&request.state_dir, name)?;
            record.integration = name.to_string();
            record
        }
        None => Ownership::default(),
    };

    let sink = PortOwnershipSink {
        state: state_port.as_ref(),
        state_dir: &request.state_dir,
    };
    let guard = if request.apply {
        Some(ReconcileGuard {
            permit,
            approvers: ctx.approvers(),
            provided_plan_hash: request.plan_hash.clone(),
            approval_id: request.approval_id.clone(),
            now,
            approvals: ctx.approvals(),
            audit_store: app.audit_store().ok(),
        })
    } else {
        None
    };
    let observer = |step: &str, message: Option<&str>| {
        if let Some(events) = events {
            events.progress(None, step, message);
        }
    };
    let provider_factory = app.provider_factory()?;
    let report = reconcile::execute_guarded_with_observer_and_env_files(
        provider_factory.as_ref(),
        &command_path,
        &settings,
        &desired,
        &ownership,
        &sink,
        ReconcileOptions {
            apply: request.apply,
        },
        &policy,
        &environment,
        &env_files,
        timeout,
        guard.as_ref(),
        Some(&observer),
    )
    .await?;

    if let Some(name) = request.integration.as_deref() {
        let mut record = report.ownership.clone();
        record.integration = name.to_string();
        state_port.save_ownership(&request.state_dir, &record)?;
    }

    if request.apply && !report.inverse.is_empty() {
        let integration = request
            .integration
            .clone()
            .unwrap_or_else(|| report.integration.clone());
        state_port.save_plan(
            &request.state_dir,
            &RollbackPlan {
                integration,
                applied_at: now_secs(),
                changes: report.inverse.clone(),
                revision: (!revision.is_empty()).then(|| revision.clone()),
            },
        )?;
    }
    if request.apply && is_verified_apply(true, &report) && !revision.is_empty() {
        if let Some(entry) = resolved_configured {
            record_verified_revision(
                state_port.as_ref(),
                &request.state_dir,
                entry,
                &revision,
                now_secs(),
            )?;
        }
    }

    let outcome = if !report.refused.is_empty() {
        "refused"
    } else if !report.failed.is_empty() {
        "failed"
    } else if report.applied > 0 {
        "applied"
    } else if report.planned > 0 {
        "planned"
    } else {
        "unchanged"
    };
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let detail = if !report.failed.is_empty() {
        Some(report.failed.join("; "))
    } else if !report.refused.is_empty() {
        Some(report.refused.join("; "))
    } else {
        None
    };
    let mut entry = AuditEntry::new(&report.integration, AuditOperation::reconcile(), outcome)
        .with_duration_ms(duration_ms)
        .with_actor(Some(ctx.actor()))
        .with_run_id(Some(run_id.clone()));
    if !revision.is_empty() {
        entry = entry.with_revision(revision.clone());
    }
    if !report.plan_hash.is_empty() {
        entry = entry.with_plan_hash(&report.plan_hash);
    }
    if let Some(detail) = detail {
        entry = entry.with_detail(detail);
    }
    let audit_error = if request.apply {
        super::audit::record_strict(ctx, entry).await.err()
    } else {
        super::audit::record(ctx, entry).await;
        None
    };

    let output = IntegrationReconcileOutput {
        integration: report.integration.clone(),
        revision,
        version: report.version,
        plan_hash: report.plan_hash.clone(),
        observed: report.observed,
        unowned: report.unowned,
        desired: report.desired,
        planned: report.planned,
        approved: report.approved.len(),
        refused: report.refused,
        applied: report.applied,
        failed: report.failed.clone(),
        verified: report.verified,
        derived: report.derived,
        derived_resources: report
            .derived_resources
            .into_iter()
            .map(|entry| DerivedResourceDto {
                kind: entry.resource.kind,
                id: entry.resource.id,
                attributes: entry.resource.attributes,
                rule: entry.rule,
                member: entry.member,
            })
            .collect(),
        declared_deletions: report.declared_deletions,
        implicit_deletions: report.implicit_deletions,
        conditions: report.conditions,
        rollback_recorded: request.apply && !report.inverse.is_empty(),
    };
    let error = if request.apply && !report.failed.is_empty() {
        Some(ApiError::provider(format!(
            "{} change(s) failed",
            report.failed.len()
        )))
    } else {
        None
    };
    let error = super::audit::merge_completion_error(error, audit_error);
    Ok((IntegrationCommandOutput::Reconcile(output), error))
}

/// Input for `integration_check`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IntegrationCheckInput {
    /// Integration name; absent checks every declared integration.
    #[serde(default)]
    pub integration: Option<String>,
}

/// One checked integration. No observe or API write is performed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationCheckOutput {
    /// Checked integrations in name order.
    pub integrations: Vec<IntegrationCheckRow>,
}

/// Result of one offline integration check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct IntegrationCheckRow {
    /// Integration name (declaration name, or the adapter name for ad-hoc).
    pub integration: String,
    /// Provider adapter name from the handshake.
    pub provider: String,
    /// Provider adapter implementation version.
    pub version: String,
    /// Kinds declared by the handshake.
    pub kinds: Vec<String>,
}

/// Internal options for the CLI `integration check` command.
#[derive(Debug, Clone, Default)]
pub struct IntegrationCheckRequest {
    /// Restrict to one declared integration.
    pub integration: Option<String>,
    /// Ad-hoc provider adapter executable.
    pub command: Option<PathBuf>,
    /// JSON settings file override.
    pub settings: Option<PathBuf>,
    /// Desired-state file override.
    pub desired: Option<PathBuf>,
    /// Extra environment variable names.
    pub env: Vec<String>,
}

/// Checks declared integrations offline: handshake, settings, desired schema
/// and environment presence. Never observes or writes through the provider.
pub async fn integration_check(
    ctx: &OperationsContext,
    input: IntegrationCheckInput,
) -> Result<IntegrationCheckOutput, ApiError> {
    integration_check_with(
        ctx,
        IntegrationCheckRequest {
            integration: input.integration,
            ..IntegrationCheckRequest::default()
        },
    )
    .await
}

/// Offline integration check with CLI-provided overrides.
pub async fn integration_check_with(
    ctx: &OperationsContext,
    request: IntegrationCheckRequest,
) -> Result<IntegrationCheckOutput, ApiError> {
    ctx.authorize(CapabilityId::IntegrationCheck.as_str(), &[], now())?;
    let app = ctx.app()?;
    let declarations_port = app.integration_declarations()?;
    let factory = app.provider_factory()?;
    let declarations = declarations_port
        .declarations(ctx.flake_path(), ctx.integration_config())
        .await?;

    let selected: Vec<Option<nod_domain::ports::integration_runtime::IntegrationDeclaration>> =
        if let Some(name) = request.integration.as_deref() {
            let declaration = declarations
                .iter()
                .find(|entry| entry.name == name)
                .cloned()
                .ok_or_else(|| {
                    ApiError::config(format!(
                        "integration `{name}` is not declared in the fleet declaration"
                    ))
                })?;
            vec![Some(declaration)]
        } else if request.command.is_some() {
            vec![None]
        } else {
            if declarations.is_empty() {
                return Err(ApiError::config("the fleet declares no integrations"));
            }
            declarations.into_iter().map(Some).collect()
        };

    let mut rows = Vec::new();
    for declaration in &selected {
        rows.push(
            check_integration(
                app.input_files()?.as_ref(),
                declarations_port.as_ref(),
                factory.as_ref(),
                &request,
                declaration.as_ref(),
            )
            .await?,
        );
    }
    Ok(IntegrationCheckOutput { integrations: rows })
}

async fn check_integration(
    input_files: &dyn nod_domain::ports::input_files::InputFilePort,
    declarations_port: &dyn nod_domain::ports::integration_runtime::IntegrationDeclarationPort,
    factory: &dyn nod_domain::ports::integration_runtime::ProviderFactoryPort,
    request: &IntegrationCheckRequest,
    declaration: Option<&nod_domain::ports::integration_runtime::IntegrationDeclaration>,
) -> Result<IntegrationCheckRow, ApiError> {
    let command = request
        .command
        .clone()
        .or_else(|| declaration.map(|entry| entry.command.clone()))
        .ok_or_else(|| {
            ApiError::config("pass an integration name declared in the config, or --command <path>")
        })?;
    let settings = match &request.settings {
        Some(path) => read_json(input_files, path)?,
        None => declaration
            .map(|entry| entry.settings_or_empty())
            .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
    };
    let desired = match &request.desired {
        Some(path) => {
            let raw = input_files.read_text(path)?;
            Some(reconcile::parse_desired(&raw)?)
        }
        None => match declaration.and_then(|entry| entry.desired.as_ref()) {
            Some(source) => Some(declarations_port.resolve_desired(source)?),
            None => None,
        },
    };
    let mut environment = declaration
        .map(|entry| entry.env.clone())
        .unwrap_or_default();
    for name in &request.env {
        if !environment.contains(name) {
            environment.push(name.clone());
        }
    }
    let env_files = declaration
        .map(|entry| entry.env_files.clone())
        .unwrap_or_default();
    let timeout = Duration::from_secs(declaration.map(|entry| entry.timeout_secs).unwrap_or(60));

    // Opening validates env files, env presence and the handshake; the session
    // is dropped without observe or any API write.
    let provider = factory
        .open(&command, timeout, &environment, &env_files)
        .await?;
    let handshake = provider.handshake().clone();
    validate_settings(&handshake.settings_schema, &settings)?;
    if let Some(desired) = &desired {
        crate::desired_validation::validate_desired(&handshake, desired)?;
    }
    drop(provider);

    Ok(IntegrationCheckRow {
        integration: declaration
            .map(|entry| entry.name.clone())
            .unwrap_or_else(|| handshake.provider.clone()),
        provider: handshake.provider,
        version: handshake.version,
        kinds: handshake.kinds.into_iter().map(|kind| kind.id).collect(),
    })
}

fn read_json(
    files: &dyn nod_domain::ports::input_files::InputFilePort,
    path: &Path,
) -> Result<serde_json::Value, ApiError> {
    let raw = files.read_text(path).map_err(ApiError::from)?;
    serde_json::from_str(&raw)
        .map_err(|error| ApiError::config(format!("cannot parse {}: {error}", path.display())))
}

// Keep Policy referenced so the type stays part of this module's contract.
#[allow(dead_code)]
fn _policy_marker(_: &Policy) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::AppContext;
    use async_trait::async_trait;
    use nod_domain::actor::Actor;
    use nod_domain::desired::{Desired, DesiredSource};
    use nod_domain::errors::NodError;
    use nod_domain::governance::{PolicyDocument, PolicySet};
    use nod_domain::host::{BuilderHost, HostEntity};
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::integration_runtime::{
        IntegrationDeclaration, IntegrationDeclarationPort, IntegrationStatePort,
    };
    use nod_domain::ports::sync_lock::LockGuard;
    use std::sync::Arc;

    struct FakeDeclarations {
        declarations: Vec<IntegrationDeclaration>,
    }

    #[async_trait]
    impl IntegrationDeclarationPort for FakeDeclarations {
        async fn declarations(
            &self,
            _flake_path: &Path,
            _config: Option<&Path>,
        ) -> Result<Vec<IntegrationDeclaration>, NodError> {
            Ok(self.declarations.clone())
        }

        fn resolve_desired(&self, _source: &DesiredSource) -> Result<Desired, NodError> {
            Err(NodError::config("not used"))
        }
    }

    struct FakeState;

    impl IntegrationStatePort for FakeState {
        fn load_ownership(&self, _: &Path, _: &str) -> Result<Ownership, NodError> {
            Ok(Ownership::default())
        }
        fn save_ownership(&self, _: &Path, _: &Ownership) -> Result<(), NodError> {
            Ok(())
        }
        fn save_plan(&self, _: &Path, _: &RollbackPlan) -> Result<(), NodError> {
            Ok(())
        }
        fn load_plan(&self, _: &Path, _: &str) -> Result<Option<RollbackPlan>, NodError> {
            Ok(None)
        }
        fn clear_plan(&self, _: &Path, _: &str) -> Result<(), NodError> {
            Ok(())
        }
        fn load_revisions(
            &self,
            _: &Path,
            _: &str,
        ) -> Result<Option<nod_domain::integration_revision::IntegrationRevisionHistory>, NodError>
        {
            Ok(None)
        }
        fn save_revisions(
            &self,
            _: &Path,
            _: &nod_domain::integration_revision::IntegrationRevisionHistory,
        ) -> Result<(), NodError> {
            Ok(())
        }
        fn acquire_lock(&self, _: &Path, _: &str) -> Result<LockGuard, NodError> {
            Ok(Box::new(()))
        }
    }

    struct NoEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<std::path::PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }
    }

    struct NoDeployer;

    #[async_trait]
    impl DeployerPort for NoDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn current_closure(
            &self,
            _: &HostEntity,
        ) -> Result<Option<std::path::PathBuf>, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn deploy_and_activate(
            &self,
            _: &HostEntity,
            _: &Path,
            _: &str,
            _: bool,
        ) -> Result<nod_domain::health::DeploymentReport, NodError> {
            Err(NodError::internal("not used"))
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Err(NodError::internal("not used"))
        }
    }

    fn ctx_with(declarations: Vec<IntegrationDeclaration>) -> OperationsContext {
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_integration_declarations(Arc::new(FakeDeclarations { declarations }))
        .with_integration_state(Arc::new(FakeState));
        OperationsContext::new(Arc::new(app), "/flake")
            .with_integration_state_dir(PathBuf::from("/tmp/nod-provider-test"))
    }

    fn declaration(name: &str, desired: Option<DesiredSource>) -> IntegrationDeclaration {
        IntegrationDeclaration {
            name: name.to_string(),
            command: PathBuf::from("/bin/true"),
            settings: serde_json::Value::Object(serde_json::Map::new()),
            desired,
            apply: false,
            interval_secs: 300,
            timeout_secs: 60,
            order: Default::default(),
            env: Vec::new(),
            env_files: Vec::new(),
            policy: Policy::default(),
            depends_on: Vec::new(),
            failure_policy: nod_domain::provider::IntegrationFailurePolicy::Abort,
            runs_on: None,
        }
    }

    #[tokio::test]
    async fn integration_status_empty_fleet_is_a_config_error() {
        let error = integration_status(&ctx_with(Vec::new()), IntegrationStatusInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("declares no integrations"));
    }

    #[tokio::test]
    async fn integration_status_skips_an_integration_without_desired_state() {
        let output = integration_status(
            &ctx_with(vec![declaration("example", None)]),
            IntegrationStatusInput::default(),
        )
        .await
        .unwrap();
        assert_eq!(output.integrations.len(), 1);
        assert_eq!(output.integrations[0].integration, "example");
        assert!(output.integrations[0]
            .note
            .as_deref()
            .unwrap()
            .contains("no desired state"));
        assert!(output.integrations[0].error.is_none());
    }

    #[tokio::test]
    async fn integration_plan_rejects_an_undeclared_provider() {
        let error = integration_plan(
            &ctx_with(vec![declaration("other", None)]),
            IntegrationPlanInput {
                integration: "missing".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert!(error.to_string().contains("not declared"));
    }
    #[tokio::test]
    async fn integration_operations_are_denied_by_policy() {
        let policy = Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap(),
        ));
        let ctx = ctx_with(vec![declaration("example", None)])
            .with_actor(Actor {
                uid: 1000,
                user: "alice".to_string(),
                groups: Vec::new(),

                agent: None,
            })
            .with_policy(Some(policy));
        let error = integration_plan(
            &ctx,
            IntegrationPlanInput {
                integration: "example".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
        assert_eq!(error.exit_code(), 3);
    }
    #[tokio::test]
    async fn integration_rollback_requires_approval_when_policy_requires_it() {
        let policy = Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "allow"

[[rules]]
id = "approve-provider"
actors = ["*"]
capabilities = ["integration_rollback"]
effect = "require_approval"
"#,
            )
            .unwrap(),
        ));
        let ctx = ctx_with(vec![declaration("example", None)])
            .with_actor(Actor {
                uid: 1000,
                user: "alice".to_string(),
                groups: Vec::new(),

                agent: None,
            })
            .with_policy(Some(policy));
        let error = integration_rollback(
            &ctx,
            IntegrationRollbackInput {
                integration: "example".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        assert_eq!(error.exit_code(), 3);
    }

    #[tokio::test]
    async fn integration_rollback_requires_a_recorded_plan_after_authorization() {
        let ctx = ctx_with(vec![declaration("example", None)]);
        let error = integration_rollback(
            &ctx,
            IntegrationRollbackInput {
                integration: "example".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert!(error.to_string().contains("no recorded plan"), "{error}");
    }
}
