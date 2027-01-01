//! Reconciliation operations: status, plan and apply.

use std::time::Instant;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::catalog::CapabilityId;
use crate::catalog::ScopeRequirement;
use crate::contract::ApiError;
use crate::governance::policy_hosts;
use crate::operations::{validate_scope, OperationsContext};
use crate::use_cases::host_discovery::discover_hosts_with_config;
use crate::use_cases::sync_cycle::{self, SyncAuthorization};
use crate::use_cases::sync_reconciler::ReconcileMode;
use crate::use_cases::sync_status::SyncStatusUseCase;
use nod_domain::audit::AuditOperation;
use nod_domain::control::TriggerKind;
use nod_domain::errors::NodError;
use nod_domain::permit::PullPermitStatus;
use nod_domain::sync::{SyncReport, SyncStatus};
use nod_domain::time::now;

pub use crate::use_cases::sync_cycle::{record_sync_audit, select_hosts, validate_options};
use nod_domain::watch::SyncOptions;

use super::inputs::{SyncRunInput, TargetScope};

/// Input for `pull_status` (empty object).
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullStatusInput {}

/// Reads the local target-side pull permit queue and latest execution result.
pub async fn pull_status(
    ctx: &OperationsContext,
    _input: PullStatusInput,
) -> Result<PullPermitStatus, ApiError> {
    let app = ctx.app()?;
    ctx.authorize(CapabilityId::PullStatus.as_str(), &[], now())?;
    let enabled = app
        .node_config()
        .and_then(|config| config.gitops.as_ref())
        .is_some_and(|gitops| gitops.pull.enabled);
    let local_rollback_enabled = app
        .node_config()
        .is_some_and(|config| config.local_rollback_effective());
    let target_host = Some(app.system().hostname()).filter(|host| !host.is_empty());
    let mut status = match app.pull_permit_state() {
        Some(store) => match store.load().await? {
            Some(state) => state.status(enabled),
            None => PullPermitStatus {
                enabled,
                target_host,
                ..Default::default()
            },
        },
        None => PullPermitStatus {
            enabled,
            target_host,
            ..Default::default()
        },
    };
    let rollback_state = match app.local_rollback_state() {
        Some(store) => store.load().await?.unwrap_or_default(),
        None => Default::default(),
    };
    status.local_rollback = rollback_state.status(local_rollback_enabled);
    status.boot_assessment =
        crate::use_cases::boot_assessment::current_boot_assessment_status(&app).await?;
    Ok(status)
}

/// Input for `sync_status`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SyncStatusInput {
    /// Optional host scope (used when `drift` is true).
    #[serde(default)]
    pub scope: Option<TargetScope>,
    /// Compare every selected host's declared closure (never builds).
    #[serde(default)]
    pub drift: bool,
    /// Skip the remote-head check (`remote_revision` and `behind` become `None`).
    #[serde(default)]
    pub offline: bool,
}

/// Reads the reconciler's view, optionally inspecting host drift.
pub async fn sync_status(
    ctx: &OperationsContext,
    input: SyncStatusInput,
) -> Result<SyncStatus, ApiError> {
    let app = ctx.app()?;
    let mut options = ctx.sync_defaults().clone();
    options.json = false;
    options.verbose = ctx.verbose();
    if let Some(scope) = &input.scope {
        apply_scope_to_options(&mut options, scope);
    }

    let hosts = if input.drift {
        let hosts = discover_hosts_with_config(&app, ctx.flake_path(), ctx.verbose()).await?;
        let hostname = ctx.local_hostname();
        let selected = select_hosts(hosts, &options, &hostname)
            .map_err(map_selection_error)?
            .targets;
        ctx.authorize(
            CapabilityId::SyncStatus.as_str(),
            &policy_hosts(&selected),
            now(),
        )?;
        Some(selected)
    } else {
        ctx.authorize(CapabilityId::SyncStatus.as_str(), &[], now())?;
        None
    };

    let status = SyncStatusUseCase::new(app)
        .execute_with(ctx.flake_path(), &options, hosts, input.offline)
        .await?;
    Ok(status)
}

/// Runs one preview cycle (`dry_run` true).
pub async fn sync_plan(
    ctx: &OperationsContext,
    input: SyncRunInput,
) -> Result<SyncReport, ApiError> {
    let (report, error) = sync_run_inner(ctx, input, true, true).await?;
    finish_sync(report, error)
}

/// Runs one real reconciliation cycle.
pub async fn sync_apply(
    ctx: &OperationsContext,
    input: SyncRunInput,
) -> Result<SyncReport, ApiError> {
    let (report, error) = sync_run_inner(ctx, input, false, false).await?;
    finish_sync(report, error)
}

/// Converges hosts and rollout-coupled integrations to the previous verified
/// revision. With `dry_run` set in the input it only computes the rollback
/// plan and hash.
pub async fn sync_rollback(
    ctx: &OperationsContext,
    input: SyncRunInput,
) -> Result<SyncReport, ApiError> {
    let dry_run = input.dry_run;
    let (report, error) = sync_rollback_inner(ctx, input, dry_run, false).await?;
    finish_sync(report, error)
}

/// Runs one rollback convergence cycle and returns the report plus an optional
/// failure error so a human renderer can still display the report.
pub async fn sync_rollback_inner(
    ctx: &OperationsContext,
    input: SyncRunInput,
    dry_run: bool,
    plan: bool,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let mut options = input.to_sync_options(ctx.sync_defaults())?;
    options.verbose = ctx.verbose();
    run_options_inner_mode(
        ctx,
        options,
        dry_run,
        plan,
        input.plan_hash.clone(),
        input.approval_id.clone(),
        ReconcileMode::Rollback,
    )
    .await
}

/// Runs one cycle and returns the report plus an optional failure error so a
/// human renderer can still display the report.
pub async fn sync_run_inner(
    ctx: &OperationsContext,
    input: SyncRunInput,
    dry_run: bool,
    plan: bool,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    validate_scope(ScopeRequirement::Required, &input.scope)?;
    let mut options = input.to_sync_options(ctx.sync_defaults())?;
    options.verbose = ctx.verbose();
    run_options_inner_with(
        ctx,
        options,
        dry_run,
        plan,
        input.plan_hash.clone(),
        input.approval_id.clone(),
    )
    .await
}

/// Runs one cycle from already-built reconciler options (used by the CLI so
/// multi-target options survive unchanged).
pub async fn run_options_inner(
    ctx: &OperationsContext,
    options: SyncOptions,
    dry_run: bool,
    plan: bool,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    run_options_inner_with(ctx, options, dry_run, plan, None, None).await
}

/// Runs one cycle with optional plan-hash and approval inputs.
pub async fn run_options_inner_with(
    ctx: &OperationsContext,
    options: SyncOptions,
    dry_run: bool,
    plan: bool,
    plan_hash: Option<String>,
    approval_id: Option<String>,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    run_options_inner_mode(
        ctx,
        options,
        dry_run,
        plan,
        plan_hash,
        approval_id,
        ReconcileMode::Normal,
    )
    .await
}

/// Runs a CLI-built rollback cycle with optional plan hash and approval.
pub async fn run_rollback_options_with(
    ctx: &OperationsContext,
    options: SyncOptions,
    dry_run: bool,
    plan_hash: Option<String>,
    approval_id: Option<String>,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    run_options_inner_mode(
        ctx,
        options,
        dry_run,
        false,
        plan_hash,
        approval_id,
        ReconcileMode::Rollback,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_options_inner_mode(
    ctx: &OperationsContext,
    mut options: SyncOptions,
    dry_run: bool,
    plan: bool,
    plan_hash: Option<String>,
    approval_id: Option<String>,
    mode: ReconcileMode,
) -> Result<(SyncReport, Option<ApiError>), ApiError> {
    let app = ctx.app()?;
    options.json = false;
    options.verbose = ctx.verbose();
    options.once = true;
    options.dry_run = dry_run;
    options.plan = plan;
    validate_options(&options)?;

    // A preview never mutates the fleet or state, so it does not wait for the
    // running reconciler's lock. A live writer is noted instead.
    let _lock = if options.dry_run {
        if let Ok(lock) = app.sync_lock() {
            if lock.is_held(&options.state_dir) {
                tracing::warn!(
                    state_dir = %options.state_dir.display(),
                    "a reconciler is running; the preview reflects the current checkout"
                );
            }
        }
        None
    } else {
        Some(app.sync_lock()?.acquire(&options.state_dir)?)
    };

    let started = Instant::now();
    let authorization = SyncAuthorization {
        actor: ctx.actor(),
        policy: ctx.policy(),
        approvals: ctx.approvals(),
        state_dir: ctx.state_dir().to_path_buf(),
        plan_hash,
        approval_id,
    };
    let report = sync_cycle::cycle_with_authorization_and_mode(
        &app,
        ctx.flake_path(),
        &options,
        TriggerKind::Manual,
        None,
        Some(authorization),
        mode,
    )
    .await
    .map_err(map_selection_error)?;
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let audit_result = if mode == ReconcileMode::Rollback {
        sync_cycle::record_sync_audit_with_operation(
            &app,
            &report,
            Some(duration_ms),
            AuditOperation::rollback(),
        )
        .await
    } else {
        record_sync_audit(&app, &report, Some(duration_ms)).await
    };
    let audit_error = if dry_run || plan {
        if let Err(error) = audit_result {
            tracing::warn!(%error, "failed to record preview audit entry");
        }
        None
    } else {
        audit_result.err().map(ApiError::from)
    };

    let error = if let Some(reason) = &report.refused {
        Some(ApiError::from(NodError::refused(reason.clone())))
    } else {
        let failed = report
            .hosts
            .iter()
            .filter(|host| host.result.is_failure())
            .count();
        if failed > 0 || report.error.is_some() {
            let detail = report
                .error
                .clone()
                .unwrap_or_else(|| format!("{failed} host(s) failed"));
            Some(ApiError::from(NodError::deployment(format!(
                "{detail} at revision {}",
                report.revision
            ))))
        } else {
            None
        }
    };
    let error = super::audit::merge_completion_error(error, audit_error);
    Ok((report, error))
}

fn finish_sync(report: SyncReport, error: Option<ApiError>) -> Result<SyncReport, ApiError> {
    match error {
        Some(error) => {
            Err(error
                .with_details(serde_json::to_value(&report).unwrap_or(serde_json::Value::Null)))
        }
        None => Ok(report),
    }
}

fn apply_scope_to_options(options: &mut SyncOptions, scope: &TargetScope) {
    if scope.all || scope.target.as_deref() == Some("all") {
        options.all = true;
        options.targets.clear();
    } else {
        options.all = false;
        options.targets = scope.target.iter().cloned().collect();
    }
    options.tag = scope.tag.clone();
    options.role = scope.role.clone();
}

fn map_selection_error(error: NodError) -> ApiError {
    match error {
        NodError::Config { detail } if detail.contains("no target scope") => {
            ApiError::scope_required(detail)
        }
        NodError::Config { detail } if detail.contains("no host") => {
            ApiError::scope_unknown_host(detail)
        }
        other => ApiError::from(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::host::HostEntity;

    fn options() -> SyncOptions {
        SyncOptions {
            interval_secs: 60,
            ..Default::default()
        }
    }

    #[test]
    fn a_missing_scope_is_a_configuration_error() {
        let hosts = vec![HostEntity::new("atlas", "10.0.0.8", false)];
        let error = select_hosts(hosts, &options(), "atlas").unwrap_err();
        assert!(
            error.to_string().contains("no target scope"),
            "got: {error}"
        );
    }

    #[test]
    fn several_targets_are_unioned_without_duplicates() {
        let hosts = vec![
            HostEntity::new("atlas", "10.0.0.8", false),
            HostEntity::new("boreas", "10.0.0.9", false),
        ];
        let mut options = options();
        options.targets = vec!["atlas".into(), "a*".into()];
        let selected = select_hosts(hosts, &options, "atlas").unwrap();
        assert_eq!(selected.targets.len(), 1);
        assert_eq!(selected.targets[0].name, "atlas");
    }

    #[test]
    fn an_unknown_target_is_named_in_the_error() {
        let hosts = vec![HostEntity::new("atlas", "10.0.0.8", false)];
        let mut options = options();
        options.targets = vec!["missing".into()];
        let error = select_hosts(hosts, &options, "atlas").unwrap_err();
        assert!(error.to_string().contains("missing"), "got: {error}");
    }

    #[test]
    fn options_are_validated_before_any_work() {
        let mut too_fast = options();
        too_fast.interval_secs = 5;
        assert!(validate_options(&too_fast).is_err());

        let mut too_jittery = options();
        too_jittery.jitter_percent = 80;
        assert!(validate_options(&too_jittery).is_err());
    }

    #[test]
    fn sync_scope_filters_by_open_roles_case_insensitively() {
        let mut cache = HostEntity::new("cache-01", "10.0.0.5", false);
        cache.roles = vec!["cache".to_string(), "gpu-builder".to_string()];
        let atlas = HostEntity::new("atlas", "10.0.0.8", false);

        let mut everything = options();
        everything.all = true;
        everything.role = Some("GPU-BUILDER".to_string());
        let selected = select_hosts(vec![cache.clone(), atlas], &everything, "atlas").unwrap();
        assert_eq!(selected.targets.len(), 1);
        assert_eq!(selected.targets[0].name, "cache-01");

        let mut explicit = options();
        explicit.targets = vec!["cache-01".to_string()];
        let error = select_hosts(
            vec![HostEntity::new("atlas", "10.0.0.8", false)],
            &explicit,
            "atlas",
        )
        .unwrap_err();
        assert!(error.to_string().contains("cache-01"), "got: {error}");
    }
}

#[cfg(test)]
mod operation_tests {
    use super::*;
    use crate::context::AppContext;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::audit::{AuditEntry, AuditOperation};
    use nod_domain::config::{FleetDefaults, HostAvailability, HostOverrides};
    use nod_domain::control::ScopeSummary;
    use nod_domain::health::HealthVerdict;
    use nod_domain::host::HostEntity;
    use nod_domain::node_config::{GitOpsConfig, GitOpsPullAction, GitOpsPullConfig};
    use nod_domain::permit::{
        PullPermitExecutionRecord, PullPermitExecutionStatus, PullPermitState,
    };
    use nod_domain::ports::audit_store::AuditStorePort;
    use nod_domain::ports::config_store::ConfigStorePort;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::git::GitPort;
    use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
    use nod_domain::ports::pull_permit::PullPermitStatePort;
    use nod_domain::ports::sync_state::SyncStatePort;
    use nod_domain::rollout::{
        GitOpsHostRollout, GitOpsHostRolloutState, GitOpsIntegrationRollout,
        GitOpsIntegrationRolloutState, GitOpsRolloutPhase, GitOpsRolloutState,
    };
    use nod_domain::sync::{HostCondition, HostMemory, SyncHostReport, SyncHostResult, SyncState};
    use nod_domain::time::{from_unix_secs, now};
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    mock! {
        Git {}
        #[async_trait]
        impl GitPort for Git {
            async fn is_dirty(&self, repo: &Path) -> Result<bool, NodError>;
            async fn local_head(&self, repo: &Path) -> Result<String, NodError>;
            async fn remote_head(&self, repo: &Path, remote: &str, branch: &str) -> Result<String, NodError>;
            async fn fetch(&self, repo: &Path, remote: &str, branch: &str) -> Result<(), NodError>;
            async fn fast_forward(&self, repo: &Path, remote: &str, branch: &str) -> Result<String, NodError>;
            async fn is_ancestor(&self, repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, NodError>;
            async fn verify_signature(&self, repo: &Path, rev: &str) -> Result<bool, NodError>;
        }
    }

    mock! {
        State {}
        #[async_trait]
        impl SyncStatePort for State {
            async fn load(&self) -> Result<Option<SyncState>, NodError>;
            async fn save(&self, state: &SyncState) -> Result<(), NodError>;
        }
    }

    mock! {
        Evaluator {}
        #[async_trait]
        impl EvaluatorPort for Evaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a nod_domain::host::BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

    mock! {
        Deployer {}
        #[async_trait]
        impl DeployerPort for Deployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<nod_domain::health::DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
        }
    }

    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
    }

    #[async_trait]
    impl AuditStorePort for RecordingAudit {
        async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
            self.entries.lock().unwrap().push(entry);
            Ok(())
        }

        async fn entries(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(Vec::new())
        }
    }

    fn state_with_history() -> SyncState {
        let mut state = SyncState::new("origin/main", "main");
        state.last_applied_rev = Some("abc".to_string());
        state.last_verified_rev = Some("abc".to_string());
        state.verified_at = Some(1_700_000_000);
        state.saved_at = Some(1_700_000_100);
        state.hosts.insert(
            "atlas".to_string(),
            HostMemory {
                condition: HostCondition::Offline {
                    since: 1_700_000_000,
                    attempts: 2,
                    next_probe_at: 1_700_000_060,
                },
                last_seen: 0,
                health: Some(HealthVerdict::Healthy),
                health_at: Some(1_700_000_050),
            },
        );
        state
    }

    fn sync_ctx(git: MockGit, state: MockState) -> OperationsContext {
        let app = AppContext::new(
            Arc::new(MockEvaluator::new()),
            Arc::new(MockDeployer::new()),
            Arc::new(MockDeployer::new()),
        )
        .with_git_port(Arc::new(git))
        .with_sync_state(Arc::new(state));
        OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
            remote: "origin".to_string(),
            branch: "main".to_string(),
            state_dir: PathBuf::from("/tmp/nod-test-state"),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn sync_status_offline_skips_remote_head_and_uses_timestamps() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head().times(0);

        let state = state_with_history();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));

        let ctx = sync_ctx(git, store);
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: None,
                drift: false,
                offline: true,
            },
        )
        .await
        .unwrap();

        assert_eq!(status.remote_revision, None);
        assert_eq!(status.behind, None);
        assert_eq!(status.verified_at, Some(from_unix_secs(1_700_000_000)));
        assert_eq!(status.observed_at, Some(from_unix_secs(1_700_000_100)));
        assert_eq!(
            status.conditions[0].since,
            Some(from_unix_secs(1_700_000_000))
        );
        let json = serde_json::to_string(&status).unwrap();
        assert!(
            json.contains("\"verified_at\":\"2023-11-14T22:13:20"),
            "got: {json}"
        );
        assert!(
            json.contains("\"observed_at\":\"2023-11-14T22:15:00"),
            "got: {json}"
        );
    }

    #[tokio::test]
    async fn sync_status_online_compares_remote_head() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("def".to_string()));

        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));

        let ctx = sync_ctx(git, store);
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: None,
                drift: false,
                offline: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(status.remote_revision.as_deref(), Some("def"));
        assert_eq!(status.behind, Some(true));
    }

    #[tokio::test]
    async fn sync_rollback_requires_a_scope() {
        let error = sync_rollback_inner(
            &OperationsContext::bare("/repo"),
            SyncRunInput::default(),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "scope.required");
        assert_eq!(error.exit_code(), 2);
    }

    #[tokio::test]
    async fn sync_plan_requires_a_scope() {
        let error = sync_run_inner(
            &OperationsContext::bare("/repo"),
            SyncRunInput::default(),
            true,
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(error.body.code, "scope.required");
        assert_eq!(error.exit_code(), 2);
    }

    #[tokio::test]
    async fn sync_audit_records_rich_entries() {
        let audit = Arc::new(RecordingAudit {
            entries: Mutex::new(Vec::new()),
        });
        let app = AppContext::new(
            Arc::new(MockEvaluator::new()),
            Arc::new(MockDeployer::new()),
            Arc::new(MockDeployer::new()),
        )
        .with_audit_store(audit.clone());
        let report = SyncReport {
            revision: "abc".to_string(),
            previous_revision: None,
            applied: true,
            verified: true,
            hosts: vec![
                SyncHostReport::new("atlas", SyncHostResult::Deployed).with_detail("activated"),
                SyncHostReport::new("boreas", SyncHostResult::Unchanged),
            ],
            refused: None,
            error: None,
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: None,
            gitops_plan: None,
            integrations: Default::default(),
            fetch_ms: None,
            evaluate_ms: None,
            deploy_ms: None,
            total_ms: None,
        };
        record_sync_audit(&app, &report, Some(42)).await.unwrap();
        let entries = audit.entries.lock().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host, "atlas");
        assert_eq!(entries[0].operation, AuditOperation::sync());
        assert_eq!(entries[0].outcome, "deployed");
        assert_eq!(entries[0].revision.as_deref(), Some("abc"));
        assert_eq!(entries[0].duration_ms, Some(42));
        assert_eq!(entries[0].detail.as_deref(), Some("activated"));
        assert_eq!(entries[1].outcome, "unchanged");
    }

    #[tokio::test]
    async fn sync_status_drift_converts_health_at_to_timestamp() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head().times(0);

        let state = state_with_history();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));

        let mut eval = MockEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("atlas", "10.0.0.8", false)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/new")));
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));

        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockDeployer::new()),
            Arc::new(remote),
        )
        .with_git_port(Arc::new(git))
        .with_sync_state(Arc::new(store));
        let ctx = OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
            state_dir: PathBuf::from("/tmp/nod-test-state"),
            ..Default::default()
        });
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: Some(TargetScope {
                    all: true,
                    ..Default::default()
                }),
                drift: true,
                offline: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(status.hosts.len(), 1);
        assert_eq!(
            status.hosts[0].health_at,
            Some(from_unix_secs(1_700_000_050))
        );
        assert_eq!(status.hosts[0].health, Some(HealthVerdict::Healthy));
        let json = serde_json::to_string(&status).unwrap();
        assert!(
            json.contains("\"health_at\":\"2023-11-14T22:14:10Z\""),
            "got: {json}"
        );
    }

    #[tokio::test]
    async fn sync_status_drift_surfaces_reachability_details_in_dto_and_json() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head().times(0);

        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));

        let mut eval = MockEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("atlas", "10.0.0.8", false),
                HostEntity::new("boreas", "10.0.0.9", false),
                HostEntity::new("cinder", "10.0.0.10", false),
            ])
        });
        eval.expect_build_toplevel().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .returning(|host| match host.name.as_str() {
                "atlas" => Err(NodError::transport(
                    "transport.unavailable",
                    "peer did not answer",
                )),
                "boreas" => Err(NodError::auth("Permission denied (publickey)")),
                _ => Ok(false),
            });
        remote.expect_current_closure().times(0);

        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockDeployer::new()),
            Arc::new(remote),
        )
        .with_git_port(Arc::new(git))
        .with_sync_state(Arc::new(store));
        let ctx = OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
            state_dir: PathBuf::from("/tmp/nod-test-state"),
            ..Default::default()
        });
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: Some(TargetScope {
                    all: true,
                    ..Default::default()
                }),
                drift: true,
                offline: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(status.hosts.len(), 3);
        let atlas = &status.hosts[0];
        assert_eq!(atlas.host, "atlas");
        assert!(atlas.unreachable);
        assert!(atlas.error.is_none());
        assert!(atlas
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("transport error: peer did not answer")));
        let boreas = &status.hosts[1];
        assert_eq!(boreas.host, "boreas");
        assert!(boreas.unreachable);
        assert!(boreas.error.is_none());
        assert_eq!(
            boreas.detail.as_deref(),
            Some("Permission denied (publickey)")
        );
        let cinder = &status.hosts[2];
        assert_eq!(cinder.host, "cinder");
        assert!(cinder.unreachable);
        assert!(cinder.error.is_none());
        assert!(cinder.detail.is_none());

        let json = serde_json::to_string(&status).unwrap();
        assert!(
            json.contains("\"detail\":\"transport error: peer did not answer\""),
            "got: {json}"
        );
        assert!(
            json.contains("\"detail\":\"Permission denied (publickey)\""),
            "got: {json}"
        );
    }

    #[tokio::test]
    async fn sync_status_marks_intermittent_pending_and_always_on_blocking() {
        for (availability, expected_pending) in [
            (nod_domain::config::HostAvailability::Intermittent, true),
            (nod_domain::config::HostAvailability::AlwaysOn, false),
        ] {
            let mut git = MockGit::new();
            git.expect_local_head().returning(|_| Ok("abc".to_string()));
            git.expect_remote_head().times(0);

            let state = state_with_history();
            let mut store = MockState::new();
            store
                .expect_load()
                .returning(move || Ok(Some(state.clone())));

            let mut host = HostEntity::new("atlas", "10.0.0.8", false);
            host.nod_config.availability = availability;
            let mut eval = MockEvaluator::new();
            eval.expect_discover_hosts()
                .returning(move |_, _| Ok(vec![host.clone()]));
            eval.expect_build_toplevel().times(0);
            let mut remote = MockDeployer::new();
            remote.expect_check_reachability().returning(|_| Ok(false));
            remote.expect_current_closure().times(0);

            let app = AppContext::new(
                Arc::new(eval),
                Arc::new(MockDeployer::new()),
                Arc::new(remote),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store));
            let ctx =
                OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
                    state_dir: PathBuf::from("/tmp/nod-test-state"),
                    ..Default::default()
                });
            let status = sync_status(
                &ctx,
                SyncStatusInput {
                    scope: Some(TargetScope {
                        all: true,
                        ..Default::default()
                    }),
                    drift: true,
                    offline: true,
                },
            )
            .await
            .unwrap();
            assert_eq!(status.hosts.len(), 1);
            assert_eq!(status.hosts[0].availability, availability);
            assert!(status.hosts[0].unreachable);
            assert_eq!(status.hosts[0].pending, expected_pending);
            assert_eq!(status.conditions.len(), 1);
            assert_eq!(status.conditions[0].availability, Some(availability));
            assert_eq!(status.conditions[0].pending, expected_pending);
            assert_eq!(status.conditions[0].label, "gone");
        }
    }

    struct AvailabilityConfigStore;

    #[async_trait]
    impl ConfigStorePort for AvailabilityConfigStore {
        async fn host_overrides(&self, _name: &str) -> Result<HostOverrides, NodError> {
            Ok(HostOverrides::default())
        }

        async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError> {
            Ok(FleetDefaults::default())
        }

        async fn apply_to(&self, mut host: HostEntity) -> Result<HostEntity, NodError> {
            if host.name == "atlas" {
                host.nod_config.availability = HostAvailability::Intermittent;
            }
            Ok(host)
        }
    }

    #[tokio::test]
    async fn sync_status_drift_applies_config_store_availability_override() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head().times(0);

        let state = state_with_history();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));

        let mut eval = MockEvaluator::new();
        // Flake metadata leaves availability at the always-on default; only
        // the config store override makes atlas intermittent.
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("atlas", "10.0.0.8", false)]));
        eval.expect_build_toplevel().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(false));
        remote.expect_current_closure().times(0);

        let app = AppContext::new(
            Arc::new(eval),
            Arc::new(MockDeployer::new()),
            Arc::new(remote),
        )
        .with_git_port(Arc::new(git))
        .with_sync_state(Arc::new(store))
        .with_config_store(Arc::new(AvailabilityConfigStore));
        let ctx = OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
            state_dir: PathBuf::from("/tmp/nod-test-state"),
            ..Default::default()
        });
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: Some(TargetScope {
                    all: true,
                    ..Default::default()
                }),
                drift: true,
                offline: true,
            },
        )
        .await
        .unwrap();
        assert_eq!(status.hosts.len(), 1);
        assert_eq!(status.hosts[0].availability, HostAvailability::Intermittent);
        assert!(status.hosts[0].pending);
        assert_eq!(status.conditions.len(), 1);
        assert_eq!(
            status.conditions[0].availability,
            Some(HostAvailability::Intermittent)
        );
        assert!(status.conditions[0].pending);
    }

    struct MemoryRollout {
        state: GitOpsRolloutState,
    }

    #[async_trait]
    impl GitOpsRolloutStatePort for MemoryRollout {
        async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
            Ok(Some(self.state.clone()))
        }
        async fn save(&self, _: &GitOpsRolloutState) -> Result<(), NodError> {
            Ok(())
        }
        async fn reset(&self) -> Result<(), NodError> {
            Ok(())
        }
    }

    struct MemoryPull {
        state: PullPermitState,
    }

    #[async_trait]
    impl PullPermitStatePort for MemoryPull {
        async fn load(&self) -> Result<Option<PullPermitState>, NodError> {
            Ok(Some(self.state.clone()))
        }
        async fn save(&self, _: &PullPermitState) -> Result<(), NodError> {
            Ok(())
        }
    }

    fn rollout_status_fixture() -> GitOpsRolloutState {
        let stamp = now();
        GitOpsRolloutState {
            schema_version: nod_domain::rollout::GITOPS_ROLLOUT_SCHEMA_VERSION,
            revision: "abc".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            scope: ScopeSummary {
                targets: vec!["atlas".into()],
                all: false,
                tag: None,
                role: None,
            },
            authority_epoch: 3,
            phase: GitOpsRolloutPhase::Activating,
            wave_index: 1,
            build_groups: Vec::new(),
            build_results: Default::default(),
            hosts: std::collections::BTreeMap::from([(
                "atlas".into(),
                GitOpsHostRollout {
                    host: "atlas".into(),
                    state: GitOpsHostRolloutState::Pending,
                    current_closure: None,
                    current_closure_digest: None,
                    current_store_sources: Vec::new(),
                    target_closure: Some("/nix/store/new".into()),
                    detail: None,
                    health: None,
                    last_permit_sequence: 2,
                },
            )]),
            integrations: std::collections::BTreeMap::from([(
                "cloudflare".into(),
                GitOpsIntegrationRollout {
                    name: "cloudflare".into(),
                    phase: nod_domain::gitops::GitOpsIntegrationPhase::BeforeHosts,
                    state: GitOpsIntegrationRolloutState::Succeeded,
                    revision: "abc".into(),
                    plan_hash: Some("sha256:plan".into()),
                    failure_policy: nod_domain::provider::IntegrationFailurePolicy::Abort,
                    detail: None,
                    started_at: Some(stamp),
                    finished_at: Some(stamp),
                    updated_at: Some(stamp),
                    applied: 1,
                    planned: 1,
                },
            )]),
            pending_permits: Default::default(),
            waves: vec![vec!["atlas".into()], vec!["atlas".into()]],
            plan: None,
            last_error: None,
            started_at: stamp,
            updated_at: stamp,
        }
    }

    fn pull_status_fixture() -> PullPermitState {
        let stamp = now();
        let mut state = PullPermitState::new("atlas");
        state.authority_epoch = 2;
        state.last_sequence = 1;
        state.executed_permit_ids = vec!["p-1".into()];
        state.results.push(PullPermitExecutionRecord {
            permit_id: "p-1".into(),
            sequence: 1,
            action: GitOpsPullAction::Switch,
            authority_epoch: 2,
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            target_host: "atlas".into(),
            expected_closure: "/nix/store/new".into(),
            status: PullPermitExecutionStatus::Succeeded,
            stage: "completed".into(),
            detail: None,
            health: Some(HealthVerdict::Healthy),
            findings: Vec::new(),
            local_rollback: None,
            finished_at: stamp,
            duration_ms: Some(5),
        });
        state
    }

    #[tokio::test]
    async fn sync_status_includes_rollout_and_pull_state() {
        let mut git = MockGit::new();
        git.expect_local_head().returning(|_| Ok("abc".to_string()));
        git.expect_remote_head().times(0);
        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));
        let config = nod_domain::node_config::NodeConfig {
            gitops: Some(GitOpsConfig {
                pull: GitOpsPullConfig {
                    enabled: true,
                    actions: vec![GitOpsPullAction::Switch],
                    local_rollback: Some(false),
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let app = AppContext::new(
            Arc::new(MockEvaluator::new()),
            Arc::new(MockDeployer::new()),
            Arc::new(MockDeployer::new()),
        )
        .with_git_port(Arc::new(git))
        .with_sync_state(Arc::new(store))
        .with_node_config(config)
        .with_gitops_rollout(Arc::new(MemoryRollout {
            state: rollout_status_fixture(),
        }))
        .with_pull_permit_state(Arc::new(MemoryPull {
            state: pull_status_fixture(),
        }));
        let ctx = OperationsContext::new(Arc::new(app), "/repo").with_sync_defaults(SyncOptions {
            state_dir: PathBuf::from("/tmp/nod-test-state"),
            ..Default::default()
        });
        let status = sync_status(
            &ctx,
            SyncStatusInput {
                scope: None,
                drift: false,
                offline: true,
            },
        )
        .await
        .unwrap();
        let rollout = status.rollout.as_ref().expect("rollout status");
        assert_eq!(rollout.revision, "abc");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Activating);
        assert_eq!(rollout.wave_index, 1);
        assert_eq!(rollout.authority_epoch, 3);
        assert_eq!(rollout.hosts["atlas"].last_permit_sequence, 2);
        assert_eq!(
            rollout.integrations["cloudflare"].state,
            GitOpsIntegrationRolloutState::Succeeded
        );
        assert_eq!(
            rollout.integrations["cloudflare"].plan_hash.as_deref(),
            Some("sha256:plan")
        );
        let pull = status.pull.as_ref().expect("pull status");
        assert!(pull.enabled);
        assert_eq!(pull.target_host.as_deref(), Some("atlas"));
        assert_eq!(pull.authority_epoch, 2);
        assert_eq!(pull.last_sequence, 1);
        assert_eq!(pull.executed_count, 1);
        assert_eq!(
            pull.latest_result.as_ref().unwrap().status,
            PullPermitExecutionStatus::Succeeded
        );
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["rollout"]["phase"], "activating");
        assert_eq!(
            json["rollout"]["integrations"]["cloudflare"]["state"],
            "succeeded"
        );
        assert_eq!(json["pull"]["executed_count"], 1);
    }

    #[tokio::test]
    async fn pull_status_operation_reads_local_private_queue() {
        let config = nod_domain::node_config::NodeConfig {
            gitops: Some(GitOpsConfig {
                pull: GitOpsPullConfig {
                    enabled: true,
                    actions: vec![GitOpsPullAction::Switch],
                    local_rollback: Some(false),
                },
                ..Default::default()
            }),
            ..Default::default()
        };
        let app = AppContext::new(
            Arc::new(MockEvaluator::new()),
            Arc::new(MockDeployer::new()),
            Arc::new(MockDeployer::new()),
        )
        .with_node_config(config)
        .with_pull_permit_state(Arc::new(MemoryPull {
            state: pull_status_fixture(),
        }));
        let ctx = OperationsContext::new(Arc::new(app), "/repo");
        let status = pull_status(&ctx, PullStatusInput {}).await.unwrap();
        assert!(status.enabled);
        assert_eq!(status.target_host.as_deref(), Some("atlas"));
        assert_eq!(status.executed_count, 1);
        assert_eq!(status.latest_result.as_ref().unwrap().permit_id, "p-1");
    }
}
