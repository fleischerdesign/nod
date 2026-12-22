//! Application-layer sync cycle orchestration shared by the CLI operations
//! and the daemon runtime (ADR-028).
//!
//! Keeping selection, option validation, the cycle call and audit recording
//! here means the daemon runtime never imports presentation code.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::selection::TargetSelection;
use crate::application::use_cases::sync_reconciler::SyncReconcilerUseCase;
use crate::domain::actor::Actor;
use crate::domain::audit::{AuditEntry, AuditOperation};
use crate::domain::control::TriggerKind;
use crate::domain::errors::NodError;
use crate::domain::event::{CycleId, RunId};
use crate::domain::governance::PolicySet;
use crate::domain::host::{HostEntity, TargetKind};
use crate::domain::ports::approval_store::ApprovalStorePort;
use crate::domain::sync::{SyncHostResult, SyncReport};
use crate::domain::watch::SyncOptions;

/// Governance context passed from an operation into one sync cycle.
#[derive(Clone)]
pub struct SyncAuthorization {
    /// Authenticated actor invoking the operation.
    pub actor: Actor,
    /// Active policy document, when loaded.
    pub policy: Option<Arc<PolicySet>>,
    /// Approval store, when bound.
    pub approvals: Option<Arc<dyn ApprovalStorePort>>,
    /// Shared state directory for approvals.
    pub state_dir: PathBuf,
    /// Caller-supplied plan hash for `sync_apply`.
    pub plan_hash: Option<String>,
    /// Caller-supplied approval id for `sync_apply`.
    pub approval_id: Option<String>,
}

impl SyncAuthorization {
    /// Builds a default authorization from the application context (used by
    /// daemon sweeps and direct use-case callers).
    pub fn from_app(ctx: &AppContext) -> Self {
        Self {
            actor: ctx.actor().unwrap_or_default(),
            policy: ctx.policy(),
            approvals: ctx.approvals(),
            state_dir: ctx
                .state_dir()
                .unwrap_or_else(crate::application::operations::default_state_dir),
            plan_hash: None,
            approval_id: None,
        }
    }
}

/// Runs one cycle over the lazily selected host set.
pub async fn cycle(
    ctx: &Arc<AppContext>,
    flake_path: &Path,
    options: &SyncOptions,
    trigger: TriggerKind,
    cycle_id: Option<CycleId>,
) -> Result<SyncReport, NodError> {
    cycle_with_authorization(ctx, flake_path, options, trigger, cycle_id, None).await
}

/// Runs one cycle with explicit operation governance (plan hash/approval and
/// policy actor/policy from the calling operation).
pub async fn cycle_with_authorization(
    ctx: &Arc<AppContext>,
    flake_path: &Path,
    options: &SyncOptions,
    trigger: TriggerKind,
    cycle_id: Option<CycleId>,
    authorization: Option<SyncAuthorization>,
) -> Result<SyncReport, NodError> {
    let hostname = hostname::get()
        .map(|host| host.to_string_lossy().to_string())
        .unwrap_or_default();
    let flake = flake_path.to_path_buf();
    let selection_ctx = ctx.clone();
    let selection_options = options.clone();

    let mut use_case = SyncReconcilerUseCase::new(ctx.clone());
    if let Some(authorization) = authorization {
        use_case = use_case.with_authorization(authorization);
    }
    use_case
        .reconcile_once_with_trigger(flake_path, options, trigger, cycle_id, || {
            let sel_ctx = selection_ctx.clone();
            let sel_options = selection_options.clone();
            let sel_flake = flake.clone();
            let hostname = hostname.clone();
            async move {
                let hosts = sel_ctx
                    .evaluator()
                    .discover_hosts_degraded(&sel_flake, sel_options.verbose)
                    .await?;
                select_hosts(hosts, &sel_options, &hostname)
            }
        })
        .await
}

/// Resolves the requested scope into a host list.
///
/// There is no implicit scope: `--all`, at least one target, or tag/role
/// filters must name the fleet explicitly (ADR-028).
pub fn select_hosts(
    mut hosts: Vec<HostEntity>,
    options: &SyncOptions,
    local_hostname: &str,
) -> Result<Vec<HostEntity>, NodError> {
    hosts.retain(|host| host.target_kind == TargetKind::Nixos);
    let mut selected = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |host: HostEntity| {
        if seen.insert(host.name.clone()) {
            selected.push(host);
        }
    };

    if options.all {
        for host in hosts {
            push(host);
        }
    } else if options.targets.is_empty() {
        return Err(NodError::config(
            "no target scope: pass --target/--all or set [sync].targets",
        ));
    } else {
        for target in &options.targets {
            let matched = TargetSelection::select(
                hosts.clone(),
                Some(target.as_str()),
                None,
                None,
                target == "all",
                local_hostname,
            );
            if matched.is_empty() {
                return Err(NodError::config(format!(
                    "no host matches target '{target}'"
                )));
            }
            for host in matched {
                push(host);
            }
        }
    }

    if let Some(tag) = &options.tag {
        selected.retain(|host| host.has_tag(tag));
    }
    if let Some(role) = &options.role {
        selected.retain(|host| host.matches_role(role));
    }

    if selected.is_empty() {
        return Err(NodError::config("no hosts matched the selection"));
    }

    Ok(selected)
}

/// Rejects option combinations that cannot mean anything useful.
pub fn validate_options(options: &SyncOptions) -> Result<(), NodError> {
    if options.interval_secs < 15 {
        return Err(NodError::config(
            "--interval must be at least 15 seconds (ADR-028)",
        ));
    }
    if options.gate_interval_secs > 0 && options.gate_interval_secs < 5 {
        return Err(NodError::config(
            "--gate-interval must be 0 (off) or at least 5 seconds",
        ));
    }
    if options.jitter_percent > 50 {
        return Err(NodError::config("--jitter must be at most 50 percent"));
    }
    if options.concurrency == 0 {
        return Err(NodError::config("--concurrency must be at least 1"));
    }
    if options.offline_backoff_secs == 0 {
        return Err(NodError::config(
            "--offline-backoff must be at least 1 second",
        ));
    }
    if options.offline_backoff_max_secs < options.offline_backoff_secs {
        return Err(NodError::config(
            "--offline-backoff-max must not be smaller than --offline-backoff",
        ));
    }
    Ok(())
}

/// Records one audit entry per host outcome for a sync cycle. Returns the
/// first append failure, when any.
pub async fn record_sync_audit(
    app: &AppContext,
    report: &SyncReport,
    duration_ms: Option<u64>,
) -> Result<(), NodError> {
    let Ok(store) = app.audit_store() else {
        return Ok(());
    };
    let run_id = RunId::generate();
    let fallback_duration_ms = duration_ms.or(report.total_ms);
    let mut first_error = None;
    for host in &report.hosts {
        let outcome = match host.result {
            SyncHostResult::Deployed => "deployed",
            SyncHostResult::Unchanged => "unchanged",
            SyncHostResult::RolledBack => "rolled_back",
            SyncHostResult::Failed => "failed",
            SyncHostResult::Unreachable => "unreachable",
            SyncHostResult::Skipped => "skipped",
        };
        let mut entry = AuditEntry::new(&host.host, AuditOperation::Sync, outcome)
            .with_revision(report.revision.clone())
            .with_actor(app.actor())
            .with_run_id(Some(run_id.clone()));
        if let Some(duration_ms) = host.duration_ms.or(fallback_duration_ms) {
            entry = entry.with_duration_ms(duration_ms);
        }
        if let Some(detail) = &host.detail {
            entry = entry.with_detail(detail.clone());
        }
        if let Err(error) = store.record(entry).await {
            tracing::warn!(host = %host.host, %error, "failed to record audit entry");
            if first_error.is_none() {
                first_error = Some(error);
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "atlas");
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
    fn agentless_targets_are_not_part_of_the_sync_scope() {
        let mut agentless = HostEntity::new("cloudflare", "api.cloudflare.com", false);
        agentless.target_kind = TargetKind::Agentless;
        let nixos = HostEntity::new("atlas", "10.0.0.8", false);

        let mut everything = options();
        everything.all = true;
        let selected = select_hosts(vec![agentless.clone(), nixos], &everything, "atlas").unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "atlas");

        let mut explicit = options();
        explicit.targets = vec!["cloudflare".to_string()];
        let error = select_hosts(vec![agentless], &explicit, "atlas").unwrap_err();
        assert!(error.to_string().contains("cloudflare"), "got: {error}");
    }
}
