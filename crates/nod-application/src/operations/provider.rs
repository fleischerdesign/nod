//! Provider status and reconcile operations.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::contract::ApiError;
use crate::observability::OperationEvents;
use crate::operations::OperationsContext;
use crate::use_cases::reconcile::{self, ReconcileGuard, ReconcileOptions};
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::errors::NodError;
use nod_domain::event::RunId;
use nod_domain::ownership::{NoopSink, Ownership, OwnershipSink};
use nod_domain::policy::Policy;
use nod_domain::ports::provider_runtime::ProviderStatePort;
use nod_domain::provider::{Condition, RollbackPlan};
use nod_domain::sync::now_secs;
use nod_domain::time::now;

/// Input for `provider_status` (empty object).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderStatusInput {}

/// One provider's status summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatusRow {
    /// Provider name.
    pub provider: String,
    /// Provider implementation version.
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

impl ProviderStatusRow {
    fn failed(name: &str, error: impl Into<String>) -> Self {
        Self {
            provider: name.to_string(),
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
            provider: name.to_string(),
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

/// Output for `provider_status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderStatusOutput {
    /// One row per declared provider in name order.
    pub providers: Vec<ProviderStatusRow>,
}

/// Internal options for provider status (CLI filtering/state overrides).
#[derive(Debug, Clone)]
pub struct ProviderStatusRequest {
    /// Restrict to one provider.
    pub provider: Option<String>,
    /// Directory holding ownership state.
    pub state_dir: PathBuf,
    /// Explicit configuration file, overriding flake discovery.
    pub config: Option<PathBuf>,
}

/// Summarises every declared provider, or one by name.
pub async fn provider_status(
    ctx: &OperationsContext,
    _input: ProviderStatusInput,
) -> Result<ProviderStatusOutput, ApiError> {
    provider_status_with(
        ctx,
        ProviderStatusRequest {
            provider: None,
            state_dir: ctx.provider_state_dir().to_path_buf(),
            config: ctx.provider_config().map(PathBuf::from),
        },
    )
    .await
}

/// Provider status with CLI-provided filters and state directory.
pub async fn provider_status_with(
    ctx: &OperationsContext,
    request: ProviderStatusRequest,
) -> Result<ProviderStatusOutput, ApiError> {
    ctx.authorize(CapabilityId::ProviderStatus.as_str(), &[], now())?;
    let app = ctx.app()?;
    let declarations_port = app.provider_declarations()?;
    let state_port = app.provider_state()?;
    let declarations = declarations_port
        .declarations(ctx.flake_path(), request.config.as_deref())
        .await?;

    let mut rows = Vec::new();
    for declaration in &declarations {
        if request
            .provider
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
        return Err(ApiError::config(match request.provider {
            Some(name) => format!("provider `{name}` is not declared in the fleet declaration"),
            None => "the fleet declares no providers".to_string(),
        }));
    }
    Ok(ProviderStatusOutput { providers: rows })
}

async fn summarise_declaration(
    declaration: &nod_domain::ports::provider_runtime::ProviderDeclaration,
    declarations_port: &dyn nod_domain::ports::provider_runtime::ProviderDeclarationPort,
    state_port: &dyn ProviderStatePort,
    state_dir: &Path,
    provider_factory: Option<Arc<dyn nod_domain::ports::provider_runtime::ProviderFactoryPort>>,
) -> ProviderStatusRow {
    let Some(source) = &declaration.desired else {
        return ProviderStatusRow::skipped(
            &declaration.name,
            "no desired state declared; not scheduled",
        );
    };
    let desired = match declarations_port.resolve_desired(source) {
        Ok(desired) => desired,
        Err(error) => return ProviderStatusRow::failed(&declaration.name, error.to_string()),
    };
    let settings = declaration.settings_or_empty();
    let ownership = match state_port.load_ownership(state_dir, &declaration.name) {
        Ok(record) => record,
        Err(error) => return ProviderStatusRow::failed(&declaration.name, error.to_string()),
    };
    let timeout = Duration::from_secs(declaration.timeout_secs);
    let Some(provider_factory) = provider_factory else {
        return ProviderStatusRow::failed(&declaration.name, "ProviderFactoryPort is not bound");
    };

    match reconcile::execute(
        provider_factory.as_ref(),
        &declaration.command,
        &settings,
        &desired,
        &ownership,
        &NoopSink,
        ReconcileOptions { apply: false },
        &declaration.policy,
        &declaration.env,
        timeout,
    )
    .await
    {
        Ok(report) => ProviderStatusRow {
            provider: declaration.name.clone(),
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
        Err(error) => ProviderStatusRow::failed(&declaration.name, error.to_string()),
    }
}

/// Input for `provider_plan`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderPlanInput {
    /// Provider name declared in the fleet.
    pub provider: String,
}

/// Input for `provider_apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderApplyInput {
    /// Provider name declared in the fleet.
    pub provider: String,
    /// Plan hash returned by `provider_plan`; verified before writing.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Approval id for a policy that requires approval.
    #[serde(default)]
    pub approval_id: Option<String>,
}

/// Input for `provider_rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProviderRollbackInput {
    /// Provider name declared in the fleet.
    pub provider: String,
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

/// Output for `provider_plan` and `provider_apply`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderReconcileOutput {
    /// Provider name.
    pub provider: String,
    /// Provider implementation version.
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

/// Output for a provider rollback run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ProviderRollbackOutput {
    /// Provider name.
    pub provider: String,
    /// Provider implementation version.
    pub version: String,
    /// Changes restored.
    pub restored: usize,
    /// Refusals with reasons.
    pub refused: Vec<String>,
    /// Failed changes with reasons.
    pub failed: Vec<String>,
}

/// Output of the CLI reconcile helper (normal reconcile or rollback).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ProviderCommandOutput {
    /// Observe/plan/apply report.
    Reconcile(ProviderReconcileOutput),
    /// Rollback report.
    Rollback(ProviderRollbackOutput),
}

/// Internal request carrying the full CLI reconcile surface.
#[derive(Debug, Clone)]
pub struct ReconcileRequest {
    /// Provider name declared in the fleet.
    pub provider: Option<String>,
    /// Ad-hoc provider executable override.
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

/// Runs `provider_plan` (observe + plan, no apply).
pub async fn provider_plan(
    ctx: &OperationsContext,
    input: ProviderPlanInput,
) -> Result<ProviderReconcileOutput, ApiError> {
    if input.provider.trim().is_empty() {
        return Err(ApiError::invalid_input("provider must not be empty"));
    }
    let request = ReconcileRequest {
        provider: Some(input.provider),
        command: None,
        settings: None,
        desired: None,
        apply: false,
        rollback: false,
        state_dir: ctx.provider_state_dir().to_path_buf(),
        config: ctx.provider_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: None,
        approval_id: None,
        run_id: None,
    };
    let (output, error) = reconcile_provider(ctx, request).await?;
    match (output, error) {
        (ProviderCommandOutput::Reconcile(output), None) => Ok(output),
        (ProviderCommandOutput::Reconcile(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (ProviderCommandOutput::Rollback(_), _) => Err(ApiError::internal(
            "provider_plan produced a rollback output",
        )),
    }
}

/// Runs `provider_apply` (observe + plan + apply).
pub async fn provider_apply(
    ctx: &OperationsContext,
    input: ProviderApplyInput,
) -> Result<ProviderReconcileOutput, ApiError> {
    if input.provider.trim().is_empty() {
        return Err(ApiError::invalid_input("provider must not be empty"));
    }
    let request = ReconcileRequest {
        provider: Some(input.provider),
        command: None,
        settings: None,
        desired: None,
        apply: true,
        rollback: false,
        state_dir: ctx.provider_state_dir().to_path_buf(),
        config: ctx.provider_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: input.plan_hash,
        approval_id: input.approval_id,
        run_id: None,
    };
    let (output, error) = reconcile_provider(ctx, request).await?;
    match (output, error) {
        (ProviderCommandOutput::Reconcile(output), None) => Ok(output),
        (ProviderCommandOutput::Reconcile(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (ProviderCommandOutput::Rollback(_), _) => Err(ApiError::internal(
            "provider_apply produced a rollback output",
        )),
    }
}

/// Undoes the last recorded plan for one declared provider.
pub async fn provider_rollback(
    ctx: &OperationsContext,
    input: ProviderRollbackInput,
) -> Result<ProviderRollbackOutput, ApiError> {
    if input.provider.trim().is_empty() {
        return Err(ApiError::invalid_input("provider must not be empty"));
    }
    let request = ReconcileRequest {
        provider: Some(input.provider),
        command: None,
        settings: None,
        desired: None,
        apply: false,
        rollback: true,
        state_dir: ctx.provider_state_dir().to_path_buf(),
        config: ctx.provider_config().map(PathBuf::from),
        protect: Vec::new(),
        max_deletions: None,
        env: Vec::new(),
        plan_hash: None,
        approval_id: input.approval_id,
        run_id: None,
    };
    let (output, error) = reconcile_provider(ctx, request).await?;
    match (output, error) {
        (ProviderCommandOutput::Rollback(output), None) => Ok(output),
        (ProviderCommandOutput::Rollback(output), Some(error)) => {
            Err(error
                .with_details(serde_json::to_value(&output).unwrap_or(serde_json::Value::Null)))
        }
        (ProviderCommandOutput::Reconcile(_), _) => Err(ApiError::internal(
            "provider_rollback produced a reconcile output",
        )),
    }
}

struct PortOwnershipSink<'a> {
    state: &'a dyn ProviderStatePort,
    state_dir: &'a Path,
}

impl OwnershipSink for PortOwnershipSink<'_> {
    fn persist(&self, record: &Ownership) -> Result<(), NodError> {
        self.state.save_ownership(self.state_dir, record)
    }
}

/// Runs one reconcile or rollback command and returns the output plus an
/// optional post-run failure (failed changes during apply).
///
/// Provider plan/apply runs emit operation events with the same run id as the
/// audit entry. Rollback keeps its existing reconcile audit behavior.
pub async fn reconcile_provider(
    ctx: &OperationsContext,
    mut request: ReconcileRequest,
) -> Result<(ProviderCommandOutput, Option<ApiError>), ApiError> {
    let run_id = request.run_id.clone().unwrap_or_else(RunId::generate);
    request.run_id = Some(run_id.clone());
    let operation = if request.rollback {
        None
    } else if request.apply {
        Some(CapabilityId::ProviderApply.as_str())
    } else {
        Some(CapabilityId::ProviderPlan.as_str())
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
    let result = reconcile_provider_inner(ctx, request, events.as_ref()).await;
    if let Some(events) = &events {
        match &result {
            Ok((_, Some(error))) => events.finish(false, Some(error.to_string())),
            Ok((_, None)) => events.finish(true, None),
            Err(error) => events.finish(false, Some(error.to_string())),
        }
    }
    result
}

async fn reconcile_provider_inner(
    ctx: &OperationsContext,
    request: ReconcileRequest,
    events: Option<&OperationEvents>,
) -> Result<(ProviderCommandOutput, Option<ApiError>), ApiError> {
    let capability = if request.rollback {
        CapabilityId::ProviderRollback.as_str()
    } else if request.apply {
        CapabilityId::ProviderApply.as_str()
    } else {
        CapabilityId::ProviderPlan.as_str()
    };
    let now = now();
    let permit = ctx.authorize(capability, &[], now)?;
    let run_id = request.run_id.clone().unwrap_or_else(RunId::generate);
    let app = ctx.app()?;
    let declarations_port = app.provider_declarations()?;
    let state_port = app.provider_state()?;

    let declarations = if request.provider.is_some() {
        declarations_port
            .declarations(ctx.flake_path(), request.config.as_deref())
            .await?
    } else {
        Vec::new()
    };
    let configured = request
        .provider
        .as_deref()
        .and_then(|name| declarations.iter().find(|entry| entry.name == name));
    if !request.rollback {
        if let Some(name) = request.provider.as_deref() {
            if configured.is_none() {
                return Err(ApiError::config(format!(
                    "provider `{name}` is not declared in the fleet declaration"
                )));
            }
        }
    }

    let command_path = request
        .command
        .clone()
        .or_else(|| configured.map(|entry| entry.command.clone()))
        .ok_or_else(|| {
            ApiError::config("pass a provider name declared in the config, or --command <path>")
        })?;

    let _lock = match request.provider.as_deref() {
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

    let timeout = Duration::from_secs(configured.map(|entry| entry.timeout_secs).unwrap_or(60));
    let started = Instant::now();

    if request.rollback {
        if request.plan_hash.is_some() {
            return Err(ApiError::plan_unsupported(
                "provider rollback cannot be bound to a plan hash",
            ));
        }
        ctx.preflight_audit().await?;
        crate::governance::enforce_destructive(crate::governance::DestructiveCheck {
            capability: CapabilityId::ProviderRollback.as_str().to_string(),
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
        let name = request
            .provider
            .as_deref()
            .ok_or_else(|| ApiError::config("--rollback needs a provider name to find its plan"))?;
        let plan = state_port
            .load_plan(&request.state_dir, name)?
            .ok_or_else(|| ApiError::config(format!("no recorded plan for provider `{name}`")))?;
        let provider_factory = app.provider_factory()?;
        let report = reconcile::rollback(
            provider_factory.as_ref(),
            &command_path,
            &settings,
            &plan,
            &policy,
            &environment,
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
        let mut entry = AuditEntry::new(&report.provider, AuditOperation::reconcile(), outcome)
            .with_duration_ms(duration_ms)
            .with_actor(Some(ctx.actor()))
            .with_run_id(Some(run_id.clone()));
        if let Some(detail) = detail {
            entry = entry.with_detail(detail);
        }
        super::audit::record_strict(ctx, entry).await?;
        return Ok((
            ProviderCommandOutput::Rollback(ProviderRollbackOutput {
                provider: report.provider,
                version: report.version,
                restored: report.restored,
                refused: report.refused,
                failed: report.failed,
            }),
            None,
        ));
    }

    let desired = match &request.desired {
        Some(path) => {
            let raw = app.input_files()?.read_text(path).map_err(ApiError::from)?;
            reconcile::parse_desired(&raw)?
        }
        None => {
            let source = configured
                .and_then(|entry| entry.desired.as_ref())
                .ok_or_else(|| {
                    ApiError::config("pass --desired or declare `desired` for the provider")
                })?;
            declarations_port.resolve_desired(source)?
        }
    };

    let ownership = match request.provider.as_deref() {
        Some(name) => {
            let mut record = state_port.load_ownership(&request.state_dir, name)?;
            record.provider = name.to_string();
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
    let report = reconcile::execute_guarded_with_observer(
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
        timeout,
        guard.as_ref(),
        Some(&observer),
    )
    .await?;

    if let Some(name) = request.provider.as_deref() {
        let mut record = report.ownership.clone();
        record.provider = name.to_string();
        state_port.save_ownership(&request.state_dir, &record)?;
    }

    if request.apply && !report.inverse.is_empty() {
        state_port.save_plan(
            &request.state_dir,
            &RollbackPlan {
                provider: report.provider.clone(),
                applied_at: now_secs(),
                changes: report.inverse.clone(),
            },
        )?;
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
    let mut entry = AuditEntry::new(&report.provider, AuditOperation::reconcile(), outcome)
        .with_duration_ms(duration_ms)
        .with_actor(Some(ctx.actor()))
        .with_run_id(Some(run_id.clone()));
    if let Some(detail) = detail {
        entry = entry.with_detail(detail);
    }
    let audit_error = if request.apply {
        super::audit::record_strict(ctx, entry).await.err()
    } else {
        super::audit::record(ctx, entry).await;
        None
    };

    let output = ProviderReconcileOutput {
        provider: report.provider.clone(),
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
    Ok((ProviderCommandOutput::Reconcile(output), error))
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
    use nod_domain::ports::provider_runtime::{
        ProviderDeclaration, ProviderDeclarationPort, ProviderStatePort,
    };
    use nod_domain::ports::sync_lock::LockGuard;
    use std::sync::Arc;

    struct FakeDeclarations {
        declarations: Vec<ProviderDeclaration>,
    }

    #[async_trait]
    impl ProviderDeclarationPort for FakeDeclarations {
        async fn declarations(
            &self,
            _flake_path: &Path,
            _config: Option<&Path>,
        ) -> Result<Vec<ProviderDeclaration>, NodError> {
            Ok(self.declarations.clone())
        }

        fn resolve_desired(&self, _source: &DesiredSource) -> Result<Desired, NodError> {
            Err(NodError::config("not used"))
        }
    }

    struct FakeState;

    impl ProviderStatePort for FakeState {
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

    fn ctx_with(declarations: Vec<ProviderDeclaration>) -> OperationsContext {
        let app = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_provider_declarations(Arc::new(FakeDeclarations { declarations }))
        .with_provider_state(Arc::new(FakeState));
        OperationsContext::new(Arc::new(app), "/flake")
            .with_provider_state_dir(PathBuf::from("/tmp/nod-provider-test"))
    }

    fn declaration(name: &str, desired: Option<DesiredSource>) -> ProviderDeclaration {
        ProviderDeclaration {
            name: name.to_string(),
            command: PathBuf::from("/bin/true"),
            settings: serde_json::Value::Object(serde_json::Map::new()),
            desired,
            apply: false,
            interval_secs: 300,
            timeout_secs: 60,
            order: Default::default(),
            env: Vec::new(),
            policy: Policy::default(),
        }
    }

    #[tokio::test]
    async fn provider_status_empty_fleet_is_a_config_error() {
        let error = provider_status(&ctx_with(Vec::new()), ProviderStatusInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert_eq!(error.exit_code(), 2);
        assert!(error.to_string().contains("declares no providers"));
    }

    #[tokio::test]
    async fn provider_status_skips_a_provider_without_desired_state() {
        let output = provider_status(
            &ctx_with(vec![declaration("example", None)]),
            ProviderStatusInput::default(),
        )
        .await
        .unwrap();
        assert_eq!(output.providers.len(), 1);
        assert_eq!(output.providers[0].provider, "example");
        assert!(output.providers[0]
            .note
            .as_deref()
            .unwrap()
            .contains("no desired state"));
        assert!(output.providers[0].error.is_none());
    }

    #[tokio::test]
    async fn provider_plan_rejects_an_undeclared_provider() {
        let error = provider_plan(
            &ctx_with(vec![declaration("other", None)]),
            ProviderPlanInput {
                provider: "missing".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert!(error.to_string().contains("not declared"));
    }
    #[tokio::test]
    async fn provider_operations_are_denied_by_policy() {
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
        let error = provider_plan(
            &ctx,
            ProviderPlanInput {
                provider: "example".to_string(),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.denied");
        assert_eq!(error.exit_code(), 3);
    }
    #[tokio::test]
    async fn provider_rollback_requires_approval_when_policy_requires_it() {
        let policy = Arc::new(PolicySet::from_document(
            PolicyDocument::from_toml_str(
                r#"version = 1
default = "allow"

[[rules]]
id = "approve-provider"
actors = ["*"]
capabilities = ["provider_rollback"]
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
        let error = provider_rollback(
            &ctx,
            ProviderRollbackInput {
                provider: "example".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "policy.approval_required");
        assert_eq!(error.exit_code(), 3);
    }

    #[tokio::test]
    async fn provider_rollback_requires_a_recorded_plan_after_authorization() {
        let ctx = ctx_with(vec![declaration("example", None)]);
        let error = provider_rollback(
            &ctx,
            ProviderRollbackInput {
                provider: "example".to_string(),
                approval_id: None,
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.kind, crate::contract::ErrorKind::Config);
        assert!(error.to_string().contains("no recorded plan"), "{error}");
    }
}
