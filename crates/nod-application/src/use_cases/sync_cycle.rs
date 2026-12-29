//! Application-layer sync cycle orchestration shared by the CLI operations
//! and the daemon runtime (ADR-028).
//!
//! Keeping selection, option validation, the cycle call and audit recording
//! here means the daemon runtime never imports presentation code.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::AppContext;
use crate::selection::{HostSelection, TargetSelection};
use crate::use_cases::host_discovery::discover_hosts_with_config;
use crate::use_cases::sync_reconciler::{ReconcileMode, SyncReconcilerUseCase};
use nod_domain::actor::Actor;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::control::TriggerKind;
use nod_domain::errors::NodError;
use nod_domain::event::{CycleId, RunId};
use nod_domain::governance::PolicySet;
use nod_domain::host::HostEntity;
use nod_domain::ports::approval_store::ApprovalStorePort;
use nod_domain::sync::{SyncHostResult, SyncReport};
use nod_domain::watch::SyncOptions;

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
            state_dir: ctx.state_dir().unwrap_or_else(|| ctx.system().state_dir()),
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
    cycle_with_authorization_and_mode(
        ctx,
        flake_path,
        options,
        trigger,
        cycle_id,
        authorization,
        ReconcileMode::Normal,
    )
    .await
}

/// Runs one cycle with an explicit reconciliation mode (normal tracking or
/// rollback convergence).
#[allow(clippy::too_many_arguments)]
pub async fn cycle_with_authorization_and_mode(
    ctx: &Arc<AppContext>,
    flake_path: &Path,
    options: &SyncOptions,
    trigger: TriggerKind,
    cycle_id: Option<CycleId>,
    authorization: Option<SyncAuthorization>,
    mode: ReconcileMode,
) -> Result<SyncReport, NodError> {
    let mut options = options.clone();
    options.normalize_scope()?;
    let options = &options;
    let hostname = ctx.system().hostname();
    let flake = flake_path.to_path_buf();
    let selection_ctx = ctx.clone();
    let selection_options = options.clone();

    let mut use_case = SyncReconcilerUseCase::new(ctx.clone()).with_mode(mode);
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
                let hosts =
                    discover_hosts_with_config(&sel_ctx, &sel_flake, sel_options.verbose).await?;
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
    hosts: Vec<HostEntity>,
    options: &SyncOptions,
    local_hostname: &str,
) -> Result<HostSelection, NodError> {
    let inventory = hosts.clone();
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
    } else if !options.targets.is_empty() {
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
    } else if options.tag.is_some() || options.role.is_some() {
        for host in hosts {
            push(host);
        }
    } else {
        return Err(NodError::config(
            "no target scope: pass --target/--all/--tag/--role or set [gitops] scope",
        ));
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

    Ok(HostSelection {
        targets: selected,
        inventory,
    })
}

/// Rejects option combinations that cannot mean anything useful.
pub fn validate_options(options: &SyncOptions) -> Result<(), NodError> {
    let mut normalized = options.clone();
    normalized.normalize_scope()?;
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
    record_sync_audit_with_operation(app, report, duration_ms, AuditOperation::sync()).await
}

/// Like [`record_sync_audit`] with an explicit audit operation (rollback uses
/// the rollback operation).
pub async fn record_sync_audit_with_operation(
    app: &AppContext,
    report: &SyncReport,
    duration_ms: Option<u64>,
    operation: AuditOperation,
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
        let mut entry = AuditEntry::new(&host.host, operation.clone(), outcome)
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
        assert_eq!(selected.targets.len(), 1);
        assert_eq!(selected.targets[0].name, "atlas");
        assert_eq!(selected.inventory.len(), 2);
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
    fn tag_and_role_only_scopes_select_over_all_hosts() {
        let mut hosts = vec![
            HostEntity::new("atlas", "10.0.0.8", false),
            HostEntity::new("boreas", "10.0.0.9", false),
        ];
        hosts[0].tags.push("prod".into());
        hosts[1].tags.push("staging".into());
        let mut tag_options = options();
        tag_options.tag = Some("prod".into());
        let selected = select_hosts(hosts.clone(), &tag_options, "atlas").unwrap();
        assert_eq!(selected.targets.len(), 1);
        assert_eq!(selected.targets[0].name, "atlas");

        let mut options = options();
        options.role = Some("edge".into());
        hosts[1].roles.push("edge".into());
        let selected = select_hosts(hosts, &options, "atlas").unwrap();
        assert_eq!(selected.targets.len(), 1);
        assert_eq!(selected.targets[0].name, "boreas");
    }

    #[test]
    fn targets_all_normalizes_and_ambiguous_mixes_are_rejected() {
        let mut options = options();
        options.targets = vec!["all".into()];
        options.normalize_scope().unwrap();
        assert!(options.all);
        assert!(options.targets.is_empty());

        let mut mixed = SyncOptions {
            all: true,
            targets: vec!["atlas".into()],
            ..Default::default()
        };
        assert!(mixed.normalize_scope().is_err());
        let mut mixed = SyncOptions {
            targets: vec!["all".into(), "atlas".into()],
            ..Default::default()
        };
        assert!(mixed.normalize_scope().is_err());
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
}
