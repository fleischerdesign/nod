//! `SyncReconcilerUseCase`: reconcile one branch into the running fleet
//! (ADR-028).
//!
//! One cycle answers a single question — does every selected host run the
//! closure of the branch head? — and acts only on the difference:
//!
//! ```text
//! preflight (lock, dirty) → ls-remote gate → fetch → signature → ancestry
//!   → fast-forward → per-host probe + resolve → drift
//!   → realize the drift set → deploy (waves, health, rollback)
//!   → report → state → notify
//! ```
//!
//! Inspection resolves what each host declares; it never builds (ADR-071).
//! Only the closures that actually drifted are realized, once per builder
//! group, before the first activation wave.
//!
//! The applied state is derived from closures; [`SyncState`] only remembers
//! what was attempted, which drives the backoff and crash recovery.

use std::collections::{BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::build_placement::{
    group_build_candidates, resolve_target_build_candidates, BuilderOverride, TargetBuildCandidates,
};
use crate::catalog::CapabilityId;
use crate::concurrency::elapsed_ms;
use crate::context::AppContext;
use crate::gitops_build::{
    execute_gitops_distributed_target, plan_gitops_distributed_builds, verify_distributed_summary,
};
use crate::gitops_plan::{
    authority_for_epoch, distribution_for, scope_for, source_for, validate_depends_on_scope,
    waves_for,
};
use crate::governance::{
    enforce_destructive, evaluate_policy, policy_hosts, DestructiveCheck, PolicyPermit,
};
use crate::pipeline::state_machine::DeploymentState;
use crate::rollout::{RolloutPermitContext, RolloutRecorder};
use crate::selection::HostSelection;
use crate::use_cases::deploy_fleet::{DeployFleetUseCase, HostOutcome};
use crate::use_cases::integration_execution::{
    execute_integration, execute_integration_convergence, load_integration_snapshot,
    resolved_from_verified_revision, ResolvedIntegration,
};
use crate::use_cases::sync_cycle::SyncAuthorization;
use crate::use_cases::sync_inspect::{inspect_hosts, Reachability};
use crate::use_cases::verify_fleet::VerifyFleetUseCase;
use nod_domain::closure::{BuildPlacement, Declared, DeclaredClosure};
use nod_domain::config::HostAvailability;
use nod_domain::control::TriggerKind;
use nod_domain::errors::NodError;
use nod_domain::event::{CycleId, Event, RunId};
use nod_domain::gitops::{
    GitOpsDeclaredClosure, GitOpsExecutionKind, GitOpsIntegrationNode, GitOpsIntegrationPhase,
    GitOpsPlan, GitOpsTargetPlan, GitOpsTargetStatus, GITOPS_PLAN_SCHEMA_VERSION,
};
use nod_domain::governance::PolicyConstraints;
use nod_domain::health::HealthVerdict;
use nod_domain::host::HostEntity;
use nod_domain::plan::{DeploymentAction, DeploymentOptions, DeploymentTarget, RolloutStrategy};
use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
use nod_domain::provider::IntegrationOrder;
use nod_domain::rollout::{
    GitOpsHostRolloutState, GitOpsIntegrationRolloutState, GitOpsRolloutPhase, GitOpsRolloutState,
};
use nod_domain::sync::{
    now_secs, HostCondition, RetryPolicy, SyncHostReport, SyncHostResult, SyncPlanEntry,
    SyncReport, SyncState,
};
use nod_domain::watch::SyncOptions;

/// Which convergence cycle the reconciler is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReconcileMode {
    /// Track the remote branch and integrate new revisions.
    #[default]
    Normal,
    /// Converge to the previous verified revision without moving the checkout.
    Rollback,
}

/// Reconciles a repository into the running fleet.
pub struct SyncReconcilerUseCase {
    ctx: Arc<AppContext>,
    authorization: Option<SyncAuthorization>,
    mode: ReconcileMode,
}

impl SyncReconcilerUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self {
            ctx,
            authorization: None,
            mode: ReconcileMode::Normal,
        }
    }

    /// Supplies explicit operation governance (actor, policy, approvals and
    /// plan hash/approval inputs) for this cycle.
    pub fn with_authorization(mut self, authorization: SyncAuthorization) -> Self {
        self.authorization = Some(authorization);
        self
    }

    /// Selects normal reconciliation or rollback convergence.
    pub fn with_mode(mut self, mode: ReconcileMode) -> Self {
        self.mode = mode;
        self
    }

    /// Runs one reconciliation cycle.
    ///
    /// `select_hosts` is invoked only after the cycle decided to act, so a
    /// polling cycle that finds no new revision never pays for host discovery
    /// or flake evaluation.
    pub async fn reconcile_once<F, Fut, S>(
        &self,
        flake_path: &Path,
        options: &SyncOptions,
        select_hosts: F,
    ) -> Result<SyncReport, NodError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<S, NodError>>,
        S: Into<HostSelection>,
    {
        self.reconcile_once_with_trigger(
            flake_path,
            options,
            TriggerKind::Manual,
            None,
            select_hosts,
        )
        .await
    }

    /// Runs one reconciliation cycle with an explicit trigger and cycle id.
    ///
    /// Every started cycle emits exactly one `cycle_finished`, including on
    /// error paths (a synthesized failed report is used when the cycle errors
    /// before producing a report).
    pub async fn reconcile_once_with_trigger<F, Fut, S>(
        &self,
        flake_path: &Path,
        options: &SyncOptions,
        trigger: TriggerKind,
        cycle_id: Option<CycleId>,
        select_hosts: F,
    ) -> Result<SyncReport, NodError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<S, NodError>>,
        S: Into<HostSelection>,
    {
        if self.ctx.config_apply_gate() == nod_domain::config_layer::ConfigApplyGate::Required {
            return Err(NodError::config_layer(
                "config.apply_gate_path_unsupported",
                "the sync reconciler builds its own plan and does not support the required config apply gate; use fleet_plan/deploy_apply",
            ));
        }
        if self.mode != ReconcileMode::Rollback && !options.dry_run {
            let authorization = self
                .authorization
                .clone()
                .unwrap_or_else(|| SyncAuthorization::from_app(&self.ctx));
            if authorization.policy.as_ref().is_some_and(|policy| {
                policy
                    .config_subject_required(&authorization.actor, CapabilityId::SyncApply.as_str())
            }) {
                return Err(NodError::config_layer(
                    "config.policy_subject_unavailable",
                    "sync_apply has no Policy v2 configuration subject; use fleet_plan/deploy_apply with the config apply gate",
                ));
            }
        }
        let cycle_id = cycle_id.unwrap_or_else(CycleId::generate);
        let cycle_started = Instant::now();
        let sink = self.ctx.event_sink();
        if let Some(sink) = &sink {
            sink.emit(Event::CycleStarted {
                cycle_id: cycle_id.clone(),
                trigger,
            });
        }

        let result = self
            .reconcile_inner(flake_path, options, &cycle_id, cycle_started, select_hosts)
            .await;
        match result {
            Ok(mut report) => {
                if report.total_ms.is_none() {
                    report.total_ms = Some(elapsed_ms(cycle_started));
                }
                if let Some(sink) = &sink {
                    sink.emit(Event::CycleFinished {
                        cycle_id,
                        report: report.clone(),
                    });
                }
                Ok(report)
            }
            Err(error) => {
                let mut report = SyncReport::failed("unknown", error.to_string());
                report.total_ms = Some(elapsed_ms(cycle_started));
                if let Some(sink) = &sink {
                    sink.emit(Event::CycleFinished { cycle_id, report });
                }
                Err(error)
            }
        }
    }

    async fn reconcile_inner<F, Fut, S>(
        &self,
        flake_path: &Path,
        options: &SyncOptions,
        cycle_id: &CycleId,
        cycle_started: Instant,
        select_hosts: F,
    ) -> Result<SyncReport, NodError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<S, NodError>>,
        S: Into<HostSelection>,
    {
        let git = self.ctx.git_port()?;
        let state_store = self.ctx.sync_state()?;
        let now = now_secs();
        let authorization = self
            .authorization
            .clone()
            .unwrap_or_else(|| SyncAuthorization::from_app(&self.ctx));

        let mut state = match state_store.load().await? {
            Some(state) => state,
            None => SyncState::new(
                format!("{}/{}", options.remote, options.branch),
                options.branch.clone(),
            ),
        };
        state.normalize_verified_history();
        let rollback_mode = self.mode == ReconcileMode::Rollback;
        let rollback_target = if rollback_mode {
            let Some(target) = state.previous_verified_revision().map(str::to_string) else {
                let mut report = SyncReport::refused(
                    state
                        .last_verified_rev
                        .clone()
                        .unwrap_or_else(|| "unknown".to_string()),
                    "no previous verified revision to roll back to",
                );
                report.total_ms = Some(elapsed_ms(cycle_started));
                return Ok(report);
            };
            match git.is_ancestor(flake_path, &target, &target).await {
                Ok(true) => {}
                Ok(false) => {
                    let mut report = SyncReport::refused(
                        target.clone(),
                        format!("verified revision {target} is not available in the repository"),
                    );
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    return Ok(report);
                }
                Err(error) => {
                    let mut report = SyncReport::refused(
                        target.clone(),
                        format!("verified revision {target} is not available in the repository: {error}"),
                    );
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    return Ok(report);
                }
            }
            if options.require_signature && !git.verify_signature(flake_path, &target).await? {
                let mut report =
                    SyncReport::refused(target, "rollback revision has no verified signature");
                report.total_ms = Some(elapsed_ms(cycle_started));
                return Ok(report);
            }
            Some(target)
        } else {
            None
        };

        let rollout_store = self.ctx.gitops_rollout();
        let mut saved_rollout: Option<GitOpsRolloutState> = None;
        if let Some(store) = &rollout_store {
            match store.load().await {
                Ok(saved) => saved_rollout = saved,
                Err(error) => {
                    let code = match &error {
                        NodError::GitOps { code, .. } => code.clone(),
                        _ => "gitops.rollout_state_invalid".to_string(),
                    };
                    if let Some(sink) = self.ctx.event_sink() {
                        sink.emit(Event::RolloutReset {
                            code: code.clone(),
                            previous_revision: None,
                            previous_plan_hash: None,
                            revision: None,
                            plan_hash: None,
                            detail: error.to_string(),
                        });
                    }
                    if options.dry_run {
                        return Err(error);
                    }
                    store.reset().await?;
                    saved_rollout = None;
                }
            }
        }
        let rollout_incomplete = saved_rollout
            .as_ref()
            .is_some_and(|saved| saved.is_incomplete());
        let stale_terminal_rollout = saved_rollout.as_ref().is_some_and(|saved| {
            matches!(
                saved.phase,
                GitOpsRolloutPhase::Failed | GitOpsRolloutPhase::Aborted
            )
        });

        let evaluation_capability = if rollback_mode {
            CapabilityId::SyncRollback.as_str()
        } else if options.dry_run {
            CapabilityId::SyncPlan.as_str()
        } else {
            CapabilityId::SyncApply.as_str()
        };
        let mut selected: Option<HostSelection> = None;
        let mut evaluated: Option<(PolicyPermit, nod_domain::time::Timestamp)> = None;
        if self.authorization.is_some() && authorization.policy.is_some() {
            let selection: HostSelection = select_hosts().await?.into();
            let policy_now = nod_domain::time::now();
            let permit = evaluate_policy(
                &authorization.actor,
                authorization.policy.as_deref(),
                evaluation_capability,
                &policy_hosts(&selection.targets),
                policy_now,
            )
            .map_err(NodError::from)?;
            selected = Some(selection);
            evaluated = Some((permit, policy_now));
        }

        if !rollback_mode && state.backoff_remaining(now) > 0 {
            let mut report = SyncReport::refused(
                state
                    .last_attempt_rev
                    .clone()
                    .unwrap_or_else(|| "unknown".to_string()),
                "backing off after a failed cycle",
            );
            report.backoff_secs = state.backoff_remaining(now);
            report.total_ms = Some(elapsed_ms(cycle_started));
            return Ok(report);
        }

        let local_before: String;
        let mut fetch_ms: Option<u64> = None;
        let mut resolved_hosts: Option<HostSelection>;
        let head: String;
        if rollback_mode {
            head = rollback_target.clone().expect("rollback target validated");
            local_before = state
                .last_verified_rev
                .clone()
                .unwrap_or_else(|| head.clone());
            resolved_hosts = selected.take();
        } else {
            let fetch_started = Instant::now();
            if git.is_dirty(flake_path).await? {
                let mut report = SyncReport::refused(
                    git.local_head(flake_path).await.unwrap_or_default(),
                    "worktree has uncommitted changes; sync deploys commits only",
                );
                report.fetch_ms = Some(elapsed_ms(fetch_started));
                report.total_ms = Some(elapsed_ms(cycle_started));
                return Ok(report);
            }

            local_before = git.local_head(flake_path).await?;
            let remote = match git
                .remote_head(flake_path, &options.remote, &options.branch)
                .await
            {
                Ok(revision) => revision,
                Err(error) => {
                    // A network failure is a failed cycle, not a refused one: it
                    // backs off and reports instead of flooding the next interval.
                    let backoff = state.record_failure(now, local_before.clone());
                    state_store.save(&state).await?;
                    let mut report = SyncReport::failed(local_before, error.to_string());
                    report.backoff_secs = backoff;
                    report.fetch_ms = Some(elapsed_ms(fetch_started));
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    self.notify(&report, options).await;
                    return Ok(report);
                }
            };
            fetch_ms = Some(elapsed_ms(fetch_started));

            // A cycle is a no-op only when the revision is unchanged *and* the last
            // applied revision proves the fleet was reconciled at it. A missing or
            // interrupted marker forces a drift check instead of an assumption.
            let recovered =
                state.in_progress.is_some() || rollout_incomplete || stale_terminal_rollout;
            let revision_unchanged = remote == local_before;
            let proven_applied = state.last_applied_rev.as_deref() == Some(local_before.as_str());

            if revision_unchanged && proven_applied && !recovered {
                let policy = RetryPolicy::from_options(options);
                let has_away = state
                    .hosts
                    .values()
                    .any(|memory| memory.condition != HostCondition::Reachable);
                let verification_due = state.verification_is_due(now);

                if !has_away && (options.dry_run || !verification_due) {
                    // A stale verdict is refreshed before any claim is made. An
                    // idle cycle that observed nothing may preserve the marker,
                    // never create it.
                    let verified =
                        state.last_verified_rev.as_deref() == Some(local_before.as_str());
                    let report = SyncReport {
                        revision: local_before.clone(),
                        previous_revision: Some(local_before.clone()),
                        applied: true,
                        verified,
                        hosts: Vec::new(),
                        refused: None,
                        error: None,
                        backoff_secs: 0,
                        plan: Vec::new(),
                        plan_hash: None,
                        gitops_plan: None,
                        integrations: Default::default(),
                        fetch_ms,
                        evaluate_ms: None,
                        deploy_ms: None,
                        total_ms: Some(elapsed_ms(cycle_started)),
                    };
                    if !options.dry_run {
                        // Nothing was observed, so the marker is preserved, not
                        // created: `record_deployed` leaves `last_verified_rev`
                        // exactly as it was.
                        state.record_deployed(local_before);
                        state_store.save(&state).await?;
                        self.notify(&report, options).await;
                    }
                    return Ok(report);
                }

                let selection = match selected.take() {
                    Some(selection) => selection,
                    None => select_hosts().await?.into(),
                };
                let hosts = selection.targets.clone();
                let selected_names: BTreeSet<&str> =
                    hosts.iter().map(|host| host.name.as_str()).collect();
                // Retired/unselected hosts are probe memory only; drop their
                // stale non-reachable entries so they cannot force every cycle
                // through host discovery/probing.
                state.hosts.retain(|name, memory| {
                    selected_names.contains(name.as_str())
                        || memory.condition == HostCondition::Reachable
                });
                let selected_has_away = state.hosts.iter().any(|(name, memory)| {
                    selected_names.contains(name.as_str())
                        && memory.condition != HostCondition::Reachable
                });
                let selected_missing_memory = hosts
                    .iter()
                    .any(|host| !state.hosts.contains_key(&host.name));
                if !verification_due && !selected_has_away && !selected_missing_memory {
                    // The away memory belonged to hosts outside the current
                    // selection. Behave like the idle fast path.
                    let verified =
                        state.last_verified_rev.as_deref() == Some(local_before.as_str());
                    let report = SyncReport {
                        revision: local_before.clone(),
                        previous_revision: Some(local_before.clone()),
                        applied: true,
                        verified,
                        hosts: Vec::new(),
                        refused: None,
                        error: None,
                        backoff_secs: 0,
                        plan: Vec::new(),
                        plan_hash: None,
                        gitops_plan: None,
                        integrations: Default::default(),
                        fetch_ms,
                        evaluate_ms: None,
                        deploy_ms: None,
                        total_ms: Some(elapsed_ms(cycle_started)),
                    };
                    if !options.dry_run {
                        state.record_deployed(local_before);
                        state_store.save(&state).await?;
                        self.notify(&report, options).await;
                    }
                    return Ok(report);
                }
                if evaluated.is_none() {
                    let policy_now = nod_domain::time::now();
                    let permit = evaluate_policy(
                        &authorization.actor,
                        authorization.policy.as_deref(),
                        evaluation_capability,
                        &policy_hosts(&hosts),
                        policy_now,
                    )
                    .map_err(NodError::from)?;
                    evaluated = Some((permit, policy_now));
                }

                // Retry only the hosts whose retry is due. A host that is simply
                // off costs one probe per backoff step, not one per cycle.
                let mut any_back = false;
                for host in &hosts {
                    let due = match state.host(&host.name).map(|m| &m.condition) {
                        Some(HostCondition::Offline { next_probe_at, .. }) => *next_probe_at <= now,
                        Some(HostCondition::Misconfigured { .. }) => true,
                        Some(HostCondition::Reachable) => false,
                        // A selected host with no probe memory is unobserved:
                        // probe reachability before any health claim can turn
                        // a missing intermittent host into a fake defect.
                        None => true,
                    };
                    if !due {
                        continue;
                    }
                    match self.ctx.deployer_for(host).check_reachability(host).await {
                        Ok(true) => {
                            state.observe_reachable(&host.name, now);
                            any_back = true;
                        }
                        Ok(false) => {
                            state.observe_offline(&host.name, now, &policy);
                        }
                        Err(error) => {
                            Self::observe_probe_error(&mut state, &host.name, now, &policy, &error);
                        }
                    }
                }

                if !any_back {
                    if !options.dry_run && verification_due {
                        // Refresh stale reachable hosts and re-evaluate the
                        // availability-aware marker. Absent intermittent hosts
                        // are excused; a blocking always-on or misconfigured
                        // host keeps `verified=false`.
                        let mut report_hosts = Self::away_reports(&state, &hosts);
                        let problems = VerifyFleetUseCase::new(self.ctx.clone())
                            .observe_stale(&hosts, &mut state, now)
                            .await?;
                        for problem in problems {
                            if !report_hosts.iter().any(|entry| entry.host == problem.host) {
                                report_hosts.push(problem);
                            }
                        }
                        state.last_verification_at = Some(now);
                        let applied = Self::fleet_settled(&report_hosts, &hosts);
                        let mut verified = false;
                        if applied {
                            verified =
                                state.mark_verified_when_all_healthy(&local_before, &hosts, now);
                            state.record_deployed(local_before.clone());
                            if verified {
                                state.record_success(local_before.clone());
                            }
                        }
                        let report = SyncReport {
                            revision: local_before.clone(),
                            previous_revision: Some(local_before.clone()),
                            applied,
                            verified,
                            hosts: report_hosts,
                            refused: None,
                            error: None,
                            backoff_secs: 0,
                            plan: Vec::new(),
                            plan_hash: None,
                            gitops_plan: None,
                            integrations: Default::default(),
                            fetch_ms,
                            evaluate_ms: None,
                            deploy_ms: None,
                            total_ms: Some(elapsed_ms(cycle_started)),
                        };
                        state_store.save(&state).await?;
                        self.notify(&report, options).await;
                        return Ok(report);
                    }

                    let report_hosts = Self::away_reports(&state, &hosts);
                    let applied = Self::fleet_settled(&report_hosts, &hosts);
                    let verified = applied
                        && state.last_verified_rev.as_deref() == Some(local_before.as_str());
                    let report = SyncReport {
                        revision: local_before.clone(),
                        previous_revision: Some(local_before.clone()),
                        applied,
                        verified,
                        hosts: report_hosts,
                        refused: None,
                        error: None,
                        backoff_secs: 0,
                        plan: Vec::new(),
                        plan_hash: None,
                        gitops_plan: None,
                        integrations: Default::default(),
                        fetch_ms,
                        evaluate_ms: None,
                        deploy_ms: None,
                        total_ms: Some(elapsed_ms(cycle_started)),
                    };
                    if !options.dry_run {
                        // Nothing new was observed; preserve the marker and never
                        // create it.
                        if applied {
                            state.record_deployed(local_before);
                        }
                        state_store.save(&state).await?;
                        self.notify(&report, options).await;
                    }
                    return Ok(report);
                }

                if !options.dry_run {
                    state_store.save(&state).await?;
                }
                // A host answered again: fall through to a full check with the
                // host list already in hand.
                selected = Some(selection);
            }

            resolved_hosts = selected.take();
            if !revision_unchanged {
                let selection = match resolved_hosts.take() {
                    Some(selection) => selection,
                    None => select_hosts().await?.into(),
                };
                let hosts = selection.targets.clone();
                if hosts.is_empty() {
                    return Err(NodError::config(
                        "no hosts selected; pass --target/--all or set [gitops].targets",
                    ));
                }
                if evaluated.is_none() {
                    let policy_now = nod_domain::time::now();
                    let permit = evaluate_policy(
                        &authorization.actor,
                        authorization.policy.as_deref(),
                        evaluation_capability,
                        &policy_hosts(&hosts),
                        policy_now,
                    )
                    .map_err(NodError::from)?;
                    evaluated = Some((permit, policy_now));
                }
                if options.dry_run {
                    // A preview writes nothing, including the checkout: integrating
                    // the remote here would be a side effect the caller did not ask
                    // for and, for a non-root caller, an impossible one.
                    let mut report = SyncReport::refused(
                        local_before,
                        format!("checkout is behind {remote}; a preview does not integrate"),
                    );
                    report.fetch_ms = Some(elapsed_ms(fetch_started));
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    return Ok(report);
                }
                resolved_hosts = Some(selection);
                if let Err(error) = git
                    .fetch(flake_path, &options.remote, &options.branch)
                    .await
                {
                    let backoff = state.record_failure(now, remote.clone());
                    state_store.save(&state).await?;
                    let mut report = SyncReport::failed(local_before, error.to_string());
                    report.backoff_secs = backoff;
                    report.fetch_ms = Some(elapsed_ms(fetch_started));
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    self.notify(&report, options).await;
                    return Ok(report);
                }

                if options.require_signature && !git.verify_signature(flake_path, &remote).await? {
                    let mut report = SyncReport::refused(
                        local_before,
                        "integrated revision has no verified signature",
                    );
                    report.fetch_ms = Some(elapsed_ms(fetch_started));
                    report.total_ms = Some(elapsed_ms(cycle_started));
                    return Ok(report);
                }

                if !options.allow_downgrade {
                    if let Some(applied) = state.last_applied_rev.as_deref() {
                        if !git.is_ancestor(flake_path, applied, &remote).await? {
                            let mut report = SyncReport::refused(
                                local_before,
                                format!(
                                    "refusing downgrade: {remote} is not a descendant of {applied}"
                                ),
                            );
                            report.fetch_ms = Some(elapsed_ms(fetch_started));
                            report.total_ms = Some(elapsed_ms(cycle_started));
                            return Ok(report);
                        }
                    }
                }
            }

            head = if revision_unchanged {
                local_before.clone()
            } else {
                git.fast_forward(flake_path, &options.remote, &options.branch)
                    .await?
            };
            fetch_ms = Some(elapsed_ms(fetch_started));
        }

        let selection = match resolved_hosts {
            Some(selection) => selection,
            None => select_hosts().await?.into(),
        };
        let HostSelection {
            targets: hosts,
            inventory,
        } = selection;
        if hosts.is_empty() {
            return Err(NodError::config(
                "no hosts selected; pass --target/--all or set [gitops].targets",
            ));
        }
        let (permit, policy_now) = match evaluated {
            Some((permit, policy_now)) => (permit, policy_now),
            None => {
                let policy_now = nod_domain::time::now();
                let permit = evaluate_policy(
                    &authorization.actor,
                    authorization.policy.as_deref(),
                    evaluation_capability,
                    &policy_hosts(&hosts),
                    policy_now,
                )
                .map_err(NodError::from)?;
                (permit, policy_now)
            }
        };

        validate_depends_on_scope(&hosts)?;
        let retry = RetryPolicy::from_options(options);
        // Hosts known to be away are deferred until their retry is due, so an
        // offline laptop costs no probe instead of one per cycle.
        let policy = state.probe_policy(now, &retry);
        let source_snapshot = if rollback_mode {
            self.ctx
                .evaluator()
                .resolve_source_snapshot_at_revision(flake_path, &head)
                .await?
        } else {
            self.ctx
                .evaluator()
                .resolve_source_snapshot(flake_path, &head)
                .await?
        };
        let plan_scope = scope_for(options);
        let authority_epoch = nod_domain::rollout::plan_authority_epoch(
            saved_rollout.as_ref(),
            &source_snapshot.revision,
            &plan_scope,
        );
        let build_source = source_snapshot.source_path.clone();
        let local_hostname = self.ctx.system().hostname();
        let mut integration_nodes: Vec<GitOpsIntegrationNode> = Vec::new();
        let mut integration_specs: std::collections::BTreeMap<String, ResolvedIntegration> =
            std::collections::BTreeMap::new();
        if let Some(port) = self.ctx.integration_declarations_opt() {
            let snapshot = load_integration_snapshot(
                port.as_ref(),
                &source_snapshot.source_path,
                None,
                Some(head.as_str()),
            )
            .await?;
            for entry in snapshot.entries {
                if !entry.matches_hostname(&local_hostname) {
                    continue;
                }
                let phase = match entry.order {
                    IntegrationOrder::BeforeHosts => GitOpsIntegrationPhase::BeforeHosts,
                    IntegrationOrder::AfterHosts => GitOpsIntegrationPhase::AfterHosts,
                    IntegrationOrder::Independent => continue,
                };
                if entry.desired.is_none() {
                    tracing::warn!(
                        integration = %entry.name,
                        "no desired state declared in pinned snapshot; integration is not a rollout node"
                    );
                    continue;
                }
                let node = GitOpsIntegrationNode {
                    name: entry.name.clone(),
                    phase,
                    depends_on: entry.depends_on.clone(),
                    failure_policy: entry.failure_policy,
                    revision: head.clone(),
                    declaration_digest: entry.digest(),
                };
                integration_specs.insert(entry.name.clone(), entry);
                integration_nodes.push(node);
            }
        }
        integration_nodes.sort_by(|left, right| left.name.cmp(&right.name));
        let has_integration_nodes = !integration_nodes.is_empty();
        let evaluate_started = Instant::now();
        let inspections = inspect_hosts(
            &self.ctx,
            &build_source,
            hosts.clone(),
            options.concurrency,
            options.verbose,
            &policy,
        )
        .await?;
        let evaluate_ms = Some(elapsed_ms(evaluate_started));

        let mut changed = Vec::<(HostEntity, DeclaredClosure)>::new();
        let mut reports = Vec::new();
        let mut plan = Vec::new();
        let mut target_plans = Vec::<GitOpsTargetPlan>::new();
        let mut observed_at_target = HashMap::<String, String>::new();
        for inspection in inspections {
            let host = inspection.host.clone();
            let execution = if host
                .nod_config
                .node
                .as_ref()
                .and_then(|node| node.gitops.as_ref())
                .is_some_and(|gitops| gitops.pull.enabled)
            {
                GitOpsExecutionKind::Pull
            } else {
                GitOpsExecutionKind::Capability
            };
            let depends_on = if !host.nod_config.rollout.depends_on.is_empty() {
                host.nod_config.rollout.depends_on.clone()
            } else {
                host.nod_config.depends_on.clone()
            };
            let mut target_plan = GitOpsTargetPlan {
                host: host.name.clone(),
                closure_attr: host.closure_attr.clone(),
                declared: None,
                current_closure: inspection
                    .current
                    .as_ref()
                    .map(|path| path.display().to_string()),
                target_closure: None,
                drifted: false,
                status: GitOpsTargetStatus::Unchanged,
                detail: None,
                execution,
                wave: None,
                depends_on,
                candidates: Vec::new(),
            };
            match &inspection.reachability {
                Reachability::Deferred { reason } => {
                    // Not probed: what the last cycle learned says the retry is
                    // not due yet. The detail carries the observation that
                    // would otherwise be re-measured every interval.
                    let detail = format!("deferred: {reason}");
                    target_plan.status = GitOpsTargetStatus::Unreachable;
                    target_plan.detail = Some(detail.clone());
                    reports.push(
                        SyncHostReport::new(host.name.clone(), SyncHostResult::Unreachable)
                            .with_detail(detail)
                            .with_duration_ms(inspection.duration_ms),
                    );
                }
                Reachability::Misconfigured { detail } => {
                    if !options.dry_run {
                        state.observe_misconfigured(&host.name, now, detail.clone());
                    }
                    target_plan.status = GitOpsTargetStatus::Unreachable;
                    target_plan.detail = Some(detail.clone());
                    reports.push(
                        SyncHostReport::new(host.name.clone(), SyncHostResult::Failed)
                            .with_detail(detail.clone())
                            .with_duration_ms(inspection.duration_ms),
                    );
                }
                Reachability::Unreachable { detail } => {
                    if !options.dry_run {
                        state.observe_offline(&host.name, now, &retry);
                    }
                    target_plan.status = GitOpsTargetStatus::Unreachable;
                    target_plan.detail = detail.clone();
                    let mut report =
                        SyncHostReport::new(host.name.clone(), SyncHostResult::Unreachable);
                    if let Some(detail) = detail {
                        report = report.with_detail(detail.clone());
                    }
                    report = report.with_duration_ms(inspection.duration_ms);
                    reports.push(report);
                }
                Reachability::Reachable => {
                    if !options.dry_run {
                        state.observe_reachable(&host.name, now);
                    }
                    if let Declared::Closure(declared) = &inspection.declared {
                        if inspection.current.as_ref() == Some(&declared.out_path) {
                            observed_at_target
                                .insert(host.name.clone(), declared.out_path.display().to_string());
                        }
                    }
                    match &inspection.declared {
                        Declared::Closure(declared) => {
                            target_plan.declared = Some(GitOpsDeclaredClosure {
                                drv_path: declared.drv_path.display().to_string(),
                                out_path: declared.out_path.display().to_string(),
                            });
                            target_plan.target_closure =
                                Some(declared.out_path.display().to_string());
                            if inspection.drifted() {
                                target_plan.drifted = true;
                                target_plan.status = GitOpsTargetStatus::Planned;
                                if options.plan || options.dry_run {
                                    plan.push(SyncPlanEntry {
                                        host: host.name.clone(),
                                        current: inspection.current.clone(),
                                        target: declared.out_path.clone(),
                                        units: None,
                                    });
                                }
                                changed.push((host, declared.clone()));
                            } else {
                                target_plan.status = GitOpsTargetStatus::Unchanged;
                                reports.push(
                                    SyncHostReport::new(
                                        inspection.host.name.clone(),
                                        SyncHostResult::Unchanged,
                                    )
                                    .with_duration_ms(inspection.duration_ms),
                                );
                            }
                        }
                        Declared::Failed(error) => {
                            target_plan.status = GitOpsTargetStatus::Failed;
                            target_plan.detail = Some(error.to_string());
                            reports.push(
                                SyncHostReport::new(
                                    inspection.host.name.clone(),
                                    SyncHostResult::Failed,
                                )
                                .with_detail(error.to_string())
                                .with_duration_ms(inspection.duration_ms),
                            );
                        }
                        Declared::Unknown => {
                            // Reachable, but declares nothing to build: it is
                            // not a drift subject, not a failed host.
                            target_plan.status = GitOpsTargetStatus::Unchanged;
                            reports.push(
                                SyncHostReport::new(
                                    inspection.host.name.clone(),
                                    SyncHostResult::Unchanged,
                                )
                                .with_duration_ms(inspection.duration_ms),
                            );
                        }
                    }
                }
            }
            target_plans.push(target_plan);
        }
        let pre_deploy_failed = reports.iter().any(|host| host.result.is_failure());
        let closures = changed
            .iter()
            .map(|(host, declared)| (host.name.clone(), declared.clone()))
            .collect::<HashMap<_, _>>();
        let mut changed_hosts = changed
            .into_iter()
            .map(|(host, _)| host)
            .collect::<Vec<_>>();
        changed_hosts = Self::order_last(changed_hosts, &options.last_hosts);

        // Under `canary` the first host of the first wave is the probe host
        // (ADR-005). No election is needed, and none is written: only hosts
        // that answered and drifted enter `changed`, so an unreachable canary
        // cannot exist and cannot block the rollout. Naming it is enough - an
        // operator reading the journal should not have to infer the order.
        if matches!(
            Some(options.strategy.clone()),
            Some(RolloutStrategy::Canary)
        ) {
            if let Some(first) = changed_hosts.first() {
                tracing::info!(
                    canary = %first.name,
                    "canary selected from the hosts that must change"
                );
            }
        }

        let builder_override = match options.builder.as_deref() {
            None => BuilderOverride::None,
            Some("local") => BuilderOverride::Local,
            Some(name) => BuilderOverride::Named(name.to_string()),
        };
        let resolved = resolve_target_build_candidates(
            &self.ctx,
            &changed_hosts,
            &inventory,
            &builder_override,
            &options.build_config(),
        )
        .await;
        let mut resolved_by_target: HashMap<String, TargetBuildCandidates> = resolved
            .into_iter()
            .map(|item| (item.target.clone(), item))
            .collect();
        let build_groups =
            group_build_candidates(&resolved_by_target.values().cloned().collect::<Vec<_>>());
        for target_plan in &mut target_plans {
            if let Some(resolved) = resolved_by_target.get(&target_plan.host) {
                target_plan.candidates = resolved.candidates.clone();
                if let Some(error) = &resolved.error {
                    target_plan.status = GitOpsTargetStatus::Failed;
                    target_plan.detail = Some(error.to_string());
                }
            }
        }
        let deployment_options = Self::deployment_options(options, cycle_id, &permit.constraints)?;
        let mut waves = waves_for(&deployment_options, &changed_hosts)?;
        waves.last_hosts = options.last_hosts.clone();
        let wave_for_host: HashMap<String, usize> = waves
            .waves
            .iter()
            .enumerate()
            .flat_map(|(index, wave)| wave.iter().cloned().map(move |host| (host, index)))
            .collect();
        for target_plan in &mut target_plans {
            target_plan.wave = wave_for_host.get(&target_plan.host).copied();
        }
        let mut distribution = Vec::new();
        for host in &changed_hosts {
            if let Some(declared) = closures.get(&host.name) {
                let candidate = resolved_by_target
                    .get(&host.name)
                    .and_then(|resolved| resolved.candidates.first());
                distribution.push(distribution_for(
                    host,
                    &declared.out_path.display().to_string(),
                    candidate,
                    self.ctx.node_config(),
                    &inventory,
                    &waves.waves,
                ));
            }
        }
        let gitops_build_config = self
            .ctx
            .node_config()
            .and_then(|node| node.gitops.as_ref())
            .map(|gitops| gitops.build.clone())
            .unwrap_or_else(|| options.build_config());
        let distributed = plan_gitops_distributed_builds(
            &self.ctx,
            &gitops_build_config,
            &inventory,
            &target_plans,
            &source_snapshot,
            &plan_scope,
        )
        .await?;
        let gitops_plan = GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".to_string(),
            revision: head.clone(),
            source: source_for(&options.remote, &options.branch, &source_snapshot),
            scope: plan_scope,
            targets: target_plans,
            build_groups,
            distribution,
            waves,
            authority: authority_for_epoch(self.ctx.node_config(), Some(authority_epoch)),
            distributed_build: distributed.summary.clone(),
            integrations: integration_nodes,
            config_gate: None,
            plan_hash: String::new(),
        }
        .with_hash();
        let mut gitops_plan = gitops_plan;
        let mut computed_plan_hash = gitops_plan.plan_hash.clone();
        let mut resume_state: Option<GitOpsRolloutState> = None;
        if let Some(saved) = saved_rollout.as_ref().filter(|saved| saved.is_incomplete()) {
            if saved.resumes_plan(&gitops_plan) {
                if let Some(sink) = self.ctx.event_sink() {
                    sink.emit(Event::RolloutResumed {
                        revision: saved.revision.clone(),
                        plan_hash: saved.plan_hash.clone(),
                        authority_epoch: saved.authority_epoch,
                        phase: saved.phase.as_str().to_string(),
                        wave_index: saved.wave_index,
                    });
                }
                let resumed_plan = saved
                    .plan
                    .as_deref()
                    .cloned()
                    .unwrap_or_else(|| gitops_plan.clone());
                computed_plan_hash = resumed_plan.plan_hash.clone();
                gitops_plan = resumed_plan;
                resume_state = Some(saved.clone());
            } else {
                let detail = format!(
                    "recomputed plan {} at revision {} does not match interrupted rollout {} at revision {}",
                    computed_plan_hash, gitops_plan.revision, saved.plan_hash, saved.revision
                );
                if let Some(sink) = self.ctx.event_sink() {
                    sink.emit(Event::RolloutReset {
                        code: "gitops.plan_changed".to_string(),
                        previous_revision: Some(saved.revision.clone()),
                        previous_plan_hash: Some(saved.plan_hash.clone()),
                        revision: Some(gitops_plan.revision.clone()),
                        plan_hash: Some(computed_plan_hash.clone()),
                        detail: detail.clone(),
                    });
                }
                if !options.dry_run {
                    if let Some(store) = &rollout_store {
                        let mut aborted = saved.clone();
                        aborted.mark_aborted(
                            "gitops.plan_changed",
                            detail.clone(),
                            nod_domain::time::now(),
                        );
                        store.save(&aborted).await?;
                    }
                }
                return Err(NodError::gitops("gitops.plan_changed", detail));
            }
        }
        if resume_state.is_some() && !options.dry_run {
            let mut remaining = Vec::new();
            for host in changed_hosts.drain(..) {
                if let Some(saved_host) = resume_state
                    .as_ref()
                    .and_then(|saved| saved.hosts.get(&host.name))
                {
                    if matches!(
                        saved_host.state,
                        GitOpsHostRolloutState::Deployed | GitOpsHostRolloutState::Unchanged
                    ) {
                        if !reports.iter().any(|report| report.host == host.name) {
                            reports.push(
                                SyncHostReport::new(host.name.clone(), SyncHostResult::Unchanged)
                                    .with_detail("resumed: host already completed"),
                            );
                        }
                        continue;
                    }
                }
                remaining.push(host);
            }
            changed_hosts = remaining;
        }

        // Reconcile saved rollout host entries for hosts observed at the target
        // closure during a resume. A host that finished (or was already)
        // matching while the daemon was down is not in `changed_hosts`, so
        // without this it would keep a stale `prepared`/`failed` entry, old
        // closure and missing health forever. Re-probe health fresh here so an
        // incomplete rollout can establish `last_verified_rev` immediately
        // once every host is healthy instead of waiting for HEALTH_REFRESH_SECS.
        if resume_state.is_some() && !options.dry_run {
            let timestamp = nod_domain::time::now();
            if let Some(saved) = resume_state.as_mut() {
                for saved_host in saved.hosts.keys().cloned().collect::<Vec<_>>() {
                    let Some(target_closure) = observed_at_target.get(&saved_host).cloned() else {
                        continue;
                    };
                    let Some(host) = hosts.iter().find(|host| host.name == saved_host) else {
                        continue;
                    };
                    let verdict = match self.ctx.deployer_for(host).observe_health(host).await {
                        Ok(verdict) => verdict,
                        Err(error) => HealthVerdict::Unverified {
                            reason: error.to_string(),
                        },
                    };
                    state.record_health(&saved_host, verdict.clone(), now);
                    let prior_state = saved
                        .hosts
                        .get(&saved_host)
                        .map(|entry| entry.state)
                        .unwrap_or(GitOpsHostRolloutState::Pending);
                    let settled_state = if prior_state == GitOpsHostRolloutState::Unchanged {
                        GitOpsHostRolloutState::Unchanged
                    } else {
                        GitOpsHostRolloutState::Deployed
                    };
                    saved.set_host_state(
                        &saved_host,
                        settled_state,
                        Some(target_closure.clone()),
                        Some(target_closure.clone()),
                        None,
                        Some(verdict.clone()),
                        timestamp,
                    );
                    if let Some(report) =
                        reports.iter_mut().find(|report| report.host == saved_host)
                    {
                        report.health = Some(verdict);
                    } else {
                        reports.push(
                            SyncHostReport::new(saved_host, SyncHostResult::Unchanged)
                                .with_detail("resumed: host already at target")
                                .with_health(Some(verdict)),
                        );
                    }
                }
            }
        }

        if options.dry_run {
            for host in &changed_hosts {
                reports.push(SyncHostReport::new(
                    host.name.clone(),
                    SyncHostResult::Skipped,
                ));
            }
            let integrations = preview_integration_states(&gitops_plan);
            let report = SyncReport {
                revision: head.clone(),
                previous_revision: Some(local_before.clone()),
                applied: false,
                verified: false,
                hosts: reports,
                refused: None,
                error: None,
                backoff_secs: 0,
                plan,
                plan_hash: Some(computed_plan_hash),
                gitops_plan: Some(Box::new(gitops_plan)),
                integrations,
                fetch_ms,
                evaluate_ms,
                deploy_ms: None,
                total_ms: Some(elapsed_ms(cycle_started)),
            };
            // A preview also does not run notify hooks: they are deployment
            // side effects, not part of an answer about what would happen.
            return Ok(report);
        }

        let policy_constraints = permit.constraints.clone();
        self.ctx.preflight_audit().await?;
        enforce_destructive(DestructiveCheck {
            capability: evaluation_capability.to_string(),
            permit,
            approvers: authorization
                .policy
                .as_ref()
                .map(|policy| policy.approvers().to_vec())
                .unwrap_or_default(),
            computed_plan_hash: Some(computed_plan_hash.clone()),
            provided_plan_hash: authorization.plan_hash.clone(),
            approval_id: authorization.approval_id.clone(),
            approval_assertion: None,
            plan_supported: true,
            now: policy_now,
            approvals: authorization.approvals.clone(),
        })
        .await
        .map_err(NodError::from)?;

        if changed_hosts.is_empty() && pre_deploy_failed {
            if let Some(store) = &rollout_store {
                if let Some(mut saved) = resume_state.clone() {
                    saved.mark_failed(
                        "pre-deployment evaluation failed during resumed rollout",
                        nod_domain::time::now(),
                    );
                    store.save(&saved).await?;
                }
            }
            let report = Self::pre_deployment_failure(
                &mut state,
                reports,
                head,
                Some(local_before),
                Some(computed_plan_hash),
                Some(gitops_plan.clone()),
                fetch_ms,
                evaluate_ms,
            );
            state_store.save(&state).await?;
            self.notify(&report, options).await;
            return Ok(report);
        }

        // A no-change cycle without integration nodes keeps the historical
        // stale-terminal cleanup path and does not create a rollout state.
        if changed_hosts.is_empty() && !has_integration_nodes {
            if let Some(store) = &rollout_store {
                if let Some(mut saved) = resume_state.clone() {
                    saved.mark_completed(nod_domain::time::now());
                    store.save(&saved).await?;
                } else if stale_terminal_rollout
                    && !pre_deploy_failed
                    && Self::fleet_settled(&reports, &hosts)
                {
                    let mut completed = GitOpsRolloutState::from_plan_after(
                        &gitops_plan,
                        saved_rollout.as_ref(),
                        nod_domain::time::now(),
                    );
                    completed.mark_completed(nod_domain::time::now());
                    tracing::info!(
                        revision = %completed.revision,
                        plan_hash = %completed.plan_hash,
                        authority_epoch = completed.authority_epoch,
                        "superseding stale terminal rollout with completed no-change state"
                    );
                    store.save(&completed).await?;
                }
            }
        }

        if options.fail_fast && pre_deploy_failed {
            // A pre-deployment failure is still a failure: under fail-fast no
            // host is activated, and the hosts that would have changed are
            // reported as skipped rather than silently omitted.
            for host in &changed_hosts {
                reports.push(
                    SyncHostReport::new(host.name.clone(), SyncHostResult::Skipped)
                        .with_detail("not activated: --fail-fast after a pre-deployment failure"),
                );
            }
            if let Some(store) = &rollout_store {
                if let Some(mut saved) = resume_state.clone() {
                    saved.mark_failed(
                        "not activated: --fail-fast after a pre-deployment failure",
                        nod_domain::time::now(),
                    );
                    store.save(&saved).await?;
                }
            }
            let report = Self::pre_deployment_failure(
                &mut state,
                reports,
                head.clone(),
                Some(local_before.clone()),
                Some(computed_plan_hash),
                Some(gitops_plan.clone()),
                fetch_ms,
                evaluate_ms,
            );
            if !rollback_mode
                && head == local_before
                && state.last_verified_rev.as_deref() == Some(head.as_str())
                && !changed_hosts.is_empty()
            {
                state.begin_progress(
                    head,
                    changed_hosts.iter().map(|host| host.name.clone()).collect(),
                    now,
                );
            }
            state_store.save(&state).await?;
            self.notify(&report, options).await;
            return Ok(report);
        }

        let returning_catch_up = !rollback_mode
            && head == local_before
            && state.last_verified_rev.as_deref() == Some(head.as_str())
            && !changed_hosts.is_empty()
            && changed_hosts
                .iter()
                .all(|host| host.availability() == HostAvailability::Intermittent)
            && saved_rollout.as_ref().is_some_and(|saved| {
                saved.phase == GitOpsRolloutPhase::Completed && saved.revision == head
            });
        if returning_catch_up {
            let saved = saved_rollout.clone().expect("checked above");
            let changed_names: Vec<String> = changed_hosts.iter().map(|h| h.name.clone()).collect();
            state.begin_progress(head.clone(), changed_names.clone(), now);
            state_store.save(&state).await?;
            let recordable: BTreeSet<String> = changed_hosts
                .iter()
                .filter(|host| Self::saved_rollout_matches_host(&saved, host))
                .map(|host| host.name.clone())
                .collect();
            let recorder = match (&rollout_store, recordable.is_empty()) {
                (Some(store), false) => {
                    let merge = Arc::new(CatchUpRolloutStore::new(
                        store.clone(),
                        saved.clone(),
                        recordable,
                    ));
                    RolloutRecorder::new(saved.clone(), Some(merge))
                }
                _ => RolloutRecorder::new(saved.clone(), None),
            };
            let earlier = saved
                .plan
                .as_deref()
                .map(|plan| {
                    crate::gitops_plan::earlier_wave_store_sources_with_local_node(
                        plan,
                        &inventory,
                        self.ctx
                            .node_config()
                            .and_then(|config| config.identity.node_id.as_deref()),
                    )
                })
                .unwrap_or_default();
            let rollout_ctx = RolloutPermitContext {
                plan_hash: saved.plan_hash.clone(),
                revision: saved.revision.clone(),
                authority_epoch: saved.authority_epoch.max(1),
                recorder: recorder.clone(),
                earlier_wave_sources: earlier,
            };
            let deployment = Self::deployment_options(options, cycle_id, &policy_constraints)?;
            let mut targets = Vec::with_capacity(changed_hosts.len());
            for host in &changed_hosts {
                let declared = closures
                    .get(&host.name)
                    .cloned()
                    .expect("a changed host has a declared closure");
                let resolved = resolved_by_target.remove(&host.name);
                let placement = resolved
                    .as_ref()
                    .map(TargetBuildCandidates::primary_placement)
                    .unwrap_or(BuildPlacement::Local);
                let candidates = resolved
                    .map(|resolved| resolved.candidates)
                    .unwrap_or_default();
                let mut target =
                    DeploymentTarget::new(host.clone(), Some(declared.clone()), placement)
                        .with_candidates(candidates);
                if let Some(prepared) = distributed.target(&host.name) {
                    if prepared.status
                        == nod_domain::gitops::GitOpsDistributedBuildStatus::Distributed
                    {
                        let result = execute_gitops_distributed_target(
                            &self.ctx,
                            prepared,
                            Some(&declared.out_path.display().to_string()),
                        )
                        .await;
                        target = target.with_prebuilt(result);
                    }
                }
                targets.push(target);
            }
            let deploy_started = Instant::now();
            let summary = DeployFleetUseCase::new(self.ctx.clone())
                .execute_targets_with_rollout(targets, deployment, &build_source, Some(rollout_ctx))
                .await?;
            let deploy_ms = Some(elapsed_ms(deploy_started));
            let mut failed = pre_deploy_failed;
            let mut failure_reason: Option<String> = None;
            for outcome in &summary.outcomes {
                let mapped = Self::map_outcome(outcome);
                if mapped.result.is_failure() {
                    failed = true;
                }
                reports.push(mapped);
            }
            if let Some(reason) = &summary.abort_reason {
                failed = true;
                failure_reason = Some(reason.clone());
                for name in &changed_names {
                    if !summary
                        .outcomes
                        .iter()
                        .any(|outcome| outcome.host_name == *name)
                    {
                        reports.push(
                            SyncHostReport::new(name.clone(), SyncHostResult::Skipped)
                                .with_detail(format!("not promoted: {reason}")),
                        );
                    }
                }
            }
            for report in &reports {
                if let Some(verdict) = &report.health {
                    state.record_health(&report.host, verdict.clone(), now);
                }
            }
            let settled = Self::fleet_settled(&reports, &hosts);
            let mut report = SyncReport {
                revision: head.clone(),
                previous_revision: Some(local_before),
                applied: settled && !failed,
                verified: false,
                hosts: reports,
                refused: None,
                error: None,
                backoff_secs: 0,
                plan: Vec::new(),
                plan_hash: Some(saved.plan_hash.clone()),
                gitops_plan: None,
                integrations: Default::default(),
                fetch_ms,
                evaluate_ms,
                deploy_ms,
                total_ms: Some(elapsed_ms(cycle_started)),
            };
            if failed {
                report.backoff_secs = state.record_failure(now_secs(), head.clone());
                let error = failure_reason.unwrap_or_else(|| {
                    format!(
                        "{} host(s) failed",
                        report
                            .hosts
                            .iter()
                            .filter(|host| host.result.is_failure())
                            .count()
                    )
                });
                report.error = Some(error);
                report.applied = false;
                // `record_failure` cleared in_progress; keep a durable retry
                // marker so once backoff expires the fast path cannot skip the
                // still-drifted host (ADR-090).
                state.begin_progress(head.clone(), changed_names, now);
            } else if !settled {
                // A host was caught up while another selected host kept the
                // fleet unsettled (e.g. always-on offline). Preserve the
                // in_progress retry marker written before activation and make
                // no applied/verified claim.
            } else {
                // A late returning intermittent host is caught up to the
                // already-verified head without a new rollout record or a
                // verified-history rewind (ADR-090).
                state.record_deployed(head.clone());
                let mut problems = Vec::new();
                if state.verification_is_due(now) {
                    problems = VerifyFleetUseCase::new(self.ctx.clone())
                        .observe_stale(&hosts, &mut state, now)
                        .await?;
                    state.last_verification_at = Some(now);
                }
                let verified = state.mark_verified_when_all_healthy(&head, &hosts, now);
                if verified {
                    state.record_success(head.clone());
                }
                report.verified = verified;
                report.hosts.append(&mut problems);
            }
            state_store.save(&state).await?;
            self.notify(&report, options).await;
            return Ok(report);
        }

        if !changed_hosts.is_empty() {
            state.begin_progress(
                head.clone(),
                changed_hosts.iter().map(|host| host.name.clone()).collect(),
                now,
            );
            state_store.save(&state).await?;
        } else {
            state.last_attempt_rev = Some(head.clone());
        }

        let rollout_state = resume_state.clone().unwrap_or_else(|| {
            GitOpsRolloutState::from_plan_after(
                &gitops_plan,
                saved_rollout.as_ref(),
                nod_domain::time::now(),
            )
        });
        let rollout_recorder = if (rollout_store.is_some() && !changed_hosts.is_empty())
            || has_integration_nodes
            || resume_state.is_some()
        {
            let recorder = RolloutRecorder::new(rollout_state, rollout_store.clone());
            if resume_state.is_none() {
                recorder.save().await?;
            }
            Some(recorder)
        } else {
            None
        };
        let integration_state_dir = self
            .ctx
            .state_dir()
            .unwrap_or_else(|| self.ctx.system().state_dir());
        let permit_authority_epoch = gitops_plan
            .authority
            .authority_epoch
            .unwrap_or(authority_epoch)
            .max(1);
        let rollout_ctx = rollout_recorder
            .as_ref()
            .map(|recorder| RolloutPermitContext {
                plan_hash: computed_plan_hash.clone(),
                revision: gitops_plan.revision.clone(),
                authority_epoch: permit_authority_epoch,
                recorder: recorder.clone(),
                earlier_wave_sources:
                    crate::gitops_plan::earlier_wave_store_sources_with_local_node(
                        &gitops_plan,
                        &inventory,
                        self.ctx
                            .node_config()
                            .and_then(|config| config.identity.node_id.as_deref()),
                    ),
            });

        let mut applied_in_run: Vec<String> = Vec::new();
        // Before-hosts integration nodes run before any host activation.
        if let Some(recorder) = &rollout_recorder {
            if let Some((name, detail)) = self
                .execute_integration_phase(
                    GitOpsIntegrationPhase::BeforeHosts,
                    &gitops_plan,
                    &integration_specs,
                    recorder,
                    &integration_state_dir,
                    rollback_mode,
                    &mut applied_in_run,
                )
                .await?
            {
                let mut message = format!("integration `{name}` failed: {detail}");
                if !options.auto_rollback && !applied_in_run.is_empty() {
                    message.push_str(
                        "; applied integration nodes were not rolled back (auto_rollback=false)",
                    );
                }
                self.rollback_applied_integrations(
                    &gitops_plan,
                    recorder,
                    &integration_state_dir,
                    &applied_in_run,
                    options.auto_rollback,
                )
                .await?;
                recorder
                    .skip_pending_integrations("not applied: rollout aborted")
                    .await?;
                if !changed_hosts.is_empty() {
                    let timestamp = nod_domain::time::now();
                    recorder
                        .update(|saved| {
                            for host in &changed_hosts {
                                saved.set_host_state(
                                    &host.name,
                                    GitOpsHostRolloutState::Skipped,
                                    None,
                                    None,
                                    Some(format!("not activated: {message}")),
                                    None,
                                    timestamp,
                                );
                            }
                        })
                        .await?;
                }
                for host in &changed_hosts {
                    reports.push(
                        SyncHostReport::new(host.name.clone(), SyncHostResult::Skipped)
                            .with_detail(format!("not activated: {message}")),
                    );
                }
                let integrations = recorder.snapshot().await.integrations;
                recorder.mark_failed(message.clone()).await?;
                let report = SyncReport {
                    revision: head.clone(),
                    previous_revision: Some(local_before),
                    applied: false,
                    verified: false,
                    hosts: reports,
                    refused: None,
                    error: Some(message),
                    backoff_secs: state.record_failure(now_secs(), head.clone()),
                    plan: Vec::new(),
                    plan_hash: Some(computed_plan_hash),
                    gitops_plan: Some(Box::new(gitops_plan)),
                    integrations,
                    fetch_ms,
                    evaluate_ms,
                    deploy_ms: None,
                    total_ms: Some(elapsed_ms(cycle_started)),
                };
                state_store.save(&state).await?;
                self.notify(&report, options).await;
                return Ok(report);
            }
        }

        let changed_names: Vec<String> =
            changed_hosts.iter().map(|host| host.name.clone()).collect();
        let mut failed = pre_deploy_failed;
        let mut gate_failure: Option<String> = None;
        let mut integration_failure: Option<String> = None;
        let mut deploy_ms = None;
        if !changed_hosts.is_empty() {
            verify_distributed_summary(gitops_plan.distributed_build.as_ref(), &distributed)?;
            let deployment = Self::deployment_options(options, cycle_id, &policy_constraints)?;
            let mut targets = Vec::with_capacity(changed_hosts.len());
            for host in changed_hosts {
                let declared = closures
                    .get(&host.name)
                    .cloned()
                    .expect("a changed host has a declared closure");
                let resolved = resolved_by_target.remove(&host.name);
                let placement = resolved
                    .as_ref()
                    .map(TargetBuildCandidates::primary_placement)
                    .unwrap_or(BuildPlacement::Local);
                let candidates = resolved
                    .map(|resolved| resolved.candidates)
                    .unwrap_or_default();
                let mut target =
                    DeploymentTarget::new(host.clone(), Some(declared.clone()), placement)
                        .with_candidates(candidates);
                if let Some(prepared) = distributed.target(&host.name) {
                    if prepared.status
                        == nod_domain::gitops::GitOpsDistributedBuildStatus::Distributed
                    {
                        let result = execute_gitops_distributed_target(
                            &self.ctx,
                            prepared,
                            Some(&declared.out_path.display().to_string()),
                        )
                        .await;
                        target = target.with_prebuilt(result);
                    }
                }
                targets.push(target);
            }
            let deploy_started = Instant::now();
            let summary = DeployFleetUseCase::new(self.ctx.clone())
                .execute_targets_with_rollout(targets, deployment, &build_source, rollout_ctx)
                .await?;
            deploy_ms = Some(elapsed_ms(deploy_started));

            for outcome in &summary.outcomes {
                let mapped = Self::map_outcome(outcome);
                if mapped.result.is_failure() {
                    failed = true;
                }
                reports.push(mapped);
            }
            if let Some(reason) = &summary.abort_reason {
                failed = true;
                gate_failure = Some(reason.clone());
                for host in &changed_names {
                    if !summary
                        .outcomes
                        .iter()
                        .any(|outcome| outcome.host_name == *host)
                    {
                        reports.push(
                            SyncHostReport::new(host.clone(), SyncHostResult::Skipped)
                                .with_detail(format!("not promoted: {reason}")),
                        );
                    }
                }
            }
        }

        let settled = Self::fleet_settled(&reports, &hosts);
        if let Some(recorder) = &rollout_recorder {
            if !failed && settled {
                if let Some((name, detail)) = self
                    .execute_integration_phase(
                        GitOpsIntegrationPhase::AfterHosts,
                        &gitops_plan,
                        &integration_specs,
                        recorder,
                        &integration_state_dir,
                        rollback_mode,
                        &mut applied_in_run,
                    )
                    .await?
                {
                    let message = format!("integration `{name}` failed: {detail}");
                    integration_failure = Some(message.clone());
                    recorder
                        .skip_pending_integrations("not applied: rollout aborted")
                        .await?;
                    failed = true;
                }
            } else if has_integration_nodes {
                recorder
                    .skip_pending_integrations("not applied: host rollout did not succeed")
                    .await?;
            }
        }
        if failed {
            if let Some(recorder) = &rollout_recorder {
                self.rollback_applied_integrations(
                    &gitops_plan,
                    recorder,
                    &integration_state_dir,
                    &applied_in_run,
                    options.auto_rollback,
                )
                .await?;
            }
        }
        let applied = settled && !failed;
        for report in &reports {
            if let Some(verdict) = &report.health {
                state.record_health(&report.host, verdict.clone(), now);
            }
        }

        // Hosts that did not change were not observed by this deployment;
        // refresh them before the fleet-wide marker is considered.
        let mut problems = Vec::new();
        if applied && (resume_state.is_some() || state.verification_is_due(now)) {
            problems = VerifyFleetUseCase::new(self.ctx.clone())
                .observe_stale(&hosts, &mut state, now)
                .await?;
            state.last_verification_at = Some(now);
        }

        let integrations = match &rollout_recorder {
            Some(recorder) => recorder.snapshot().await.integrations,
            None => preview_integration_states(&gitops_plan),
        };
        let mut report = SyncReport {
            revision: head.clone(),
            previous_revision: Some(local_before),
            applied,
            verified: false,
            hosts: reports,
            refused: None,
            error: None,
            backoff_secs: 0,
            plan: Vec::new(),
            plan_hash: Some(computed_plan_hash),
            gitops_plan: Some(Box::new(gitops_plan)),
            integrations,
            fetch_ms,
            evaluate_ms,
            deploy_ms,
            total_ms: Some(elapsed_ms(cycle_started)),
        };

        if failed {
            report.backoff_secs = state.record_failure(now_secs(), head.clone());
            let mut error = integration_failure.or(gate_failure).unwrap_or_else(|| {
                format!(
                    "{} host(s) failed",
                    report
                        .hosts
                        .iter()
                        .filter(|h| h.result.is_failure())
                        .count()
                )
            });
            if !options.auto_rollback && !applied_in_run.is_empty() {
                error.push_str(
                    "; applied integration nodes were not rolled back (auto_rollback=false)",
                );
            }
            report.error = Some(error);
            if let Some(recorder) = &rollout_recorder {
                recorder
                    .mark_failed(
                        report
                            .error
                            .clone()
                            .unwrap_or_else(|| "rollout failed".to_string()),
                    )
                    .await?;
            }
        } else if !settled {
            // No host failed, but the selected fleet is not settled: an
            // always-on host is unreachable (or a report was skipped). Do not
            // advance the applied/verified markers or complete the rollout.
            if let Some(recorder) = &rollout_recorder {
                if recorder.snapshot().await.phase == GitOpsRolloutPhase::Completed {
                    recorder.set_phase(GitOpsRolloutPhase::Activating).await?;
                }
            }
        } else {
            state.record_deployed(head.clone());
            let verified = if rollback_mode {
                state.complete_rollback_when_all_healthy(&head, &hosts, now)
            } else {
                let verified = state.mark_verified_when_all_healthy(&head, &hosts, now);
                if verified {
                    state.record_success(head.clone());
                }
                verified
            };
            report.verified = verified;
            if let Some(recorder) = &rollout_recorder {
                recorder.mark_completed().await?;
            }
        }
        report.hosts.append(&mut problems);
        state_store.save(&state).await?;
        self.notify(&report, options).await;

        Ok(report)
    }

    /// Runs one phase of rollout-coupled integration nodes in dependency order.
    ///
    /// Returns `Some((name, detail))` when an `abort`-policy node failed and the
    /// rollout must stop before the next phase or host activation.
    #[allow(clippy::too_many_arguments)]
    async fn execute_integration_phase(
        &self,
        phase: GitOpsIntegrationPhase,
        plan: &GitOpsPlan,
        specs: &std::collections::BTreeMap<String, ResolvedIntegration>,
        recorder: &RolloutRecorder,
        state_dir: &Path,
        converge_history: bool,
        applied_in_run: &mut Vec<String>,
    ) -> Result<Option<(String, String)>, NodError> {
        let ordered = ordered_integration_nodes(plan, phase)?;
        let state = recorder.snapshot().await;
        for name in ordered {
            if state.integrations.get(&name).is_some_and(|entry| {
                matches!(
                    entry.state,
                    GitOpsIntegrationRolloutState::Succeeded
                        | GitOpsIntegrationRolloutState::Skipped
                )
            }) {
                continue;
            }
            let Some(node) = plan.integrations.iter().find(|node| node.name == name) else {
                continue;
            };
            recorder.start_integration(&name).await?;
            if let Some(sink) = self.ctx.event_sink() {
                sink.emit(Event::IntegrationStarted {
                    integration: name.clone(),
                    revision: Some(plan.revision.clone()),
                });
            }
            let Some(spec) = specs.get(&name) else {
                let detail = "declaration missing from the pinned rollout snapshot".to_string();
                recorder
                    .finish_integration(
                        &name,
                        GitOpsIntegrationRolloutState::Failed,
                        None,
                        Some(detail.clone()),
                        0,
                        0,
                    )
                    .await?;
                if let Some(sink) = self.ctx.event_sink() {
                    sink.emit(Event::IntegrationFinished {
                        integration: name.clone(),
                        outcome: nod_domain::control::IntegrationRunOutcome::Failed,
                        detail: Some(detail.clone()),
                        revision: Some(plan.revision.clone()),
                        plan_hash: None,
                    });
                }
                if node.failure_policy == nod_domain::provider::IntegrationFailurePolicy::Abort {
                    return Ok(Some((name, detail)));
                }
                continue;
            };
            let result = if converge_history && spec.apply {
                execute_integration_convergence(&self.ctx, spec, state_dir, &plan.revision).await
            } else {
                execute_integration(&self.ctx, spec, state_dir, &plan.revision).await
            };
            let apply_false_changes = !spec.apply && result.planned > 0;
            let failed = matches!(
                result.outcome,
                nod_domain::control::IntegrationRunOutcome::Failed
                    | nod_domain::control::IntegrationRunOutcome::Refused
                    | nod_domain::control::IntegrationRunOutcome::Deferred
            ) || result.error.is_some()
                || apply_false_changes;
            let detail = if apply_false_changes {
                Some(format!("apply=false: {} change(s) planned", result.planned))
            } else {
                result.error.clone().or_else(|| result.detail.clone())
            };
            let node_state = if failed {
                GitOpsIntegrationRolloutState::Failed
            } else {
                GitOpsIntegrationRolloutState::Succeeded
            };
            // Any node that actually changed provider state is a rollback
            // candidate, including one whose run failed after a partial apply.
            if spec.apply && result.applied > 0 {
                applied_in_run.push(name.clone());
            }
            let plan_hash = (!result.plan_hash.is_empty()).then(|| result.plan_hash.clone());
            recorder
                .finish_integration(
                    &name,
                    node_state,
                    plan_hash.clone(),
                    detail.clone(),
                    result.applied,
                    result.planned,
                )
                .await?;
            if let Some(sink) = self.ctx.event_sink() {
                sink.emit(Event::IntegrationFinished {
                    integration: name.clone(),
                    outcome: result.outcome,
                    detail: detail.clone(),
                    revision: Some(plan.revision.clone()),
                    plan_hash: plan_hash.clone(),
                });
            }
            if failed
                && node.failure_policy == nod_domain::provider::IntegrationFailurePolicy::Abort
            {
                return Ok(Some((
                    name,
                    detail.unwrap_or_else(|| "integration node failed".to_string()),
                )));
            }
        }
        Ok(None)
    }

    /// Converges applied integration nodes back to their previous verified
    /// declarations in reverse topological order after a failed rollout.
    async fn rollback_applied_integrations(
        &self,
        plan: &GitOpsPlan,
        recorder: &RolloutRecorder,
        state_dir: &Path,
        applied: &[String],
        auto_rollback: bool,
    ) -> Result<(), NodError> {
        if applied.is_empty() {
            return Ok(());
        }
        if !auto_rollback {
            let detail = "rollback not attempted: auto_rollback=false";
            let timestamp = nod_domain::time::now();
            recorder
                .update(|state| {
                    for name in applied {
                        if let Some(entry) = state.integrations.get_mut(name) {
                            entry.detail = Some(detail.to_string());
                            entry.updated_at = Some(timestamp);
                        }
                    }
                })
                .await?;
            return Ok(());
        }
        let state_port = match self.ctx.integration_state() {
            Ok(port) => port,
            Err(error) => {
                for name in applied {
                    Self::mark_rollback_failure(
                        recorder,
                        name,
                        format!("rollback failed: integration state unavailable: {error}"),
                    )
                    .await?;
                }
                return Ok(());
            }
        };
        for name in applied.iter().rev() {
            let history = match state_port.load_revisions(state_dir, name) {
                Ok(Some(history)) => history,
                Ok(None) => {
                    Self::mark_rollback_failure(
                        recorder,
                        name,
                        "rollback failed: no verified declaration history".to_string(),
                    )
                    .await?;
                    continue;
                }
                Err(error) => {
                    Self::mark_rollback_failure(
                        recorder,
                        name,
                        format!("rollback failed: cannot read declaration history: {error}"),
                    )
                    .await?;
                    continue;
                }
            };
            let Some(target) = history.rollback_target() else {
                Self::mark_rollback_failure(
                    recorder,
                    name,
                    "rollback failed: no previous verified declaration".to_string(),
                )
                .await?;
                continue;
            };
            let from_revision = history
                .active()
                .map(|entry| entry.revision.clone())
                .unwrap_or_else(|| plan.revision.clone());
            let to_revision = target.revision.clone();
            let target_entry = resolved_from_verified_revision(name, target);
            if let Some(sink) = self.ctx.event_sink() {
                sink.emit(Event::IntegrationStarted {
                    integration: name.clone(),
                    revision: Some(to_revision.clone()),
                });
            }
            let result =
                execute_integration_convergence(&self.ctx, &target_entry, state_dir, &to_revision)
                    .await;
            let plan_hash = (!result.plan_hash.is_empty()).then(|| result.plan_hash.clone());
            let success = result.verified_complete;
            let detail = if success {
                format!("rolled back from {from_revision} to {to_revision}")
            } else {
                format!(
                    "rollback from {from_revision} to {to_revision} failed: {}",
                    result
                        .error
                        .clone()
                        .or_else(|| result.detail.clone())
                        .unwrap_or_else(|| "rollback did not verify".to_string())
                )
            };
            if let Some(sink) = self.ctx.event_sink() {
                sink.emit(Event::IntegrationFinished {
                    integration: name.clone(),
                    outcome: result.outcome,
                    detail: Some(detail.clone()),
                    revision: Some(to_revision),
                    plan_hash: plan_hash.clone(),
                });
            }
            recorder
                .finish_integration(
                    name,
                    if success {
                        GitOpsIntegrationRolloutState::RolledBack
                    } else {
                        GitOpsIntegrationRolloutState::Failed
                    },
                    plan_hash,
                    Some(detail),
                    result.applied,
                    result.planned,
                )
                .await?;
        }
        Ok(())
    }

    async fn mark_rollback_failure(
        recorder: &RolloutRecorder,
        name: &str,
        detail: String,
    ) -> Result<(), NodError> {
        let timestamp = nod_domain::time::now();
        recorder
            .update(|state| {
                if let Some(entry) = state.integrations.get_mut(name) {
                    entry.state = GitOpsIntegrationRolloutState::Failed;
                    entry.detail = Some(detail);
                    entry.finished_at = Some(timestamp);
                    entry.updated_at = Some(timestamp);
                }
            })
            .await
    }

    /// Builds the deployment policy from the sync options and policy
    /// constraints (canary hold is a minimum, health requirement additive).
    fn deployment_options(
        options: &SyncOptions,
        cycle_id: &CycleId,
        constraints: &PolicyConstraints,
    ) -> Result<DeploymentOptions, NodError> {
        let strategy = options.strategy.clone();
        if options.concurrency == 0 {
            return Err(NodError::config("--concurrency must be at least 1"));
        }
        let (canary_hold_secs, require_canary_healthy) = constraints
            .effective_canary_gate(options.canary_hold_secs, options.require_canary_healthy);
        Ok(DeploymentOptions {
            concurrency: options.concurrency,
            strategy,
            batch_size: options.batch_size,
            fail_fast: options.fail_fast,
            auto_rollback: options.auto_rollback,
            dry_run: false,
            action: DeploymentAction::Switch,
            verbose: options.verbose,
            out_link: None,
            run_id: Some(RunId(cycle_id.as_str().to_string())),
            canary_hold_secs,
            require_canary_healthy,
            build_max_parallel: options.build_max_parallel,
        })
    }

    /// Records a cycle that failed before any host was deployed.
    ///
    /// The revision is attempted, not applied: the state takes a failure and
    /// its backoff, and the report says how many hosts failed while keeping
    /// the observations of the others.
    #[allow(clippy::too_many_arguments)]
    fn pre_deployment_failure(
        state: &mut SyncState,
        reports: Vec<SyncHostReport>,
        head: String,
        previous_revision: Option<String>,
        plan_hash: Option<String>,
        gitops_plan: Option<GitOpsPlan>,
        fetch_ms: Option<u64>,
        evaluate_ms: Option<u64>,
    ) -> SyncReport {
        let failed_hosts = reports
            .iter()
            .filter(|host| host.result.is_failure())
            .count();
        let backoff = state.record_failure(now_secs(), head.clone());
        state.last_attempt_rev = Some(head.clone());
        SyncReport {
            revision: head,
            previous_revision,
            applied: false,
            verified: false,
            hosts: reports,
            refused: None,
            error: Some(format!("{failed_hosts} host(s) failed before deployment")),
            backoff_secs: backoff,
            plan: Vec::new(),
            plan_hash,
            gitops_plan: gitops_plan.map(Box::new),
            integrations: Default::default(),
            fetch_ms,
            evaluate_ms,
            deploy_ms: None,
            total_ms: None,
        }
    }

    /// Orders hosts so infrastructure the reconciler needs is deployed last.
    /// Hosts in `last_hosts` and the executing host declare a dependency on
    /// every other target, which the existing DAG planner turns into a final
    /// wave.
    /// Records what a failed probe means for host memory.
    ///
    /// A refusal is stored as a defect, an unanswered probe as an outage: the
    /// operator has to be able to tell "the key is wrong" from "the machine is
    /// off", and only one of those resolves itself with time.
    fn observe_probe_error(
        state: &mut SyncState,
        host: &str,
        now: u64,
        policy: &RetryPolicy,
        error: &NodError,
    ) {
        match error {
            NodError::Auth { detail } => state.observe_misconfigured(host, now, detail.clone()),
            _ => {
                state.observe_offline(host, now, policy);
            }
        }
    }

    /// Hosts with a remembered non-reachable condition, rendered as reports.
    ///
    /// Availability is read from the current host profile: an offline
    /// intermittent host is pending (Unreachable), while a misconfigured host
    /// is an observed defect (Failed) for either availability.
    fn away_reports(state: &SyncState, hosts: &[HostEntity]) -> Vec<SyncHostReport> {
        state
            .hosts
            .iter()
            .filter(|(name, memory)| {
                memory.condition != HostCondition::Reachable
                    && hosts.iter().any(|host| host.name == **name)
            })
            .map(|(name, memory)| {
                let availability = hosts
                    .iter()
                    .find(|host| host.name == *name)
                    .map(HostEntity::availability)
                    .unwrap_or_default();
                match &memory.condition {
                    HostCondition::Offline {
                        since, attempts, ..
                    } => {
                        let detail = match availability {
                            HostAvailability::Intermittent => format!(
                                "offline since {since} ({attempts} probe(s) failed; intermittent, pending)"
                            ),
                            HostAvailability::AlwaysOn => format!(
                                "offline since {since} ({attempts} probe(s) failed; always-on, blocking)"
                            ),
                        };
                        SyncHostReport::new(name.clone(), SyncHostResult::Unreachable)
                            .with_detail(detail)
                    }
                    HostCondition::Misconfigured { detail, .. } => {
                        SyncHostReport::new(name.clone(), SyncHostResult::Failed)
                            .with_detail(detail.clone())
                    }
                    HostCondition::Reachable => SyncHostReport::new(
                        name.clone(),
                        SyncHostResult::Unchanged,
                    ),
                }
            })
            .collect()
    }

    /// Whether every report is settled under the availability rule.
    ///
    /// An unreachable `intermittent` host is pending/absent and non-blocking;
    /// an unreachable `always-on` host, a misconfigured host (reported as
    /// `Failed`) or any failure/rollback/skip keeps the fleet unsettled.
    fn fleet_settled(reports: &[SyncHostReport], hosts: &[HostEntity]) -> bool {
        reports.iter().all(|report| {
            if report.result.is_settled() {
                return true;
            }
            if report.result == SyncHostResult::Unreachable {
                return hosts
                    .iter()
                    .find(|host| host.name == report.host)
                    .is_some_and(|host| host.availability() == HostAvailability::Intermittent);
            }
            false
        })
    }

    /// Whether a completed rollout's saved state can record this host.
    fn saved_rollout_matches_host(saved: &GitOpsRolloutState, host: &HostEntity) -> bool {
        if !saved.hosts.contains_key(&host.name) {
            return false;
        }
        match saved.plan.as_deref() {
            Some(plan) => plan
                .targets
                .iter()
                .any(|target| target.host == host.name && target.closure_attr == host.closure_attr),
            None => true,
        }
    }

    fn order_last(mut hosts: Vec<HostEntity>, last_hosts: &[String]) -> Vec<HostEntity> {
        let last: Vec<String> = hosts
            .iter()
            .filter(|h| h.is_self || last_hosts.iter().any(|name| name == &h.name))
            .map(|h| h.name.clone())
            .collect();
        if last.is_empty() {
            return hosts;
        }
        let others: Vec<String> = hosts
            .iter()
            .filter(|h| !last.contains(&h.name))
            .map(|h| h.name.clone())
            .collect();
        for host in hosts.iter_mut() {
            if last.contains(&host.name) {
                for name in &others {
                    if !host.nod_config.rollout.depends_on.contains(name) {
                        host.nod_config.rollout.depends_on.push(name.clone());
                    }
                }
            }
        }
        hosts
    }

    /// Maps a pipeline outcome to the sync report vocabulary.
    ///
    /// A degraded host is a failed cycle (ADR-029 §6): the activation returned
    /// zero, but the deployment broke something, and calling that `deployed`
    /// would make the report green about its own damage.
    fn map_outcome(outcome: &HostOutcome) -> SyncHostReport {
        let mut result = match outcome.state {
            DeploymentState::Completed => SyncHostResult::Deployed,
            DeploymentState::RolledBack => SyncHostResult::RolledBack,
            DeploymentState::Failed => SyncHostResult::Failed,
            _ => SyncHostResult::Skipped,
        };
        let mut detail = outcome.failure.clone();
        match &outcome.health_verdict {
            Some(HealthVerdict::Degraded { problems }) => {
                result = SyncHostResult::Failed;
                detail = Some(format!(
                    "degraded after activation: {}",
                    problems.join(", ")
                ));
            }
            Some(HealthVerdict::Unverified { reason }) => {
                detail = Some(format!("unverified: {reason}"));
            }
            Some(HealthVerdict::PendingReboot) => {
                detail = Some("reboot required before the change takes effect".to_string());
            }
            Some(HealthVerdict::DegradedPreExisting { problems }) => {
                detail = Some(format!("pre-existing degradation: {}", problems.join(", ")));
            }
            Some(HealthVerdict::Healthy) | None => {}
        }

        let mut report = SyncHostReport::new(outcome.host_name.clone(), result)
            .with_health(outcome.health_verdict.clone())
            .with_duration_ms(outcome.duration_ms);
        if let Some(detail) = detail {
            report = report.with_detail(detail);
        }
        report
    }

    /// Runs the configured notification commands; failures are logged, never
    /// allowed to fail the cycle.
    async fn notify(&self, report: &SyncReport, options: &SyncOptions) {
        if options.notify.is_empty() {
            return;
        }
        let payload = match serde_json::to_vec(report) {
            Ok(payload) => payload,
            Err(e) => {
                tracing::warn!("cannot serialize sync report for notify hooks: {e}");
                return;
            }
        };

        let Some(runner) = self.ctx.process_runner_opt() else {
            tracing::warn!("notify hooks configured but no process runner is bound");
            return;
        };
        for command in &options.notify {
            let args = vec!["-c".to_string(), command.clone()];
            if let Err(e) = runner
                .run(Path::new("sh"), &args, Some(payload.clone()))
                .await
            {
                tracing::warn!("notify hook '{command}' failed: {e}");
            }
        }
    }
}

/// Rollout store wrapper for late intermittent-host catch-up (ADR-090).
///
/// The completed rollout remains the authoritative record: its phase,
/// revision, plan hash, authority epoch, plan snapshot, integrations and
/// untouched hosts are never replaced. Only the allowed returning hosts'
/// entries, pending permits and timestamps pass through to the real store, so
/// pull permit sequences advance durably while a crash mid-catch-up can resume.
struct CatchUpRolloutStore {
    inner: Arc<dyn GitOpsRolloutStatePort>,
    base: GitOpsRolloutState,
    allowed: BTreeSet<String>,
}

impl CatchUpRolloutStore {
    fn new(
        inner: Arc<dyn GitOpsRolloutStatePort>,
        base: GitOpsRolloutState,
        allowed: BTreeSet<String>,
    ) -> Self {
        Self {
            inner,
            base,
            allowed,
        }
    }
}

#[async_trait::async_trait]
impl GitOpsRolloutStatePort for CatchUpRolloutStore {
    async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
        self.inner.load().await
    }

    async fn save(&self, candidate: &GitOpsRolloutState) -> Result<(), NodError> {
        let mut merged = self.base.clone();
        for host in &self.allowed {
            if let Some(entry) = candidate.hosts.get(host) {
                merged.hosts.insert(host.clone(), entry.clone());
            }
            match candidate.pending_permits.get(host) {
                Some(pending) => {
                    merged.pending_permits.insert(host.clone(), pending.clone());
                }
                None => {
                    merged.pending_permits.remove(host);
                }
            }
        }
        merged.updated_at = candidate.updated_at;
        merged.normalize();
        self.inner.save(&merged).await
    }

    async fn reset(&self) -> Result<(), NodError> {
        self.inner.reset().await
    }
}

fn preview_integration_states(
    plan: &GitOpsPlan,
) -> std::collections::BTreeMap<String, nod_domain::rollout::GitOpsIntegrationRollout> {
    let timestamp = nod_domain::time::now();
    plan.integrations
        .iter()
        .map(|node| {
            (
                node.name.clone(),
                nod_domain::rollout::GitOpsIntegrationRollout {
                    name: node.name.clone(),
                    phase: node.phase,
                    state: GitOpsIntegrationRolloutState::Skipped,
                    revision: node.revision.clone(),
                    plan_hash: None,
                    failure_policy: node.failure_policy,
                    detail: Some("not applied during preview".to_string()),
                    started_at: None,
                    finished_at: None,
                    updated_at: Some(timestamp),
                    applied: 0,
                    planned: 0,
                },
            )
        })
        .collect()
}

fn ordered_integration_nodes(
    plan: &GitOpsPlan,
    phase: GitOpsIntegrationPhase,
) -> Result<Vec<String>, NodError> {
    use std::collections::{BTreeMap, BTreeSet};
    let nodes: BTreeMap<&str, &GitOpsIntegrationNode> = plan
        .integrations
        .iter()
        .map(|node| (node.name.as_str(), node))
        .collect();
    let mut remaining: BTreeSet<&str> = nodes
        .values()
        .filter(|node| node.phase == phase)
        .map(|node| node.name.as_str())
        .collect();
    let mut done: BTreeSet<&str> = BTreeSet::new();
    let mut ordered = Vec::new();
    while !remaining.is_empty() {
        let next = remaining.iter().copied().find(|name| {
            nodes[*name].depends_on.iter().all(|dep| {
                let Some(dependency) = nodes.get(dep.as_str()) else {
                    return true;
                };
                dependency.phase != phase || done.contains(dep.as_str())
            })
        });
        let Some(next) = next else {
            return Err(NodError::gitops(
                "gitops.plan_invalid",
                format!("integration dependency cycle in the {phase:?} phase"),
            ));
        };
        remaining.remove(next);
        done.insert(next);
        ordered.push(next.to_string());
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::actor::Actor;
    use nod_domain::closure::{ClosureRequest, DeclaredClosure, RealizedClosure, TargetResult};
    use nod_domain::config::{FleetDefaults, HostOverrides};
    use nod_domain::governance::PolicyDocument;
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::BuilderHost;
    use nod_domain::ports::config_store::ConfigStorePort;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use nod_domain::ports::git::GitPort;
    use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
    use nod_domain::ports::sync_state::SyncStatePort;
    use nod_domain::rollout::{GitOpsHostRolloutState, GitOpsRolloutPhase, GitOpsRolloutState};
    use std::path::PathBuf;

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
        Deployer {}
        #[async_trait]
        impl DeployerPort for Deployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
        }
    }

    mock! {
        Evaluator {}
        #[async_trait]
        impl EvaluatorPort for Evaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
            async fn resolve_closures(&self, flake_path: &Path, requests: &[ClosureRequest], verbose: bool) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError>;
            async fn realize_closures<'a>(&self, flake_path: &Path, requests: &[ClosureRequest], builder: Option<&'a BuilderHost>, verbose: bool) -> Result<Vec<TargetResult<RealizedClosure>>, NodError>;
        }
    }

    fn resolved(requests: &[ClosureRequest], out: &str) -> Vec<TargetResult<DeclaredClosure>> {
        requests
            .iter()
            .map(|request| TargetResult {
                target: request.target.clone(),
                result: Ok(DeclaredClosure {
                    target: request.target.clone(),
                    drv_path: PathBuf::from("/nix/store/resolved.drv"),
                    out_path: PathBuf::from(out),
                }),
            })
            .collect()
    }

    fn realized(requests: &[ClosureRequest], path: &str) -> Vec<TargetResult<RealizedClosure>> {
        requests
            .iter()
            .map(|request| TargetResult {
                target: request.target.clone(),
                result: Ok(RealizedClosure {
                    target: request.target.clone(),
                    path: PathBuf::from(path),
                    provenance: None,
                }),
            })
            .collect()
    }

    struct PinnedSourceEvaluator {
        paths: Arc<std::sync::Mutex<Vec<PathBuf>>>,
    }

    #[async_trait]
    impl EvaluatorPort for PinnedSourceEvaluator {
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
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("not used"))
        }

        async fn resolve_source_snapshot(
            &self,
            _: &Path,
            fallback_revision: &str,
        ) -> Result<nod_domain::gitops::SourceSnapshot, NodError> {
            Ok(nod_domain::gitops::SourceSnapshot {
                revision: if fallback_revision.is_empty() {
                    "bbb".into()
                } else {
                    fallback_revision.to_string()
                },
                source_path: PathBuf::from("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source"),
                digest: Some("sha256-source".into()),
                pinned: true,
            })
        }

        async fn resolve_closures(
            &self,
            flake_path: &Path,
            requests: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            self.paths.lock().unwrap().push(flake_path.to_path_buf());
            Ok(resolved(requests, "/nix/store/new"))
        }
    }

    #[tokio::test]
    async fn sync_pins_immutable_source_snapshot_in_plan_and_inspection() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let evaluator = Arc::new(PinnedSourceEvaluator {
            paths: paths.clone(),
        });
        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        let ctx = Arc::new(
            AppContext::new(evaluator, Arc::new(deployer), Arc::new(MockDeployer::new()))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let mut options = options();
        options.dry_run = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(vec![host()]) })
            .await
            .unwrap();
        assert_eq!(
            paths.lock().unwrap().as_slice(),
            &[PathBuf::from(
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source"
            )]
        );
        let plan = *report.gitops_plan.expect("plan");
        assert!(plan.source.pinned);
        assert_eq!(plan.source.revision, "bbb");
        assert_eq!(plan.source.digest.as_deref(), Some("sha256-source"));
        assert_eq!(
            plan.source.source_path,
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-source"
        );
    }

    #[test]
    fn deployment_options_reject_unknown_strategy() {
        assert!(RolloutStrategy::parse("nope").is_none());
        assert!(serde_json::from_str::<SyncOptions>(r#"{"strategy":"nope"}"#).is_err());
    }

    #[test]
    fn deployment_options_reject_zero_concurrency() {
        let options = SyncOptions {
            concurrency: 0,
            ..Default::default()
        };
        assert!(SyncReconcilerUseCase::deployment_options(
            &options,
            &CycleId::generate(),
            &PolicyConstraints::default()
        )
        .is_err());
    }

    #[test]
    fn fleet_settled_excuses_only_absent_intermittent_hosts() {
        let now = 200_000;
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        let mut server = HostEntity::new("server", "10.0.0.1", false);
        server.nod_config.availability = HostAvailability::AlwaysOn;
        let mut laptop = HostEntity::new("laptop", "10.0.0.2", false);
        laptop.nod_config.availability = HostAvailability::Intermittent;
        let hosts = vec![server, laptop];

        let mut state = SyncState::new("repo", "main");
        state.observe_reachable("server", now);
        state.observe_offline("laptop", 1, &policy);
        let reports = SyncReconcilerUseCase::away_reports(&state, &hosts);
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].host, "laptop");
        assert_eq!(reports[0].result, SyncHostResult::Unreachable);
        assert!(reports[0]
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("pending"));
        assert!(SyncReconcilerUseCase::fleet_settled(&reports, &hosts));

        // Always-on offline is blocking, even past the gone label threshold.
        state.observe_offline("server", 1, &policy);
        let reports = SyncReconcilerUseCase::away_reports(&state, &hosts);
        assert!(!SyncReconcilerUseCase::fleet_settled(&reports, &hosts));
        assert!(reports
            .iter()
            .find(|report| report.host == "server")
            .and_then(|report| report.detail.as_deref())
            .is_some_and(|detail| detail.contains("blocking")));

        // Misconfigured is the same observed defect for either availability.
        state.observe_misconfigured("laptop", now, "permission denied");
        let reports = SyncReconcilerUseCase::away_reports(&state, &hosts);
        let laptop_report = reports
            .iter()
            .find(|report| report.host == "laptop")
            .unwrap();
        assert_eq!(laptop_report.result, SyncHostResult::Failed);
        assert!(!SyncReconcilerUseCase::fleet_settled(&reports, &hosts));
    }

    #[test]
    fn outcomes_map_to_settled_results() {
        let completed = HostOutcome::new("a", DeploymentState::Completed);
        assert_eq!(
            SyncReconcilerUseCase::map_outcome(&completed).result,
            SyncHostResult::Deployed
        );
        let failed = HostOutcome::new("b", DeploymentState::Failed);
        assert_eq!(
            SyncReconcilerUseCase::map_outcome(&failed).result,
            SyncHostResult::Failed
        );
    }

    #[test]
    fn a_degraded_activation_maps_to_a_failed_cycle() {
        use nod_domain::health::HealthVerdict;

        let mut outcome = HostOutcome::new("a", DeploymentState::Completed);
        outcome.health_verdict = Some(HealthVerdict::Degraded {
            problems: vec!["crowdsec.service".to_string()],
        });

        let report = SyncReconcilerUseCase::map_outcome(&outcome);
        assert_eq!(report.result, SyncHostResult::Failed);
        assert!(report
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("crowdsec"));
        assert_eq!(report.health, outcome.health_verdict);
    }

    #[test]
    fn an_idle_cycle_preserves_but_does_not_create_a_verified_marker() {
        let mut state = SyncState::new("repo", "main");
        assert_ne!(state.last_verified_rev.as_deref(), Some("abc"));

        state.record_success("abc");
        assert_eq!(state.last_verified_rev.as_deref(), Some("abc"));

        // A later idle cycle must not clear it.
        state.record_deployed("abc");
        assert_eq!(state.last_verified_rev.as_deref(), Some("abc"));
    }

    #[test]
    fn self_host_moves_behind_the_others() {
        let mut a = HostEntity::new("a", "10.0.0.1", false);
        let self_host = HostEntity::new("gateway", "10.0.0.2", true);
        a.nod_config.rollout.depends_on = Vec::new();
        let ordered = SyncReconcilerUseCase::order_last(vec![self_host, a], &[]);
        let gateway = ordered.iter().find(|h| h.name == "gateway").unwrap();
        assert!(gateway
            .nod_config
            .rollout
            .depends_on
            .contains(&"a".to_string()));
    }

    fn host() -> HostEntity {
        HostEntity::new("atlas", "10.0.0.8", true)
    }

    fn options() -> SyncOptions {
        SyncOptions {
            targets: vec!["atlas".to_string()],
            ..Default::default()
        }
    }

    fn context(
        git: MockGit,
        store: MockState,
        evaluator: MockEvaluator,
        deployer: MockDeployer,
    ) -> Arc<AppContext> {
        Arc::new(
            AppContext::new(
                Arc::new(evaluator),
                Arc::new(deployer),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store)),
        )
    }

    #[tokio::test]
    async fn an_unchanged_proven_revision_does_not_build_or_deploy() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("aaa".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        // The health refresh is not this test's subject; keep it out of the way.
        state.last_verification_at = Some(nod_domain::sync::now_secs());
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(report.applied);
        assert!(report.verified, "the marker is preserved");
        assert!(report.hosts.is_empty());
    }

    #[tokio::test]
    async fn an_unchanged_cycle_without_a_marker_does_not_create_one() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("aaa".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_deployed("aaa");
        state.last_verification_at = Some(nod_domain::sync::now_secs());

        let saved = Arc::new(std::sync::Mutex::new(None));
        let captured = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |state: &SyncState| {
            *captured.lock().unwrap() = Some(state.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(report.applied);
        assert!(!report.verified);
        assert_eq!(
            saved.lock().unwrap().as_ref().unwrap().last_verified_rev,
            None,
            "an idle cycle must not invent a verified marker"
        );
    }

    #[tokio::test]
    async fn a_new_revision_deploys_only_the_drifted_host() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/new")));
        evaluator
            .expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| requests.len() == 1 && requests[0].declared.is_some())
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(report.applied, "report: {report:?}");
        assert_eq!(report.deployed().len(), 1);
    }

    #[tokio::test]
    async fn only_drifted_hosts_are_realized() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| {
                Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Ok(DeclaredClosure {
                            target: request.target.clone(),
                            drv_path: PathBuf::from("/nix/store/resolved.drv"),
                            out_path: PathBuf::from(if request.target == "atlas" {
                                "/nix/store/new"
                            } else {
                                "/nix/store/current"
                            }),
                        }),
                    })
                    .collect())
            });
        evaluator
            .expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| requests.len() == 1 && requests[0].target == "atlas")
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer.expect_current_closure().returning(|host| {
            Ok(Some(PathBuf::from(if host.name == "atlas" {
                "/nix/store/old"
            } else {
                "/nix/store/current"
            })))
        });
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, _, _, _| host.name == "atlas")
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = context(git, store, evaluator, deployer);
        let options = SyncOptions {
            targets: vec!["atlas".to_string(), "juno".to_string()],
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![
                    HostEntity::new("atlas", "atlas", true),
                    HostEntity::new("juno", "juno", true),
                ])
            })
            .await
            .unwrap();

        assert!(report.applied, "report: {report:?}");
        assert_eq!(report.deployed().len(), 1);
        let juno = report
            .hosts
            .iter()
            .find(|host| host.host == "juno")
            .unwrap();
        assert_eq!(juno.result, SyncHostResult::Unchanged);
    }

    #[tokio::test]
    async fn fail_fast_does_not_activate_when_a_resolution_failed() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| {
                Ok(requests
                    .iter()
                    .map(|request| {
                        let result = if request.target == "atlas" {
                            Err(NodError::evaluation("broken declaration"))
                        } else {
                            Ok(DeclaredClosure {
                                target: request.target.clone(),
                                drv_path: PathBuf::from("/nix/store/new.drv"),
                                out_path: PathBuf::from("/nix/store/new"),
                            })
                        };
                        TargetResult {
                            target: request.target.clone(),
                            result,
                        }
                    })
                    .collect())
            });
        evaluator.expect_realize_closures().times(0);
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer.expect_deploy_and_activate().times(0);

        let ctx = context(git, store, evaluator, deployer);
        let mut options = SyncOptions {
            targets: vec!["atlas".to_string(), "juno".to_string()],
            ..Default::default()
        };
        options.fail_fast = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![
                    HostEntity::new("atlas", "atlas", true),
                    HostEntity::new("juno", "juno", true),
                ])
            })
            .await
            .unwrap();

        assert!(!report.applied);
        assert!(report.error.is_some());
        assert!(report.backoff_secs > 0);
        assert!(report
            .hosts
            .iter()
            .any(|host| host.result == SyncHostResult::Failed));
        assert!(report
            .hosts
            .iter()
            .any(|host| host.result == SyncHostResult::Skipped));
    }

    #[tokio::test]
    async fn a_resolution_failure_does_not_block_healthy_hosts_without_fail_fast() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| {
                Ok(requests
                    .iter()
                    .map(|request| {
                        let result = if request.target == "atlas" {
                            Err(NodError::evaluation("broken declaration"))
                        } else {
                            Ok(DeclaredClosure {
                                target: request.target.clone(),
                                drv_path: PathBuf::from("/nix/store/new.drv"),
                                out_path: PathBuf::from("/nix/store/new"),
                            })
                        };
                        TargetResult {
                            target: request.target.clone(),
                            result,
                        }
                    })
                    .collect())
            });
        evaluator
            .expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| requests.len() == 1 && requests[0].target == "juno")
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, _, _, _| host.name == "juno")
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = context(git, store, evaluator, deployer);
        let options = SyncOptions {
            targets: vec!["atlas".to_string(), "juno".to_string()],
            fail_fast: false,
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![
                    HostEntity::new("atlas", "atlas", true),
                    HostEntity::new("juno", "juno", true),
                ])
            })
            .await
            .unwrap();

        assert!(!report.applied);
        assert!(report.error.is_some());
        let atlas = report
            .hosts
            .iter()
            .find(|host| host.host == "atlas")
            .unwrap();
        assert_eq!(atlas.result, SyncHostResult::Failed);
        let juno = report
            .hosts
            .iter()
            .find(|host| host.host == "juno")
            .unwrap();
        assert_eq!(juno.result, SyncHostResult::Deployed);
    }

    #[tokio::test]
    async fn a_dirty_worktree_is_refused_before_any_build() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(true));
        git.expect_local_head().returning(|_| Ok("aaa".into()));

        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(report.refused.is_some());
        assert!(!report.applied);
    }

    #[tokio::test]
    async fn an_older_target_is_refused_without_activating() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("old".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(false));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(report
            .refused
            .as_deref()
            .unwrap_or_default()
            .contains("downgrade"));
    }

    #[tokio::test]
    async fn dry_run_reports_drift_without_activating() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);
        evaluator.expect_realize_closures().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));

        let mut options = options();
        options.dry_run = true;

        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(vec![host()]) })
            .await
            .unwrap();

        assert!(!report.applied);
        assert_eq!(report.hosts.len(), 1);
        assert_eq!(report.hosts[0].result, SyncHostResult::Skipped);
        assert_eq!(report.plan.len(), 1, "a plan describes the drifted host");
        assert!(report.plan[0].current.is_some());
        let hash = report
            .plan_hash
            .as_deref()
            .expect("dry-run returns plan_hash");
        assert!(hash.starts_with("sha256:"));
        assert_eq!(hash.len(), 7 + 64);
        let gitops = report.gitops_plan.as_ref().expect("full GitOps plan");
        assert_eq!(gitops.plan_hash, hash);
        assert_eq!(gitops.revision, "bbb");
        assert_eq!(gitops.source.source_path, "/repo");
        assert_eq!(gitops.targets.len(), 1);
        assert_eq!(gitops.targets[0].host, "atlas");
        assert!(gitops.targets[0].drifted);
        assert!(!gitops.build_groups.is_empty());
        assert_eq!(gitops.distribution.len(), 1);
        assert!(!gitops.waves.waves.is_empty());
        assert_eq!(
            gitops.plan_hash,
            gitops.compute_hash(),
            "plan hash must be canonical over serialized plan fields"
        );
    }

    #[tokio::test]
    async fn a_preview_does_not_integrate_a_behind_checkout() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        // No fetch/ff expectation: a preview that integrates would panic here.

        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let ctx = context(git, store, evaluator, MockDeployer::new());
        let mut options = options();
        options.dry_run = true;

        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(vec![host()]) })
            .await
            .unwrap();

        assert!(
            report
                .refused
                .as_deref()
                .unwrap_or_default()
                .contains("behind"),
            "a preview must say it cannot see the new revision: {report:?}"
        );
    }

    #[tokio::test]
    async fn an_unreachable_host_is_skipped_not_failed() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer
            .expect_check_reachability()
            .returning(|_| Ok(false));

        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(
            !report.applied,
            "an unobserved fleet is not a reconciled fleet"
        );
        assert!(
            report.error.is_none(),
            "an unreachable host is not a failure"
        );
        assert_eq!(report.hosts.len(), 1);
        assert_eq!(report.hosts[0].result, SyncHostResult::Unreachable);
    }

    #[tokio::test]
    async fn an_unreachable_cycle_records_the_revision_but_keeps_probing() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let saved = std::sync::Arc::new(std::sync::Mutex::new(Vec::<SyncState>::new()));
        let saved_for_load = saved.clone();
        let mut store = MockState::new();
        store.expect_load().returning(move || {
            let current = saved_for_load.lock().unwrap().last().cloned();
            Ok(Some(current.unwrap_or_else(|| {
                let mut seed = SyncState::new("origin/main", "main");
                seed.record_success("aaa");
                seed
            })))
        });
        let saved_for_save = saved.clone();
        store.expect_save().returning(move |next| {
            saved_for_save.lock().unwrap().push(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer
            .expect_check_reachability()
            .returning(|_| Ok(false));

        let ctx = context(git, store, evaluator, deployer);
        SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                let mut client = host();
                client.nod_config.availability = HostAvailability::Intermittent;
                Ok(vec![client])
            })
            .await
            .unwrap();

        let last = saved.lock().unwrap().last().cloned().unwrap();
        assert_eq!(
            last.last_applied_rev.as_deref(),
            Some("bbb"),
            "the observed fleet reached the revision"
        );
        assert!(
            matches!(
                last.host("atlas").map(|memory| &memory.condition),
                Some(HostCondition::Offline { .. })
            ),
            "the missing host is remembered as offline instead of forcing a full sweep"
        );
    }

    #[tokio::test]
    async fn probe_only_cycle_does_not_rebuild_when_hosts_stay_unreachable() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.observe_offline(
            "atlas",
            now_secs().saturating_sub(120),
            &RetryPolicy::from_options(&options()),
        );
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(false));

        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(!report.applied, "nothing was observed, so nothing settled");
        assert_eq!(report.hosts.len(), 1);
        assert_eq!(report.hosts[0].result, SyncHostResult::Unreachable);
    }

    #[tokio::test]
    async fn a_returning_host_triggers_a_full_check() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.observe_offline(
            "atlas",
            now_secs().saturating_sub(120),
            &RetryPolicy::from_options(&options()),
        );
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/current")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/current"))));

        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();

        assert!(
            report.applied,
            "a reachable, current host settles the fleet"
        );
        assert_eq!(report.hosts[0].result, SyncHostResult::Unchanged);
    }

    struct RecordingSink {
        events: std::sync::Mutex<Vec<Event>>,
    }

    impl nod_domain::ports::events::EventSink for RecordingSink {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn ctx_with_sink(
        git: MockGit,
        store: MockState,
        evaluator: MockEvaluator,
        deployer: MockDeployer,
        sink: Arc<RecordingSink>,
    ) -> Arc<AppContext> {
        Arc::new(
            AppContext::new(
                Arc::new(evaluator),
                Arc::new(deployer),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store))
            .with_event_sink(sink),
        )
    }

    #[tokio::test]
    async fn cycle_emits_started_and_finished_on_refusal() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(true));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ctx_with_sink(
            git,
            store,
            MockEvaluator::new(),
            MockDeployer::new(),
            sink.clone(),
        );
        let cycle_id = CycleId("cycle-refused".to_string());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once_with_trigger(
                Path::new("/repo"),
                &options(),
                TriggerKind::Schedule,
                Some(cycle_id.clone()),
                || async { Ok(vec![host()]) },
            )
            .await
            .unwrap();
        assert!(report.refused.is_some());
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        match &events[0] {
            Event::CycleStarted {
                cycle_id: started_id,
                trigger,
            } => {
                assert_eq!(started_id, &cycle_id);
                assert_eq!(*trigger, TriggerKind::Schedule);
            }
            other => panic!("unexpected first event: {other:?}"),
        }
        match &events[1] {
            Event::CycleFinished {
                cycle_id: finished_id,
                report: finished_report,
            } => {
                assert_eq!(finished_id, &cycle_id);
                assert!(finished_report.refused.is_some());
            }
            other => panic!("unexpected last event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cycle_emits_finished_with_synthesized_failed_report_on_error() {
        let mut git = MockGit::new();
        git.expect_is_dirty()
            .returning(|_| Err(NodError::deployment("git failed")));
        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ctx_with_sink(
            git,
            store,
            MockEvaluator::new(),
            MockDeployer::new(),
            sink.clone(),
        );
        let cycle_id = CycleId("cycle-error".to_string());
        let result = SyncReconcilerUseCase::new(ctx)
            .reconcile_once_with_trigger(
                Path::new("/repo"),
                &options(),
                TriggerKind::Gate,
                Some(cycle_id.clone()),
                || async { Ok(vec![host()]) },
            )
            .await;
        assert!(result.is_err());
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 2);
        match &events[0] {
            Event::CycleStarted {
                cycle_id: started_id,
                trigger,
            } => {
                assert_eq!(started_id, &cycle_id);
                assert_eq!(*trigger, TriggerKind::Gate);
            }
            other => panic!("unexpected first event: {other:?}"),
        }
        match &events[1] {
            Event::CycleFinished {
                cycle_id: finished_id,
                report,
            } => {
                assert_eq!(finished_id, &cycle_id);
                assert!(report
                    .error
                    .as_deref()
                    .is_some_and(|message| message.contains("git failed")));
                assert!(!report.applied);
            }
            other => panic!("unexpected last event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cycle_correlates_deployment_events_with_cycle_id() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/new")));
        evaluator
            .expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| requests.len() == 1 && requests[0].declared.is_some())
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = ctx_with_sink(git, store, evaluator, deployer, sink.clone());
        let cycle_id = CycleId("cycle-deploy".to_string());
        SyncReconcilerUseCase::new(ctx)
            .reconcile_once_with_trigger(
                Path::new("/repo"),
                &options(),
                TriggerKind::Manual,
                Some(cycle_id.clone()),
                || async { Ok(vec![host()]) },
            )
            .await
            .unwrap();

        let events = sink.events.lock().unwrap();
        assert!(matches!(
            events.first(),
            Some(Event::CycleStarted { cycle_id: first, trigger: TriggerKind::Manual }) if first == &cycle_id
        ));
        assert!(matches!(
            events.last(),
            Some(Event::CycleFinished { cycle_id: last, .. }) if last == &cycle_id
        ));
        let deployment_started = events.iter().find_map(|event| match event {
            Event::DeploymentStarted { run_id, .. } => Some(run_id.clone()),
            _ => None,
        });
        assert_eq!(
            deployment_started.as_ref().map(RunId::as_str),
            Some(cycle_id.as_str())
        );
        assert!(events.iter().any(|event| matches!(
            event,
            Event::HostStateChanged { run_id, .. } if run_id.as_str() == cycle_id.as_str()
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            Event::DeploymentFinished { run_id, .. } if run_id.as_str() == cycle_id.as_str()
        )));
    }
    fn authorization(policy: &str, plan_hash: Option<&str>) -> SyncAuthorization {
        SyncAuthorization {
            actor: Actor {
                uid: 1000,
                user: "alice".to_string(),
                groups: Vec::new(),

                agent: None,
            },
            policy: Some(Arc::new(
                PolicyDocument::from_toml_str(policy).unwrap().into(),
            )),
            approvals: None,
            state_dir: PathBuf::from("/tmp/nod-sync-policy-test"),
            plan_hash: plan_hash.map(str::to_string),
            approval_id: None,
        }
    }

    #[tokio::test]
    async fn policy_denial_stops_before_fetch_or_fast_forward() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().times(0);
        git.expect_fast_forward().times(0);

        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));
        store.expect_save().times(0);

        let evaluator = MockEvaluator::new();
        let ctx = context(git, store, evaluator, MockDeployer::new());
        let authorization = authorization(
            r#"version = 1
default = "allow"

[[rules]]
id = "deny-sync"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "deny"
"#,
            None,
        );
        let error = SyncReconcilerUseCase::new(ctx)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap_err();
        match error {
            NodError::Policy { code, .. } => assert_eq!(code, "policy.denied"),
            other => panic!("expected policy denial, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sync_apply_rejects_a_plan_hash_mismatch_before_activation() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);
        evaluator.expect_realize_closures().times(0);
        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer.expect_deploy_and_activate().times(0);

        let ctx = context(git, store, evaluator, deployer);
        let authorization = authorization(
            r#"version = 1
default = "allow"

[[rules]]
id = "plan-first"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "allow"
require_plan = true
"#,
            Some("sha256:stale"),
        );
        let error = SyncReconcilerUseCase::new(ctx)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap_err();
        match error {
            NodError::Policy { code, .. } => assert_eq!(code, "plan.mismatch"),
            other => panic!("expected plan mismatch, got: {other:?}"),
        }
    }
    #[tokio::test]
    async fn restricted_v2_rule_on_sync_apply_fails_closed_without_subject() {
        let ctx = context(
            MockGit::new(),
            MockState::new(),
            MockEvaluator::new(),
            MockDeployer::new(),
        );
        let authorization = authorization(
            r#"version = 2
default = "allow"

[[rules]]
id = "restricted-apply"
actors = ["*"]
capabilities = ["deploy_apply", "sync_apply"]
effect = "require_approval"
option_paths = ["boot.*"]
"#,
            None,
        );
        let error = SyncReconcilerUseCase::new(ctx)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap_err();
        match error {
            NodError::ConfigLayer { code, .. } => {
                assert_eq!(code, "config.policy_subject_unavailable")
            }
            other => panic!("expected subject unavailable, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn gate_required_refusal_wins_over_restricted_policy_rule() {
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockEvaluator::new()),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(MockGit::new()))
            .with_sync_state(Arc::new(MockState::new()))
            .with_config_apply_gate(nod_domain::config_layer::ConfigApplyGate::Required),
        );
        let authorization = authorization(
            r#"version = 2
default = "allow"

[[rules]]
id = "restricted-apply"
actors = ["*"]
capabilities = ["*"]
effect = "allow"
option_paths = ["boot.*"]
"#,
            None,
        );
        let error = SyncReconcilerUseCase::new(ctx)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap_err();
        match error {
            NodError::ConfigLayer { code, .. } => {
                assert_eq!(code, "config.apply_gate_path_unsupported")
            }
            other => panic!("expected gate path refusal, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sync_rollback_is_exempt_from_restricted_apply_rules() {
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(|| Ok(Some(SyncState::new("origin/main", "main"))));
        let ctx = context(
            MockGit::new(),
            store,
            MockEvaluator::new(),
            MockDeployer::new(),
        );
        let authorization = authorization(
            r#"version = 2
default = "allow"

[[rules]]
id = "restricted-apply"
actors = ["*"]
capabilities = ["*"]
effect = "require_approval"
option_paths = ["boot.*"]
"#,
            None,
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();
        assert!(report.refused.is_some());
    }

    #[tokio::test]
    async fn policy_denial_applies_even_when_the_revision_is_unchanged() {
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_local_head().times(0);
        git.expect_remote_head().times(0);

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.last_verification_at = Some(nod_domain::sync::now_secs());
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);

        let evaluator = MockEvaluator::new();
        let ctx = context(git, store, evaluator, MockDeployer::new());
        let authorization = authorization(
            r#"version = 1
default = "allow"

[[rules]]
id = "deny-sync"
actors = ["*"]
capabilities = ["sync_apply"]
effect = "deny"
"#,
            None,
        );
        let error = SyncReconcilerUseCase::new(ctx)
            .with_authorization(authorization)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap_err();
        match error {
            NodError::Policy { code, .. } => assert_eq!(code, "policy.denied"),
            other => panic!("expected policy denial, got: {other:?}"),
        }
    }

    #[test]
    fn deployment_options_combines_policy_canary_constraints() {
        let options = SyncOptions {
            strategy: RolloutStrategy::Canary,
            canary_hold_secs: 45,
            require_canary_healthy: false,
            build_max_parallel: 4,
            ..Default::default()
        };
        let constraints = PolicyConstraints {
            canary_hold_secs: Some(30),
            require_canary_healthy: true,
            ..Default::default()
        };
        let deployment =
            SyncReconcilerUseCase::deployment_options(&options, &CycleId::generate(), &constraints)
                .unwrap();
        assert_eq!(deployment.canary_hold_secs, 45);
        assert!(deployment.require_canary_healthy);

        let options = SyncOptions {
            strategy: RolloutStrategy::Canary,
            canary_hold_secs: 5,
            require_canary_healthy: true,
            build_max_parallel: 4,
            ..Default::default()
        };
        let constraints = PolicyConstraints {
            canary_hold_secs: Some(90),
            require_canary_healthy: false,
            ..Default::default()
        };
        let deployment =
            SyncReconcilerUseCase::deployment_options(&options, &CycleId::generate(), &constraints)
                .unwrap();
        assert_eq!(deployment.canary_hold_secs, 90);
        assert!(deployment.require_canary_healthy);
    }

    #[tokio::test]
    async fn sync_canary_gate_failure_reports_error_and_skips_remaining_hosts() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/new")));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::unverified("probe disabled")));
        deployer.expect_rollback().times(0);

        let ctx = context(git, store, evaluator, deployer);
        let options = SyncOptions {
            targets: vec!["atlas".to_string(), "boreas".to_string()],
            strategy: RolloutStrategy::Canary,
            require_canary_healthy: true,
            build_max_parallel: 4,
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![
                    HostEntity::new("atlas", "10.0.0.8", true),
                    HostEntity::new("boreas", "10.0.0.9", true),
                ])
            })
            .await
            .unwrap();

        assert!(!report.applied);
        let error = report
            .error
            .as_deref()
            .expect("gate failure is a cycle error");
        assert!(error.starts_with("canary gate failed:"), "{error}");
        let atlas = report
            .hosts
            .iter()
            .find(|host| host.host == "atlas")
            .unwrap();
        assert_eq!(atlas.result, SyncHostResult::Deployed);
        assert!(matches!(
            atlas.health,
            Some(HealthVerdict::Unverified { .. })
        ));
        let boreas = report
            .hosts
            .iter()
            .find(|host| host.host == "boreas")
            .unwrap();
        assert_eq!(boreas.result, SyncHostResult::Skipped);
        assert!(boreas
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("not promoted")));
    }

    fn two_host_pull_rollout_store(plan: &GitOpsPlan) -> GitOpsRolloutState {
        let now = nod_domain::time::now();
        let mut state = GitOpsRolloutState::from_plan(plan, now);
        state.phase = GitOpsRolloutPhase::Activating;
        state.wave_index = 1;
        let a = state.hosts.get_mut("a").unwrap();
        a.state = GitOpsHostRolloutState::Deployed;
        a.current_closure = Some("/nix/store/a-new".into());
        let b = state.hosts.get_mut("b").unwrap();
        b.state = GitOpsHostRolloutState::Pending;
        for target in &plan.targets {
            let path = target.target_closure.clone().unwrap_or_default();
            state.build_results.insert(
                target.host.clone(),
                nod_domain::rollout::GitOpsBuildResult {
                    target: target.host.clone(),
                    state: nod_domain::rollout::GitOpsBuildResultState::Succeeded,
                    closure_path: Some(path),
                    provenance: None,
                    failure: None,
                },
            );
        }
        state
    }

    struct MemoryRolloutStore {
        state: std::sync::Mutex<Option<GitOpsRolloutState>>,
        error: std::sync::Mutex<Option<NodError>>,
    }

    impl MemoryRolloutStore {
        fn new(state: Option<GitOpsRolloutState>) -> Arc<Self> {
            Arc::new(Self {
                state: std::sync::Mutex::new(state),
                error: std::sync::Mutex::new(None),
            })
        }

        fn failing(error: NodError) -> Arc<Self> {
            Arc::new(Self {
                state: std::sync::Mutex::new(None),
                error: std::sync::Mutex::new(Some(error)),
            })
        }

        fn get(&self) -> Option<GitOpsRolloutState> {
            self.state.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl GitOpsRolloutStatePort for MemoryRolloutStore {
        async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
            if let Some(error) = self.error.lock().unwrap().clone() {
                return Err(error);
            }
            Ok(self.state.lock().unwrap().clone())
        }
        async fn save(&self, state: &GitOpsRolloutState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
        async fn reset(&self) -> Result<(), NodError> {
            *self.state.lock().unwrap() = None;
            *self.error.lock().unwrap() = None;
            Ok(())
        }
    }

    fn two_host_options() -> SyncOptions {
        SyncOptions {
            targets: vec!["a".into(), "b".into()],
            strategy: RolloutStrategy::Batch,
            batch_size: 1,
            ..Default::default()
        }
    }

    fn two_hosts() -> Vec<HostEntity> {
        vec![
            HostEntity::new("a", "a", true),
            HostEntity::new("b", "b", false),
        ]
    }

    fn distinct_resolved(requests: &[ClosureRequest]) -> Vec<TargetResult<DeclaredClosure>> {
        requests
            .iter()
            .map(|request| TargetResult {
                target: request.target.clone(),
                result: Ok(DeclaredClosure {
                    target: request.target.clone(),
                    drv_path: PathBuf::from(format!("/nix/store/{}.drv", request.target)),
                    out_path: PathBuf::from(format!("/nix/store/{}-new", request.target)),
                }),
            })
            .collect()
    }

    async fn compute_two_host_plan(options: &SyncOptions) -> GitOpsPlan {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut store = MockState::new();
        store.expect_load().returning(|| Ok(None));
        store.expect_save().returning(|_| Ok(()));
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_build_toplevel().times(0);
        evaluator.expect_realize_closures().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let mut dry = options.clone();
        dry.dry_run = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &dry, || async { Ok(two_hosts()) })
            .await
            .unwrap();
        *report.gitops_plan.expect("dry-run plan")
    }

    struct HealthDeployer {
        closures: std::sync::Mutex<std::collections::HashMap<String, String>>,
        deployed: std::sync::Mutex<Vec<String>>,
        observed: std::sync::Mutex<Vec<String>>,
    }

    impl HealthDeployer {
        fn new(closures: &[(&str, &str)]) -> Arc<Self> {
            Arc::new(Self {
                closures: std::sync::Mutex::new(
                    closures
                        .iter()
                        .map(|(host, closure)| ((*host).to_string(), (*closure).to_string()))
                        .collect(),
                ),
                deployed: std::sync::Mutex::new(Vec::new()),
                observed: std::sync::Mutex::new(Vec::new()),
            })
        }

        fn deployed(&self) -> Vec<String> {
            self.deployed.lock().unwrap().clone()
        }

        fn observed(&self) -> Vec<String> {
            self.observed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl DeployerPort for HealthDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }

        async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(self
                .closures
                .lock()
                .unwrap()
                .get(&host.name)
                .map(PathBuf::from))
        }

        async fn deploy_and_activate(
            &self,
            host: &HostEntity,
            closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            self.deployed.lock().unwrap().push(host.name.clone());
            self.closures
                .lock()
                .unwrap()
                .insert(host.name.clone(), closure.display().to_string());
            Ok(DeploymentReport::healthy())
        }

        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }

        async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError> {
            self.observed.lock().unwrap().push(host.name.clone());
            Ok(HealthVerdict::Healthy)
        }
    }

    fn matching_rollout_state(
        plan: &GitOpsPlan,
        overrides: impl FnOnce(&mut GitOpsRolloutState),
    ) -> GitOpsRolloutState {
        let now = nod_domain::time::now();
        let mut state = GitOpsRolloutState::from_plan(plan, now);
        state.phase = GitOpsRolloutPhase::Activating;
        state.wave_index = 1;
        for target in &plan.targets {
            state.build_results.insert(
                target.host.clone(),
                nod_domain::rollout::GitOpsBuildResult {
                    target: target.host.clone(),
                    state: nod_domain::rollout::GitOpsBuildResultState::Succeeded,
                    closure_path: target.target_closure.clone(),
                    provenance: None,
                    failure: None,
                },
            );
        }
        overrides(&mut state);
        state
    }

    fn resume_sync_state(now: u64) -> SyncState {
        let mut state = SyncState::new("origin/main", "main");
        state.record_deployed("bbb");
        state.last_verified_rev = None;
        // A recent refresh timestamp means the normal idle refresh path is not
        // due; resume must still verify freshly and set the marker.
        state.last_verification_at = Some(now);
        for host in ["a", "b"] {
            state.observe_reachable(host, now);
            state.record_health(
                host,
                HealthVerdict::Unverified {
                    reason: "stale verdict".to_string(),
                },
                now,
            );
        }
        state
    }

    async fn run_resume_reconciliation(
        saved: GitOpsRolloutState,
        state: SyncState,
        deployer: Arc<HealthDeployer>,
    ) -> (
        SyncReport,
        GitOpsRolloutState,
        Option<SyncState>,
        Arc<MemoryRolloutStore>,
    ) {
        let options = two_host_options();
        let rollout_store = MemoryRolloutStore::new(Some(saved));
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let saved_sync = Arc::new(std::sync::Mutex::new(None::<SyncState>));
        let saved_sync_save = saved_sync.clone();
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(move |state| {
            *saved_sync_save.lock().unwrap() = Some(state.clone());
            Ok(())
        });
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_realize_closures().times(0);
        evaluator.expect_build_toplevel().times(0);
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), deployer.clone(), deployer)
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_gitops_rollout(rollout_store.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(two_hosts()) })
            .await
            .unwrap();
        let stored = rollout_store.get().expect("persisted rollout state");
        let saved_state = saved_sync.lock().unwrap().clone();
        (report, stored, saved_state, rollout_store)
    }

    #[tokio::test]
    async fn resumed_rollout_reconciles_prepared_host_at_target_and_deploys_remaining() {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let saved = matching_rollout_state(&saved_plan, |state| {
            let a = state.hosts.get_mut("a").unwrap();
            a.state = GitOpsHostRolloutState::Prepared;
            a.current_closure = Some("/nix/store/old".into());
            a.detail = Some("stale prepared".into());
            let b = state.hosts.get_mut("b").unwrap();
            b.state = GitOpsHostRolloutState::Prepared;
            b.current_closure = Some("/nix/store/old".into());
        });
        let deployer = HealthDeployer::new(&[("a", "/nix/store/a-new"), ("b", "/nix/store/old")]);
        let (report, stored, saved_state, _store) =
            run_resume_reconciliation(saved, resume_sync_state(now_secs()), deployer.clone()).await;

        assert!(report.applied, "{report:?}");
        assert!(
            report.verified,
            "resume must refresh health and set marker: {report:?}"
        );
        assert_eq!(deployer.deployed(), vec!["b".to_string()]);
        assert_eq!(
            deployer.observed(),
            vec!["a".to_string()],
            "already-matching resumed host is probed fresh; deployed host health comes from activation"
        );
        let saved_state = saved_state.expect("sync state saved");
        assert_eq!(saved_state.last_verified_rev.as_deref(), Some("bbb"));
        assert!(matches!(
            saved_state.host("a").unwrap().health,
            Some(HealthVerdict::Healthy)
        ));
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.hosts["a"].state, GitOpsHostRolloutState::Deployed);
        assert_eq!(
            stored.hosts["a"].current_closure.as_deref(),
            Some("/nix/store/a-new")
        );
        assert_eq!(
            stored.hosts["a"].target_closure.as_deref(),
            Some("/nix/store/a-new")
        );
        assert_eq!(stored.hosts["a"].detail, None);
        assert_eq!(stored.hosts["a"].health, Some(HealthVerdict::Healthy));
        assert_eq!(stored.hosts["b"].state, GitOpsHostRolloutState::Deployed);
        assert_eq!(
            stored.hosts["b"].current_closure.as_deref(),
            Some("/nix/store/b-new")
        );
        assert_eq!(stored.hosts["b"].health, Some(HealthVerdict::Healthy));
        stored.validate().unwrap();
    }

    #[tokio::test]
    async fn resumed_rollout_with_all_hosts_at_target_settles_stale_entries_and_sets_marker() {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let saved = matching_rollout_state(&saved_plan, |state| {
            state.last_error = Some("previous failure".into());
            let a = state.hosts.get_mut("a").unwrap();
            a.state = GitOpsHostRolloutState::Prepared;
            a.current_closure = Some("/nix/store/old".into());
            a.detail = Some("stale prepared".into());
            let b = state.hosts.get_mut("b").unwrap();
            b.state = GitOpsHostRolloutState::Failed;
            b.current_closure = Some("/nix/store/old".into());
            b.detail = Some("stale failed".into());
        });
        let deployer = HealthDeployer::new(&[("a", "/nix/store/a-new"), ("b", "/nix/store/b-new")]);
        let (report, stored, saved_state, _store) =
            run_resume_reconciliation(saved, resume_sync_state(now_secs()), deployer.clone()).await;

        assert!(report.applied, "{report:?}");
        assert!(
            report.verified,
            "all hosts healthy fresh on resume: {report:?}"
        );
        assert!(deployer.deployed().is_empty());
        assert_eq!(deployer.observed(), vec!["a".to_string(), "b".to_string()]);
        let saved_state = saved_state.expect("sync state saved");
        assert_eq!(saved_state.last_verified_rev.as_deref(), Some("bbb"));
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.last_error, None);
        for (host, target) in [("a", "/nix/store/a-new"), ("b", "/nix/store/b-new")] {
            assert_eq!(stored.hosts[host].state, GitOpsHostRolloutState::Deployed);
            assert_eq!(stored.hosts[host].current_closure.as_deref(), Some(target));
            assert_eq!(stored.hosts[host].target_closure.as_deref(), Some(target));
            assert_eq!(stored.hosts[host].detail, None);
            assert_eq!(stored.hosts[host].health, Some(HealthVerdict::Healthy));
        }
        stored.validate().unwrap();
    }

    #[tokio::test]
    async fn matching_incomplete_rollout_resumes_skips_completed_hosts_and_reuses_build_results() {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let saved_state = two_host_pull_rollout_store(&saved_plan);
        let rollout_store = MemoryRolloutStore::new(Some(saved_state.clone()));
        let saved_hash = saved_plan.plan_hash.clone();

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_realize_closures().times(0);
        evaluator.expect_build_toplevel().times(0);

        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, closure, action, _| {
                host.name == "b" && closure == Path::new("/nix/store/b-new") && action == "switch"
            })
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_gitops_rollout(rollout_store.clone())
                .with_event_sink(sink.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(two_hosts()) })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert_eq!(report.plan_hash.as_deref(), Some(saved_hash.as_str()));
        assert!(report.hosts.iter().any(|host| {
            host.host == "a"
                && host.result == SyncHostResult::Unchanged
                && host
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("resumed"))
        }));
        assert!(report
            .hosts
            .iter()
            .any(|host| host.host == "b" && host.result == SyncHostResult::Deployed));
        let events = sink.events.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            Event::RolloutResumed { revision, plan_hash, phase, wave_index, .. }
                if revision == "bbb"
                    && plan_hash == &saved_hash
                    && phase == "activating"
                    && *wave_index == 1
        )));
        let stored = rollout_store.get().unwrap();
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.hosts["a"].state, GitOpsHostRolloutState::Deployed);
        assert_eq!(stored.hosts["b"].state, GitOpsHostRolloutState::Deployed);
        assert_eq!(stored.wave_index, 1);
        assert_eq!(stored.started_at, saved_state.started_at);
    }

    #[tokio::test]
    async fn changed_plan_refuses_and_resets_interrupted_rollout() {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let saved_state = two_host_pull_rollout_store(&saved_plan);
        let rollout_store = MemoryRolloutStore::new(Some(saved_state));

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_realize_closures().times(0);
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote.expect_deploy_and_activate().times(0);
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_gitops_rollout(rollout_store.clone())
                .with_event_sink(sink.clone()),
        );
        let mut changed = options.clone();
        changed.batch_size = 2;
        let error = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &changed, || async { Ok(two_hosts()) })
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.plan_changed"),
            "{error:?}"
        );
        assert!(sink.events.lock().unwrap().iter().any(|event| matches!(
            event,
            Event::RolloutReset { code, .. } if code == "gitops.plan_changed"
        )));
        let stored = rollout_store.get().unwrap();
        assert_eq!(stored.phase, GitOpsRolloutPhase::Aborted);
        assert!(stored
            .last_error
            .as_deref()
            .is_some_and(|detail| detail.contains("gitops.plan_changed")));
    }

    #[tokio::test]
    async fn corrupt_rollout_state_is_reset_with_typed_event_and_cycle_continues() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/new")));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        let rollout_store = MemoryRolloutStore::failing(NodError::gitops(
            "gitops.rollout_state_invalid",
            "invalid GitOps rollout state: corrupt json",
        ));
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(evaluator),
                Arc::new(local),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(sync_store))
            .with_gitops_rollout(rollout_store.clone())
            .with_event_sink(sink.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(sink.events.lock().unwrap().iter().any(|event| matches!(
            event,
            Event::RolloutReset { code, .. } if code == "gitops.rollout_state_invalid"
        )));
        let stored = rollout_store.get().unwrap();
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
    }

    async fn run_stale_terminal_rollout_reconciliation(phase: GitOpsRolloutPhase) {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let now = nod_domain::time::now();
        let mut saved_state = GitOpsRolloutState::from_plan(&saved_plan, now);
        match phase {
            GitOpsRolloutPhase::Failed => {
                saved_state.mark_failed("previous failed rollout", now);
            }
            GitOpsRolloutPhase::Aborted => {
                saved_state.mark_aborted("gitops.plan_changed", "previous aborted rollout", now);
            }
            other => panic!("unexpected terminal phase {other:?}"),
        }
        let previous_epoch = saved_state.authority_epoch;
        let rollout_store = MemoryRolloutStore::new(Some(saved_state));

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(nod_domain::sync::now_secs());
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_build_toplevel().times(0);
        evaluator.expect_realize_closures().times(0);

        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/b-new"))));
        remote.expect_deploy_and_activate().times(0);

        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_gitops_rollout(rollout_store.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(two_hosts()) })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert_eq!(report.hosts.len(), 2);
        assert!(report
            .hosts
            .iter()
            .all(|host| host.result == SyncHostResult::Unchanged));
        let stored = rollout_store.get().expect("completed rollout state");
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.revision, "bbb");
        assert_eq!(stored.plan_hash, report.plan_hash.clone().unwrap());
        assert_eq!(stored.last_error, None);
        assert_eq!(stored.authority_epoch, previous_epoch + 1);
        assert_eq!(stored.hosts["a"].state, GitOpsHostRolloutState::Unchanged);
        assert_eq!(stored.hosts["b"].state, GitOpsHostRolloutState::Unchanged);
        assert_eq!(
            stored.hosts["a"].current_closure.as_deref(),
            Some("/nix/store/a-new")
        );
        stored.validate().unwrap();
    }

    #[tokio::test]
    async fn stale_failed_rollout_is_superseded_by_a_clean_reconciliation() {
        run_stale_terminal_rollout_reconciliation(GitOpsRolloutPhase::Failed).await;
    }

    #[tokio::test]
    async fn stale_aborted_rollout_is_superseded_by_a_clean_reconciliation() {
        run_stale_terminal_rollout_reconciliation(GitOpsRolloutPhase::Aborted).await;
    }

    #[tokio::test]
    async fn incomplete_rollout_is_completed_without_being_replaced_by_a_fresh_plan() {
        let options = two_host_options();
        let saved_plan = compute_two_host_plan(&options).await;
        let saved_hash = saved_plan.plan_hash.clone();
        let mut saved_state = two_host_pull_rollout_store(&saved_plan);
        let saved_started_at = saved_state.started_at;
        let saved_epoch = saved_state.authority_epoch;
        saved_state.wave_index = 1;
        let rollout_store = MemoryRolloutStore::new(Some(saved_state));

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(nod_domain::sync::now_secs());
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator.expect_build_toplevel().times(0);
        evaluator.expect_realize_closures().times(0);

        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/b-new"))));
        remote.expect_deploy_and_activate().times(0);

        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_gitops_rollout(rollout_store.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(two_hosts()) })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        let stored = rollout_store.get().expect("completed rollout state");
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.plan_hash, saved_hash);
        assert_eq!(stored.started_at, saved_started_at);
        assert_eq!(stored.authority_epoch, saved_epoch);
        assert_eq!(stored.wave_index, 1);
        stored.validate().unwrap();
    }

    #[tokio::test]
    async fn self_scope_reconciles_the_single_self_host() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/self-new")));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(realized(requests, "/nix/store/self-new")));
        evaluator.expect_build_toplevel().times(0);
        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/self-old"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        let ctx = context(git, sync_store, evaluator, deployer);
        let self_host = HostEntity::new("self", "self", true);
        let options = SyncOptions {
            targets: vec!["self".into()],
            strategy: RolloutStrategy::Batch,
            batch_size: 1,
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![self_host.clone()])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report
            .hosts
            .iter()
            .any(|host| host.host == "self" && host.result == SyncHostResult::Deployed));
        let plan = report.gitops_plan.expect("plan");
        assert_eq!(plan.scope.targets, vec!["self".to_string()]);
    }

    #[tokio::test]
    async fn cross_scope_dependency_is_rejected_before_plan_building() {
        let mut a = HostEntity::new("a", "a", true);
        a.nod_config.depends_on = vec!["outside".into()];
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));
        let evaluator = MockEvaluator::new();
        let deployer = MockDeployer::new();
        let ctx = context(git, sync_store, evaluator, deployer);
        let error = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![a.clone()])
            })
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.cross_scope_dependency"),
            "{error:?}"
        );
    }

    use nod_domain::desired::{Desired, DesiredSource};
    use nod_domain::ownership::Ownership;
    use nod_domain::ports::integration_runtime::{
        IntegrationDeclaration, IntegrationDeclarationPort, IntegrationStatePort,
        ProviderFactoryPort, ProviderSessionPort,
    };
    use nod_domain::ports::sync_lock::LockGuard;
    use nod_domain::ports::system::SystemPort;
    use nod_domain::provider::{
        AppliedChange, ApplyResponse, Change, DesiredResource, Handshake, IntegrationFailurePolicy,
        IntegrationOrder, ObserveResponse, ObservedResource, OwnershipMode, PlanResponse,
        RollbackPlan,
    };
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;

    fn inline_declaration(
        name: &str,
        order: IntegrationOrder,
        apply: bool,
        failure_policy: IntegrationFailurePolicy,
        runs_on: Option<&str>,
        depends_on: &[&str],
    ) -> IntegrationDeclaration {
        IntegrationDeclaration {
            name: name.to_string(),
            command: PathBuf::from(format!("/fake/{name}")),
            settings: serde_json::json!({}),
            desired: Some(DesiredSource::Inline(Desired {
                resources: vec![DesiredResource {
                    kind: "test.record".into(),
                    id: format!("item-{name}"),
                    attributes: serde_json::json!({"value": name}),
                }],
                absent: Vec::new(),
                derive: Vec::new(),
            })),
            apply,
            interval_secs: 300,
            timeout_secs: 5,
            order,
            env: Vec::new(),
            env_files: Vec::new(),
            policy: nod_domain::policy::Policy::default(),
            depends_on: depends_on.iter().map(|value| value.to_string()).collect(),
            failure_policy,
            runs_on: runs_on.map(str::to_string),
        }
    }

    fn previous_history(
        declaration: &IntegrationDeclaration,
    ) -> nod_domain::integration_revision::IntegrationRevisionHistory {
        let desired = match declaration.desired.as_ref() {
            Some(DesiredSource::Inline(desired)) => {
                let mut previous = desired.clone();
                for resource in &mut previous.resources {
                    if let Some(attributes) = resource.attributes.as_object_mut() {
                        attributes.insert(
                            "value".into(),
                            serde_json::json!(format!("{}-previous", declaration.name)),
                        );
                    }
                }
                previous
            }
            _ => panic!("inline desired expected"),
        };
        let verified = nod_domain::integration_revision::IntegrationVerifiedRevision {
            revision: "previous".into(),
            verified_at: 1,
            command: declaration.command.clone(),
            settings: declaration.settings.clone(),
            desired,
            apply: declaration.apply,
            interval_secs: declaration.interval_secs,
            timeout_secs: declaration.timeout_secs,
            order: declaration.order,
            env: declaration.env.clone(),
            env_files: declaration.env_files.clone(),
            policy: declaration.policy.clone(),
            depends_on: declaration.depends_on.clone(),
            failure_policy: declaration.failure_policy,
            runs_on: declaration.runs_on.clone(),
        };
        let mut history =
            nod_domain::integration_revision::IntegrationRevisionHistory::new(&declaration.name);
        history.record(verified);
        history
    }

    struct FixedSystem {
        hostname: String,
    }

    impl SystemPort for FixedSystem {
        fn hostname(&self) -> String {
            self.hostname.clone()
        }
        fn state_dir(&self) -> PathBuf {
            PathBuf::from("/tmp/nod-test-state")
        }
        fn daemon_socket(&self) -> String {
            "/tmp/nod-test.sock".to_string()
        }
    }

    struct PinnedDeclarations {
        declarations: StdMutex<Vec<IntegrationDeclaration>>,
        paths: StdMutex<Vec<PathBuf>>,
    }

    impl PinnedDeclarations {
        fn new(declarations: Vec<IntegrationDeclaration>) -> Arc<Self> {
            Arc::new(Self {
                declarations: StdMutex::new(declarations),
                paths: StdMutex::new(Vec::new()),
            })
        }
        fn paths(&self) -> Vec<PathBuf> {
            self.paths.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl IntegrationDeclarationPort for PinnedDeclarations {
        async fn declarations(
            &self,
            flake_path: &Path,
            _config: Option<&Path>,
        ) -> Result<Vec<IntegrationDeclaration>, NodError> {
            self.paths.lock().unwrap().push(flake_path.to_path_buf());
            Ok(self.declarations.lock().unwrap().clone())
        }
        fn resolve_desired(&self, source: &DesiredSource) -> Result<Desired, NodError> {
            match source {
                DesiredSource::Inline(desired) => Ok(desired.clone()),
                DesiredSource::Path(path) => {
                    let raw = std::fs::read_to_string(path).map_err(|error| {
                        NodError::config(format!("cannot read {}: {error}", path.display()))
                    })?;
                    nod_domain::desired::parse(&raw)
                }
            }
        }
    }

    struct RecordingIntegrationState {
        plans: StdMutex<Vec<RollbackPlan>>,
        revisions:
            StdMutex<HashMap<String, nod_domain::integration_revision::IntegrationRevisionHistory>>,
    }

    impl RecordingIntegrationState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                plans: StdMutex::new(Vec::new()),
                revisions: StdMutex::new(HashMap::new()),
            })
        }
        fn plans(&self) -> Vec<RollbackPlan> {
            self.plans.lock().unwrap().clone()
        }
        fn seed_revisions(
            &self,
            history: nod_domain::integration_revision::IntegrationRevisionHistory,
        ) {
            self.revisions
                .lock()
                .unwrap()
                .insert(history.integration.clone(), history);
        }
        fn revisions(
            &self,
            integration: &str,
        ) -> Option<nod_domain::integration_revision::IntegrationRevisionHistory> {
            self.revisions.lock().unwrap().get(integration).cloned()
        }
    }

    impl IntegrationStatePort for RecordingIntegrationState {
        fn load_ownership(&self, _: &Path, integration: &str) -> Result<Ownership, NodError> {
            Ok(Ownership {
                integration: integration.to_string(),
                ..Default::default()
            })
        }
        fn save_ownership(&self, _: &Path, _: &Ownership) -> Result<(), NodError> {
            Ok(())
        }
        fn save_plan(&self, _: &Path, plan: &RollbackPlan) -> Result<(), NodError> {
            self.plans.lock().unwrap().push(plan.clone());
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
            integration: &str,
        ) -> Result<Option<nod_domain::integration_revision::IntegrationRevisionHistory>, NodError>
        {
            Ok(self.revisions.lock().unwrap().get(integration).cloned())
        }
        fn save_revisions(
            &self,
            _: &Path,
            history: &nod_domain::integration_revision::IntegrationRevisionHistory,
        ) -> Result<(), NodError> {
            self.revisions
                .lock()
                .unwrap()
                .insert(history.integration.clone(), history.clone());
            Ok(())
        }
        fn acquire_lock(&self, _: &Path, _: &str) -> Result<LockGuard, NodError> {
            Ok(Box::new(()))
        }
    }

    struct ScriptedProvider {
        log: Arc<StdMutex<Vec<String>>>,
        fail_names: Vec<String>,
        state: Arc<StdMutex<HashMap<String, HashMap<String, DesiredResource>>>>,
    }

    impl ScriptedProvider {
        fn new(log: Arc<StdMutex<Vec<String>>>) -> Arc<Self> {
            Arc::new(Self {
                log,
                fail_names: Vec::new(),
                state: Arc::new(StdMutex::new(HashMap::new())),
            })
        }
        fn failing(log: Arc<StdMutex<Vec<String>>>, names: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                log,
                fail_names: names.iter().map(|value| value.to_string()).collect(),
                state: Arc::new(StdMutex::new(HashMap::new())),
            })
        }
        fn seed_record(&self, name: &str, id: &str, value: &str) {
            self.state
                .lock()
                .unwrap()
                .entry(name.to_string())
                .or_default()
                .insert(
                    id.to_string(),
                    DesiredResource {
                        kind: "test.record".into(),
                        id: id.to_string(),
                        attributes: serde_json::json!({"value": value}),
                    },
                );
        }
        fn value(&self, name: &str, id: &str) -> Option<serde_json::Value> {
            self.state
                .lock()
                .unwrap()
                .get(name)?
                .get(id)?
                .attributes
                .get("value")
                .cloned()
        }
    }

    struct ScriptedSession {
        name: String,
        handshake: Handshake,
        state: Arc<StdMutex<HashMap<String, HashMap<String, DesiredResource>>>>,
    }

    #[async_trait]
    impl ProviderFactoryPort for ScriptedProvider {
        async fn open(
            &self,
            command: &Path,
            _timeout: std::time::Duration,
            _env: &[String],
            _env_files: &[PathBuf],
        ) -> Result<Box<dyn ProviderSessionPort>, NodError> {
            let name = command
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("unknown")
                .to_string();
            self.log.lock().unwrap().push(format!("open:{name}"));
            if self.fail_names.contains(&name) {
                return Err(NodError::provider(format!(
                    "scripted provider failure for `{name}`"
                )));
            }
            Ok(Box::new(ScriptedSession {
                name,
                handshake: Handshake {
                    provider: "fake".into(),
                    version: "0.1.0".into(),
                    protocol: nod_domain::provider::PROTOCOL_VERSION,
                    kinds: Vec::new(),
                    operations: Vec::new(),
                    required_permissions: Vec::new(),
                    ownership: OwnershipMode::Marker,
                    settings_schema: serde_json::json!({}),
                },
                state: self.state.clone(),
            }))
        }
    }

    #[async_trait]
    impl ProviderSessionPort for ScriptedSession {
        fn handshake(&self) -> &Handshake {
            &self.handshake
        }
        async fn observe(
            &mut self,
            _settings: &serde_json::Value,
        ) -> Result<ObserveResponse, NodError> {
            let resources = self
                .state
                .lock()
                .unwrap()
                .get(&self.name)
                .map(|entries| {
                    entries
                        .values()
                        .map(|resource| ObservedResource {
                            kind: resource.kind.clone(),
                            id: resource.id.clone(),
                            attributes: resource.attributes.clone(),
                            owned: true,
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(ObserveResponse {
                resources,
                conditions: Vec::new(),
            })
        }
        async fn plan(
            &mut self,
            _settings: &serde_json::Value,
            desired: &[DesiredResource],
            observed: &[ObservedResource],
        ) -> Result<PlanResponse, NodError> {
            let mut changes = Vec::new();
            let mut wanted_ids = std::collections::BTreeSet::new();
            for want in desired {
                wanted_ids.insert((want.kind.clone(), want.id.clone()));
                match observed
                    .iter()
                    .find(|entry| entry.kind == want.kind && entry.id == want.id)
                {
                    None => changes.push(Change {
                        kind: nod_domain::provider::ChangeKind::Create,
                        owned: true,
                        destructive: false,
                        resource: want.clone(),
                        expected: None,
                    }),
                    Some(current) if current.attributes != want.attributes => {
                        changes.push(Change {
                            kind: nod_domain::provider::ChangeKind::Update,
                            owned: true,
                            destructive: false,
                            resource: want.clone(),
                            expected: None,
                        })
                    }
                    Some(_) => {}
                }
            }
            for current in observed {
                if !wanted_ids.contains(&(current.kind.clone(), current.id.clone())) {
                    changes.push(Change {
                        kind: nod_domain::provider::ChangeKind::Delete,
                        owned: current.owned,
                        destructive: true,
                        resource: DesiredResource {
                            kind: current.kind.clone(),
                            id: current.id.clone(),
                            attributes: current.attributes.clone(),
                        },
                        expected: None,
                    });
                }
            }
            Ok(PlanResponse {
                changes,
                conditions: Vec::new(),
            })
        }
        async fn apply(
            &mut self,
            _settings: &serde_json::Value,
            changes: &[Change],
        ) -> Result<ApplyResponse, NodError> {
            let mut applied = Vec::new();
            for change in changes {
                let mut state = self.state.lock().unwrap();
                let entries = state.entry(self.name.clone()).or_default();
                match change.kind {
                    nod_domain::provider::ChangeKind::Create
                    | nod_domain::provider::ChangeKind::Update => {
                        entries.insert(change.resource.id.clone(), change.resource.clone());
                    }
                    nod_domain::provider::ChangeKind::Delete => {
                        entries.remove(&change.resource.id);
                    }
                }
                applied.push(AppliedChange {
                    kind: change.resource.kind.clone(),
                    id: change.resource.id.clone(),
                    ok: true,
                    message: String::new(),
                    error: None,
                });
            }
            Ok(ApplyResponse {
                applied,
                conditions: Vec::new(),
            })
        }
        async fn invoke_operation(
            &mut self,
            _operation: &str,
            _settings: &serde_json::Value,
            _arguments: serde_json::Value,
        ) -> Result<serde_json::Value, NodError> {
            Err(NodError::provider("unsupported"))
        }
    }

    struct RolloutEvaluator {
        hosts: Vec<HostEntity>,
    }

    #[async_trait]
    impl EvaluatorPort for RolloutEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(self.hosts.clone())
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Ok(PathBuf::from("/nix/store/new"))
        }
        async fn resolve_source_snapshot(
            &self,
            _: &Path,
            fallback_revision: &str,
        ) -> Result<nod_domain::gitops::SourceSnapshot, NodError> {
            Ok(nod_domain::gitops::SourceSnapshot {
                revision: fallback_revision.to_string(),
                source_path: PathBuf::from("/nix/store/pinned-source"),
                digest: Some("sha256:pinned".into()),
                pinned: true,
            })
        }
        async fn resolve_closures(
            &self,
            _: &Path,
            requests: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(DeclaredClosure {
                        target: request.target.clone(),
                        drv_path: PathBuf::from("/nix/store/new.drv"),
                        out_path: PathBuf::from("/nix/store/new"),
                    }),
                })
                .collect())
        }
        async fn realize_closures<'a>(
            &self,
            _: &Path,
            requests: &[ClosureRequest],
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(RealizedClosure {
                        target: request.target.clone(),
                        path: PathBuf::from("/nix/store/new"),
                        provenance: None,
                    }),
                })
                .collect())
        }
    }

    struct TargetSourceEvaluator {
        source_path: PathBuf,
        closure: PathBuf,
        revisions: Arc<StdMutex<Vec<String>>>,
        closure_paths: Arc<StdMutex<Vec<PathBuf>>>,
    }

    #[async_trait]
    impl EvaluatorPort for TargetSourceEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Ok(vec![HostEntity::new("self", "self", true)])
        }
        async fn build_toplevel<'a>(
            &self,
            _: &Path,
            _: &str,
            _: Option<String>,
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<PathBuf, NodError> {
            Ok(self.closure.clone())
        }
        async fn resolve_source_snapshot(
            &self,
            _: &Path,
            fallback_revision: &str,
        ) -> Result<nod_domain::gitops::SourceSnapshot, NodError> {
            self.revisions
                .lock()
                .unwrap()
                .push(fallback_revision.to_string());
            Ok(nod_domain::gitops::SourceSnapshot {
                revision: fallback_revision.to_string(),
                source_path: self.source_path.clone(),
                digest: Some("sha256:target-source".into()),
                pinned: true,
            })
        }
        async fn resolve_closures(
            &self,
            flake_path: &Path,
            requests: &[ClosureRequest],
            _: bool,
        ) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError> {
            self.closure_paths
                .lock()
                .unwrap()
                .push(flake_path.to_path_buf());
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(DeclaredClosure {
                        target: request.target.clone(),
                        drv_path: PathBuf::from("/nix/store/target.drv"),
                        out_path: self.closure.clone(),
                    }),
                })
                .collect())
        }
        async fn realize_closures<'a>(
            &self,
            _: &Path,
            requests: &[ClosureRequest],
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(RealizedClosure {
                        target: request.target.clone(),
                        path: self.closure.clone(),
                        provenance: None,
                    }),
                })
                .collect())
        }
    }

    struct OrderDeployer {
        log: Arc<StdMutex<Vec<String>>>,
    }

    #[async_trait]
    impl DeployerPort for OrderDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Ok(true)
        }
        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(Some(PathBuf::from("/nix/store/old")))
        }
        async fn deploy_and_activate(
            &self,
            host: &HostEntity,
            _: &Path,
            _: &str,
            _: bool,
        ) -> Result<DeploymentReport, NodError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("deploy:{}", host.name));
            Ok(DeploymentReport::healthy())
        }
        async fn rollback(&self, _: &HostEntity) -> Result<(), NodError> {
            Ok(())
        }
    }

    struct IntegrationRolloutHarness {
        report: SyncReport,
        rollout: Option<GitOpsRolloutState>,
        log: Arc<StdMutex<Vec<String>>>,
        declarations: Arc<PinnedDeclarations>,
        provider: Arc<ScriptedProvider>,
        integration_state: Arc<RecordingIntegrationState>,
    }

    async fn run_integration_rollout(
        declarations: Vec<IntegrationDeclaration>,
        hostname: &str,
        dry_run: bool,
        fail_names: &[&str],
    ) -> IntegrationRolloutHarness {
        run_integration_rollout_configured(
            declarations,
            hostname,
            dry_run,
            fail_names,
            true,
            true,
            &[],
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_integration_rollout_configured(
        declarations: Vec<IntegrationDeclaration>,
        hostname: &str,
        dry_run: bool,
        fail_names: &[&str],
        auto_rollback: bool,
        seed_previous: bool,
        seeded_provider: &[(&str, &str, &str)],
    ) -> IntegrationRolloutHarness {
        let log = Arc::new(StdMutex::new(Vec::new()));
        let provider = if fail_names.is_empty() {
            ScriptedProvider::new(log.clone())
        } else {
            ScriptedProvider::failing(log.clone(), fail_names)
        };
        for (name, id, value) in seeded_provider {
            provider.seed_record(name, id, value);
        }
        let integration_state = RecordingIntegrationState::new();
        if seed_previous {
            for declaration in &declarations {
                if declaration.apply {
                    integration_state.seed_revisions(previous_history(declaration));
                }
            }
        }
        let declarations_port = PinnedDeclarations::new(declarations);
        let rollout_store = MemoryRolloutStore::new(None);

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("aaa".into()));
        let state = SyncState::new("origin/main", "main");
        let mut sync_store = MockState::new();
        sync_store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        sync_store.expect_save().returning(|_| Ok(()));
        let evaluator = Arc::new(RolloutEvaluator {
            hosts: vec![HostEntity::new("self", "self", true)],
        });
        let deployer = Arc::new(OrderDeployer { log: log.clone() });
        let ctx = Arc::new(
            AppContext::new(evaluator, deployer.clone(), deployer)
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(sync_store))
                .with_integration_declarations(declarations_port.clone())
                .with_integration_state(integration_state.clone())
                .with_provider_factory(provider.clone())
                .with_gitops_rollout(rollout_store.clone())
                .with_system(Arc::new(FixedSystem {
                    hostname: hostname.to_string(),
                })),
        );
        let options = SyncOptions {
            targets: vec!["self".into()],
            strategy: RolloutStrategy::All,
            dry_run,
            auto_rollback,
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![HostEntity::new("self", "self", true)])
            })
            .await
            .unwrap();
        let rollout = rollout_store.get();
        IntegrationRolloutHarness {
            report,
            rollout,
            log,
            declarations: declarations_port,
            provider,
            integration_state,
        }
    }

    #[tokio::test]
    async fn rollout_plan_uses_pinned_snapshot_filters_hosts_and_hashes_graph() {
        let decl_a = inline_declaration(
            "before-a",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            Some("node-a"),
            &["before-z"],
        );
        let decl_z = inline_declaration(
            "before-z",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let decl_independent = inline_declaration(
            "indep",
            IntegrationOrder::Independent,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let decl_other = inline_declaration(
            "other",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            Some("other-host"),
            &[],
        );
        let run = run_integration_rollout(
            vec![decl_a.clone(), decl_z.clone(), decl_independent, decl_other],
            "node-a",
            true,
            &[],
        )
        .await;
        assert_eq!(
            run.declarations.paths(),
            vec![PathBuf::from("/nix/store/pinned-source")]
        );
        let plan = run.report.gitops_plan.as_ref().unwrap();
        let names: Vec<&str> = plan
            .integrations
            .iter()
            .map(|node| node.name.as_str())
            .collect();
        assert_eq!(names, vec!["before-a", "before-z"]);
        assert_eq!(plan.integrations[0].revision, "aaa");
        assert!(plan.integrations[0]
            .declaration_digest
            .starts_with("sha256:"));
        assert_eq!(
            plan.integrations[0].depends_on,
            vec!["before-z".to_string()]
        );
        assert_eq!(
            plan.integrations[0].phase,
            GitOpsIntegrationPhase::BeforeHosts
        );
        assert!(run.provider.log.lock().unwrap().is_empty());
        let preview = run.report.integrations.get("before-a").unwrap();
        assert_eq!(preview.state, GitOpsIntegrationRolloutState::Skipped);
        assert!(preview.detail.as_deref().unwrap().contains("preview"));
        assert!(run.rollout.is_none());
        assert!(run.report.plan_hash.is_some());

        let changed = inline_declaration(
            "before-a",
            IntegrationOrder::BeforeHosts,
            false,
            IntegrationFailurePolicy::Abort,
            Some("node-a"),
            &["before-z"],
        );
        let run_changed =
            run_integration_rollout(vec![changed, decl_z.clone()], "node-a", true, &[]).await;
        let plan_changed = run_changed.report.gitops_plan.as_ref().unwrap();
        assert_ne!(plan.plan_hash, plan_changed.plan_hash);
    }

    #[tokio::test]
    async fn rollout_runs_before_then_hosts_then_after_in_dependency_order() {
        let before_z = inline_declaration(
            "before-z",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let before_a = inline_declaration(
            "before-a",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &["before-z"],
        );
        let after = inline_declaration(
            "after",
            IntegrationOrder::AfterHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run =
            run_integration_rollout(vec![after, before_a, before_z], "node-a", false, &[]).await;
        assert!(run.report.applied, "{:?}", run.report);
        let log = run.log.lock().unwrap().clone();
        let position = |entry: &str| log.iter().position(|value| value == entry).unwrap();
        assert!(position("open:before-z") < position("open:before-a"));
        assert!(position("open:before-a") < position("deploy:self"));
        assert!(position("deploy:self") < position("open:after"));
        let rollout = run.rollout.expect("rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(
            rollout.integrations["after"].state,
            GitOpsIntegrationRolloutState::Succeeded
        );
        assert_eq!(rollout.integrations["after"].revision, "aaa");
        assert!(rollout.integrations["after"].plan_hash.is_some());
        let plans = run.integration_state.plans();
        assert!(!plans.is_empty());
        assert!(plans
            .iter()
            .all(|plan| plan.revision.as_deref() == Some("aaa")));
    }

    #[tokio::test]
    async fn before_hosts_abort_skips_host_activation_and_fails_rollout() {
        let declaration = inline_declaration(
            "fail-before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run =
            run_integration_rollout(vec![declaration], "node-a", false, &["fail-before"]).await;
        assert!(!run.report.applied);
        assert!(!run.report.verified);
        assert!(run
            .report
            .error
            .as_deref()
            .is_some_and(|detail| detail.contains("fail-before")));
        assert!(!run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.starts_with("deploy:")));
        assert!(run
            .report
            .hosts
            .iter()
            .any(|host| host.result == SyncHostResult::Skipped));
        let rollout = run.rollout.expect("failed rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["fail-before"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert_eq!(rollout.hosts["self"].state, GitOpsHostRolloutState::Skipped);
        assert!(rollout
            .last_error
            .as_deref()
            .is_some_and(|detail| detail.contains("fail-before")));
    }

    #[tokio::test]
    async fn before_hosts_continue_records_failure_and_deploys_hosts() {
        let declaration = inline_declaration(
            "fail-before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Continue,
            None,
            &[],
        );
        let run =
            run_integration_rollout(vec![declaration], "node-a", false, &["fail-before"]).await;
        assert!(run.report.applied, "{:?}", run.report);
        assert!(run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "deploy:self"));
        assert_eq!(
            run.report.integrations["fail-before"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        let rollout = run.rollout.expect("rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(
            rollout.integrations["fail-before"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert!(rollout.integrations["fail-before"]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("fail-before")));
    }

    #[tokio::test]
    async fn after_hosts_abort_fails_rollout_after_host_deployment() {
        let declaration = inline_declaration(
            "fail-after",
            IntegrationOrder::AfterHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run =
            run_integration_rollout(vec![declaration], "node-a", false, &["fail-after"]).await;
        assert!(!run.report.applied);
        assert!(run
            .report
            .error
            .as_deref()
            .is_some_and(|detail| detail.contains("fail-after")));
        assert!(run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "deploy:self"));
        let rollout = run.rollout.expect("rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["fail-after"].state,
            GitOpsIntegrationRolloutState::Failed
        );
    }

    #[tokio::test]
    async fn apply_false_node_with_planned_changes_fails_before_host_activation() {
        let declaration = inline_declaration(
            "plan-only",
            IntegrationOrder::BeforeHosts,
            false,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run = run_integration_rollout(vec![declaration], "node-a", false, &[]).await;
        assert!(!run.report.applied);
        assert!(run
            .report
            .error
            .as_deref()
            .is_some_and(|detail| detail.contains("apply=false")));
        assert!(!run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.starts_with("deploy:")));
        let rollout = run.rollout.expect("rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["plan-only"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert_eq!(rollout.integrations["plan-only"].planned, 1);
        assert_eq!(rollout.integrations["plan-only"].applied, 0);
    }

    #[tokio::test]
    async fn before_hosts_failure_rolls_back_earlier_applied_nodes_and_skips_hosts() {
        let before = inline_declaration(
            "before-z",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let failing = inline_declaration(
            "fail-before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run = run_integration_rollout_configured(
            vec![before, failing],
            "node-a",
            false,
            &["fail-before"],
            true,
            true,
            &[],
        )
        .await;
        assert!(!run.report.applied);
        assert!(!run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.starts_with("deploy:")));
        let rollout = run.rollout.expect("failed rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["before-z"].state,
            GitOpsIntegrationRolloutState::RolledBack
        );
        assert!(rollout.integrations["before-z"]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("rolled back from aaa to previous")));
        assert_eq!(
            rollout.integrations["fail-before"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert_eq!(
            run.provider.value("before-z", "item-before-z"),
            Some(serde_json::json!("before-z-previous"))
        );
        let history = run.integration_state.revisions("before-z").unwrap();
        assert_eq!(history.entries.len(), 1);
        assert_eq!(history.entries[0].revision, "previous");
    }

    #[tokio::test]
    async fn after_hosts_failure_rolls_back_before_and_earlier_after_nodes() {
        let before = inline_declaration(
            "before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let after_z = inline_declaration(
            "after-z",
            IntegrationOrder::AfterHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let failing = inline_declaration(
            "fail-after",
            IntegrationOrder::AfterHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run = run_integration_rollout_configured(
            vec![before, after_z, failing],
            "node-a",
            false,
            &["fail-after"],
            true,
            true,
            &[],
        )
        .await;
        assert!(!run.report.applied);
        assert!(run
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry == "deploy:self"));
        let rollout = run.rollout.expect("failed rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["before"].state,
            GitOpsIntegrationRolloutState::RolledBack
        );
        assert_eq!(
            rollout.integrations["after-z"].state,
            GitOpsIntegrationRolloutState::RolledBack
        );
        assert_eq!(
            rollout.integrations["fail-after"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert_eq!(
            run.provider.value("before", "item-before"),
            Some(serde_json::json!("before-previous"))
        );
        assert_eq!(
            run.provider.value("after-z", "item-after-z"),
            Some(serde_json::json!("after-z-previous"))
        );
        let log = run.log.lock().unwrap().clone();
        let last_before = log
            .iter()
            .rposition(|entry| entry == "open:before")
            .unwrap();
        let last_after = log
            .iter()
            .rposition(|entry| entry == "open:after-z")
            .unwrap();
        assert!(
            last_after < last_before,
            "rollback runs after-nodes before before-nodes: {log:?}"
        );
    }

    #[tokio::test]
    async fn auto_rollback_false_records_not_attempted_and_keeps_applied_state() {
        let before = inline_declaration(
            "before-z",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let failing = inline_declaration(
            "fail-before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run = run_integration_rollout_configured(
            vec![before, failing],
            "node-a",
            false,
            &["fail-before"],
            false,
            true,
            &[],
        )
        .await;
        let rollout = run.rollout.expect("failed rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["before-z"].state,
            GitOpsIntegrationRolloutState::Succeeded
        );
        assert!(rollout.integrations["before-z"]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("auto_rollback=false")));
        assert!(run
            .report
            .error
            .as_deref()
            .is_some_and(|detail| detail.contains("auto_rollback=false")));
        assert_eq!(
            run.provider.value("before-z", "item-before-z"),
            Some(serde_json::json!("before-z"))
        );
        assert_eq!(
            run.integration_state
                .revisions("before-z")
                .unwrap()
                .entries
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn plan_only_node_is_not_rolled_back_on_later_failure() {
        let plan_only = inline_declaration(
            "a-plan-only",
            IntegrationOrder::BeforeHosts,
            false,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let failing = inline_declaration(
            "fail-before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        );
        let run = run_integration_rollout_configured(
            vec![plan_only, failing],
            "node-a",
            false,
            &["fail-before"],
            true,
            false,
            &[("a-plan-only", "item-a-plan-only", "a-plan-only")],
        )
        .await;
        let rollout = run.rollout.expect("failed rollout state");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Failed);
        assert_eq!(
            rollout.integrations["a-plan-only"].state,
            GitOpsIntegrationRolloutState::Succeeded
        );
        assert!(rollout.integrations["a-plan-only"]
            .detail
            .as_deref()
            .is_none_or(|detail| !detail.contains("rolled back")));
    }

    fn intermittent_pair() -> Vec<HostEntity> {
        let mut hosts = two_hosts();
        hosts[1].nod_config.availability = HostAvailability::Intermittent;
        hosts
    }

    fn distinct_realized(requests: &[ClosureRequest]) -> Vec<TargetResult<RealizedClosure>> {
        requests
            .iter()
            .map(|request| TargetResult {
                target: request.target.clone(),
                result: Ok(RealizedClosure {
                    target: request.target.clone(),
                    path: PathBuf::from(format!("/nix/store/{}-new", request.target)),
                    provenance: None,
                }),
            })
            .collect()
    }

    fn host_at(now: u64, name: &str, availability: HostAvailability) -> HostEntity {
        let mut host = HostEntity::new(name, name, name == "server");
        host.nod_config.availability = availability;
        let _ = now;
        host
    }

    #[tokio::test]
    async fn fast_path_advances_verified_when_only_intermittent_host_is_offline() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_deployed("bbb");
        state.last_verification_at = None;
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("client", now.saturating_sub(10), &policy);
        state.hosts.get_mut("client").unwrap().condition = HostCondition::Offline {
            since: 1,
            attempts: 1,
            next_probe_at: u64::MAX,
        };
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        // No probe is due and both reachable/stale observations are satisfied
        // by fresh stored health, so the deployer must stay untouched.
        let deployer = MockDeployer::new();
        let ctx = context(git, store, evaluator, deployer);
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::Intermittent),
                ])
            })
            .await
            .unwrap();

        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        assert_eq!(report.revision, "bbb");
        let pending = report
            .hosts
            .iter()
            .find(|host| host.host == "client")
            .unwrap();
        assert_eq!(pending.result, SyncHostResult::Unreachable);
        assert!(pending
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("pending"));
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.last_verified_rev.as_deref(), Some("bbb"));
        assert_eq!(stored.verified_history, vec!["aaa", "bbb"]);
    }

    #[tokio::test]
    async fn fast_path_blocks_verification_for_offline_always_on_host_even_when_gone() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_deployed("bbb");
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        state.hosts.insert(
            "client".to_string(),
            nod_domain::sync::HostMemory {
                condition: HostCondition::Offline {
                    since: 1,
                    attempts: 1,
                    next_probe_at: u64::MAX,
                },
                last_seen: 0,
                health: None,
                health_at: None,
            },
        );
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::AlwaysOn),
                ])
            })
            .await
            .unwrap();

        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        assert!(report.error.is_none());
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.last_verified_rev.as_deref(), Some("aaa"));
        assert_eq!(stored.verified_history, vec!["aaa"]);
    }

    #[tokio::test]
    async fn intermittent_misconfigured_host_blocks_verification_as_an_observed_defect() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(|_| Ok(()));

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(resolved(requests, "/nix/store/a-new")));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .returning(|_| Err(NodError::auth("permission denied")));
        remote.expect_current_closure().times(0);
        remote.expect_deploy_and_activate().times(0);

        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &two_host_options(), || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();

        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        assert!(report.error.is_some());
        let client = report.hosts.iter().find(|host| host.host == "b").unwrap();
        assert_eq!(client.result, SyncHostResult::Failed);
        assert!(client
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("permission denied"));
    }

    #[tokio::test]
    async fn present_intermittent_host_failure_blocks_the_rollout() {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Err(NodError::deployment("switch failed")));
        remote.expect_rollback().returning(|_| Ok(()));

        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let mut options = two_host_options();
        options.auto_rollback = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();

        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        assert!(report.error.is_some());
        let client = report.hosts.iter().find(|host| host.host == "b").unwrap();
        assert!(client.result.is_failure(), "{client:?}");
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.last_verified_rev.as_deref(), Some("aaa"));
        assert_eq!(stored.verified_history, vec!["aaa"]);
        assert!(stored.consecutive_failures >= 1);
    }

    #[tokio::test]
    async fn fast_path_probes_due_intermittent_host_on_its_backoff_schedule() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(now);
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("client", now.saturating_sub(120), &policy);
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(false));
        let mut local = MockDeployer::new();
        local.expect_check_reachability().times(0);
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::Intermittent),
                ])
            })
            .await
            .unwrap();

        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        let client = report
            .hosts
            .iter()
            .find(|host| host.host == "client")
            .unwrap();
        assert_eq!(client.result, SyncHostResult::Unreachable);
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert!(matches!(
            stored.host("client").map(|memory| &memory.condition),
            Some(HostCondition::Offline { attempts: 2, .. })
        ));
    }

    struct CatchUpFixture {
        report: SyncReport,
        stored_state: SyncState,
        stored_rollout: Option<GitOpsRolloutState>,
        deployed: Vec<String>,
    }

    async fn run_returning_host_catch_up(
        saved: GitOpsRolloutState,
        fail_deploy: bool,
    ) -> CatchUpFixture {
        let now = now_secs();
        let saved_hash = saved.plan_hash.clone();
        let saved_epoch = saved.authority_epoch;
        let rollout_store = MemoryRolloutStore::new(Some(saved));
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(now);
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("b", now.saturating_sub(120), &policy);
        let saved_state = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_state_write = saved_state.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_state_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);

        let deployed = Arc::new(StdMutex::new(Vec::new()));
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);

        let deployed_remote = deployed.clone();
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, closure, _, _| {
                host.name == "b" && closure == Path::new("/nix/store/b-new")
            })
            .returning(move |host, _, _, _| {
                deployed_remote.lock().unwrap().push(host.name.clone());
                if fail_deploy {
                    Err(NodError::deployment("switch failed"))
                } else {
                    Ok(DeploymentReport::healthy())
                }
            });
        if fail_deploy {
            remote.expect_rollback().returning(|_| Ok(()));
        } else {
            remote.expect_rollback().times(0);
        }
        let declarations = PinnedDeclarations::new(vec![
            inline_declaration(
                "before",
                IntegrationOrder::BeforeHosts,
                true,
                IntegrationFailurePolicy::Abort,
                Some("node-a"),
                &[],
            ),
            inline_declaration(
                "after",
                IntegrationOrder::AfterHosts,
                true,
                IntegrationFailurePolicy::Abort,
                Some("node-a"),
                &[],
            ),
        ]);
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store))
                .with_gitops_rollout(rollout_store.clone())
                .with_integration_declarations(declarations)
                .with_system(Arc::new(FixedSystem {
                    hostname: "node-a".into(),
                })),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &two_host_options(), || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();
        let stored_rollout = rollout_store.get();
        if let Some(rollout) = &stored_rollout {
            assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
            assert_eq!(rollout.plan_hash, saved_hash);
            assert_eq!(rollout.authority_epoch, saved_epoch);
            assert_eq!(rollout.revision, "bbb");
            rollout.validate().unwrap();
        }
        let deployed = deployed.lock().unwrap().clone();
        let stored_state = saved_state.lock().unwrap().clone().expect("saved state");
        CatchUpFixture {
            report,
            stored_state,
            stored_rollout,
            deployed,
        }
    }

    #[tokio::test]
    async fn returning_intermittent_host_catches_up_without_new_rollout_record_or_history_rewind() {
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        let original_a = saved.hosts["a"].clone();
        let original_started = saved.started_at;
        let saved_plan_hash = saved.plan_hash.clone();

        let fixture = run_returning_host_catch_up(saved, false).await;
        assert!(fixture.report.applied, "{:?}", fixture.report);
        assert!(fixture.report.verified, "{:?}", fixture.report);
        assert_eq!(fixture.deployed, vec!["b".to_string()]);
        assert_eq!(
            fixture.report.plan_hash.as_deref(),
            Some(saved_plan_hash.as_str()),
            "catch-up reports the saved plan hash, not a new plan"
        );
        assert!(fixture.report.integrations.is_empty());
        assert_eq!(
            fixture.stored_state.last_verified_rev.as_deref(),
            Some("bbb")
        );
        assert_eq!(fixture.stored_state.verified_history, vec!["bbb"]);
        assert_eq!(
            fixture.stored_state.last_applied_rev.as_deref(),
            Some("bbb")
        );
        let rollout = fixture.stored_rollout.expect("saved rollout");
        assert_eq!(rollout.started_at, original_started);
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(rollout.hosts["a"], original_a);
        let b = &rollout.hosts["b"];
        assert_eq!(b.state, GitOpsHostRolloutState::Deployed);
        assert_eq!(b.current_closure.as_deref(), Some("/nix/store/b-new"));
        assert_eq!(b.target_closure.as_deref(), Some("/nix/store/b-new"));
        assert_eq!(b.health, Some(HealthVerdict::Healthy));
    }

    #[tokio::test]
    async fn returning_intermittent_host_failure_preserves_verified_history_and_completed_rollout()
    {
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        let original_a = saved.hosts["a"].clone();
        let saved_plan_hash = saved.plan_hash.clone();

        let fixture = run_returning_host_catch_up(saved, true).await;
        assert!(!fixture.report.applied, "{:?}", fixture.report);
        assert!(!fixture.report.verified, "{:?}", fixture.report);
        assert!(fixture.report.error.is_some());
        assert!(fixture.report.backoff_secs > 0);
        assert_eq!(fixture.deployed, vec!["b".to_string()]);
        assert_eq!(
            fixture.stored_state.last_verified_rev.as_deref(),
            Some("bbb")
        );
        assert_eq!(fixture.stored_state.verified_history, vec!["bbb"]);
        assert_eq!(
            fixture.stored_state.last_applied_rev.as_deref(),
            Some("bbb")
        );
        assert!(fixture.stored_state.consecutive_failures >= 1);
        let rollout = fixture.stored_rollout.expect("saved rollout");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(rollout.plan_hash, saved_plan_hash);
        assert_eq!(rollout.revision, "bbb");
        assert_eq!(rollout.hosts["a"], original_a);
        assert!(matches!(
            rollout.hosts["b"].state,
            GitOpsHostRolloutState::Failed | GitOpsHostRolloutState::RolledBack
        ));
        assert!(rollout.hosts["b"].detail.is_some());
    }

    #[tokio::test]
    async fn returning_host_without_saved_rollout_entry_deploys_without_creating_a_record() {
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        saved.hosts.remove("b");
        let original = saved.clone();
        let fixture = run_returning_host_catch_up(saved, false).await;
        assert!(fixture.report.applied, "{:?}", fixture.report);
        assert_eq!(fixture.deployed, vec!["b".to_string()]);
        assert_eq!(
            fixture.stored_rollout,
            Some(original),
            "no host entry means no rollout record mutation"
        );
    }

    #[tokio::test]
    async fn client_returning_with_a_new_head_uses_the_normal_rollout_path() {
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        let previous_epoch = saved.authority_epoch;
        let rollout_store = MemoryRolloutStore::new(Some(saved));

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("aaa".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        git.expect_fetch().returning(|_, _, _| Ok(()));
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_fast_forward()
            .returning(|_, _, _| Ok("bbb".into()));

        let now = now_secs();
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.last_verification_at = Some(now);
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);
        let saved_state = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_state_write = saved_state.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_state_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote.expect_check_reachability().returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store))
                .with_gitops_rollout(rollout_store.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        let stored = rollout_store.get().expect("new rollout");
        assert_eq!(stored.revision, "bbb");
        assert_eq!(stored.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(stored.authority_epoch, previous_epoch + 1);
        assert_eq!(stored.plan_hash, report.plan_hash.clone().unwrap());
        assert_eq!(stored.hosts["b"].state, GitOpsHostRolloutState::Deployed);
        let stored_state = saved_state.lock().unwrap().clone().unwrap();
        assert_eq!(stored_state.last_verified_rev.as_deref(), Some("bbb"));
    }

    struct AvailabilityConfigStore {
        host: String,
    }

    #[async_trait]
    impl ConfigStorePort for AvailabilityConfigStore {
        async fn host_overrides(&self, _name: &str) -> Result<HostOverrides, NodError> {
            Ok(HostOverrides::default())
        }

        async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError> {
            Ok(FleetDefaults::default())
        }

        async fn apply_to(&self, mut host: HostEntity) -> Result<HostEntity, NodError> {
            if host.name == self.host {
                host.nod_config.availability = HostAvailability::Intermittent;
            }
            Ok(host)
        }
    }

    #[tokio::test]
    async fn sync_cycle_applies_toml_availability_override_before_verification() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_deployed("bbb");
        state.last_verification_at = None;
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("client", now.saturating_sub(10), &policy);
        state.hosts.get_mut("client").unwrap().condition = HostCondition::Offline {
            since: 1,
            attempts: 1,
            next_probe_at: u64::MAX,
        };
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        // The flake declares both hosts as default always-on; only the config
        // store override makes `client` intermittent.
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_discover_hosts()
            .times(1)
            .returning(move |_, _| {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::AlwaysOn),
                ])
            });
        evaluator.expect_build_toplevel().times(0);
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(evaluator),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store))
            .with_config_store(Arc::new(AvailabilityConfigStore {
                host: "client".into(),
            })),
        );
        let options = SyncOptions {
            targets: vec!["server".into(), "client".into()],
            ..Default::default()
        };
        let report = crate::use_cases::sync_cycle::cycle(
            &ctx,
            Path::new("/repo"),
            &options,
            TriggerKind::Manual,
            None,
        )
        .await
        .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.last_verified_rev.as_deref(), Some("bbb"));
    }

    #[tokio::test]
    async fn fast_path_unsettled_cycle_preserves_failure_and_backoff_memory() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.consecutive_failures = 2;
        state.backoff_until = Some(1);
        state.backoff_rev = Some("bbb".into());
        state.last_verification_at = None;
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        state.hosts.insert(
            "client".to_string(),
            nod_domain::sync::HostMemory {
                condition: HostCondition::Offline {
                    since: 1,
                    attempts: 1,
                    next_probe_at: u64::MAX,
                },
                last_seen: 0,
                health: None,
                health_at: None,
            },
        );
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::AlwaysOn),
                ])
            })
            .await
            .unwrap();
        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.consecutive_failures, 2);
        assert_eq!(stored.backoff_until, Some(1));
        assert_eq!(stored.backoff_rev.as_deref(), Some("bbb"));
    }

    #[tokio::test]
    async fn fast_path_prunes_stale_unselected_away_memory_without_probing() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(now);
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        state.hosts.insert(
            "retired".to_string(),
            nod_domain::sync::HostMemory {
                condition: HostCondition::Offline {
                    since: 1,
                    attempts: 1,
                    next_probe_at: 1,
                },
                last_seen: 0,
                health: None,
                health_at: None,
            },
        );
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        let ctx = context(git, store, evaluator, MockDeployer::new());
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host_at(now, "server", HostAvailability::AlwaysOn)])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        assert!(report.hosts.is_empty());
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert!(stored.host("retired").is_none());
    }

    #[tokio::test]
    async fn fast_path_probes_missing_memory_intermittent_host_as_pending_absence() {
        let now = now_secs();
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));

        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_deployed("bbb");
        state.last_verification_at = None;
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        // No memory entry at all for the intermittent client.
        assert!(state.host("client").is_none());
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });

        let mut evaluator = MockEvaluator::new();
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local.expect_check_reachability().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(false));
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::Intermittent),
                ])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.last_verified_rev.as_deref(), Some("bbb"));
        let client = stored.host("client").expect("client probed");
        assert!(matches!(client.condition, HostCondition::Offline { .. }));
        assert!(client.health.is_none());

        // Reachable missing-memory intermittent host: the reachability probe
        // triggers the normal inspection/convergence path.
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_deployed("bbb");
        state.last_verification_at = None;
        state.observe_reachable("server", now);
        state.record_health("server", HealthVerdict::Healthy, now);
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_write = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(true));
        local
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/server-new"))));
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .times(2)
            .returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![
                    host_at(now, "server", HostAvailability::AlwaysOn),
                    host_at(now, "client", HostAvailability::Intermittent),
                ])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        assert!(report
            .hosts
            .iter()
            .any(|host| host.host == "client" && host.result == SyncHostResult::Deployed));
    }

    async fn run_catch_up_cycle(
        rollout_store: Arc<MemoryRolloutStore>,
        state: SyncState,
        fail_deploy: bool,
        fast_probe: bool,
    ) -> (SyncReport, Option<SyncState>, Vec<String>) {
        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let saved_state = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_state_write = saved_state.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_state_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);
        let deployed = Arc::new(StdMutex::new(Vec::new()));
        let mut local = MockDeployer::new();
        local
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(true));
        local
            .expect_current_closure()
            .times(1)
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/a-new"))));
        local.expect_deploy_and_activate().times(0);
        let deployed_remote = deployed.clone();
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .times(if fast_probe { 2 } else { 1 })
            .returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .times(1)
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, closure, _, _| {
                host.name == "b" && closure == Path::new("/nix/store/b-new")
            })
            .returning(move |host, _, _, _| {
                deployed_remote.lock().unwrap().push(host.name.clone());
                if fail_deploy {
                    Err(NodError::deployment("switch failed"))
                } else {
                    Ok(DeploymentReport::healthy())
                }
            });
        if fail_deploy {
            remote.expect_rollback().times(1).returning(|_| Ok(()));
        } else {
            remote.expect_rollback().times(0);
        }
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store))
                .with_gitops_rollout(rollout_store),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &two_host_options(), || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();
        let stored = saved_state.lock().unwrap().clone();
        let deployed = deployed.lock().unwrap().clone();
        (report, stored, deployed)
    }

    fn returning_catch_up_state(now: u64) -> SyncState {
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.last_verification_at = Some(now);
        state.observe_reachable("a", now);
        state.record_health("a", HealthVerdict::Healthy, now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("b", now.saturating_sub(120), &policy);
        state
    }

    #[tokio::test]
    async fn failed_catch_up_keeps_a_durable_retry_marker_until_retry_succeeds() {
        let now = now_secs();
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        let rollout_store = MemoryRolloutStore::new(Some(saved.clone()));
        let state = returning_catch_up_state(now);

        let (report, stored, deployed) =
            run_catch_up_cycle(rollout_store.clone(), state, true, true).await;
        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        assert!(report.error.is_some());
        assert_eq!(deployed, vec!["b".to_string()]);
        let stored = stored.expect("saved state");
        assert!(
            stored.in_progress.is_some(),
            "failed catch-up must keep a durable retry marker"
        );
        assert_eq!(stored.last_verified_rev.as_deref(), Some("bbb"));
        assert_eq!(stored.verified_history, vec!["bbb"]);
        assert_eq!(stored.consecutive_failures, 1);
        let rollout = rollout_store.get().expect("completed rollout");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert!(matches!(
            rollout.hosts["b"].state,
            GitOpsHostRolloutState::Failed | GitOpsHostRolloutState::RolledBack
        ));

        // While backing off, the next cycle refuses without claiming success.
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        let mut store = MockState::new();
        let stored_for_backoff = stored.clone();
        store
            .expect_load()
            .returning(move || Ok(Some(stored_for_backoff.clone())));
        store.expect_save().times(0);
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockEvaluator::new()),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store))
            .with_gitops_rollout(rollout_store.clone()),
        );
        let refused = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();
        assert!(refused.refused.is_some(), "{refused:?}");
        assert!(!refused.applied);
        assert!(!refused.verified);

        // Backoff expired, host still fails: catch-up is retried and still
        // reports no applied/verified claim.
        let mut retry_state = stored.clone();
        retry_state.backoff_until = Some(0);
        let (failed_again, retry_stored, deployed) =
            run_catch_up_cycle(rollout_store.clone(), retry_state, true, false).await;
        assert!(!failed_again.applied, "{failed_again:?}");
        assert!(!failed_again.verified, "{failed_again:?}");
        assert_eq!(deployed, vec!["b".to_string()]);
        let retry_stored = retry_stored.expect("retry state");
        assert!(retry_stored.in_progress.is_some());
        assert_eq!(retry_stored.last_verified_rev.as_deref(), Some("bbb"));

        // Backoff expired again, host now succeeds: only now applied/verified.
        let mut success_state = retry_stored;
        success_state.backoff_until = Some(0);
        let (success, success_stored, deployed) =
            run_catch_up_cycle(rollout_store.clone(), success_state, false, false).await;
        assert!(success.applied, "{success:?}");
        assert!(success.verified, "{success:?}");
        assert_eq!(deployed, vec!["b".to_string()]);
        let success_stored = success_stored.expect("success state");
        assert!(success_stored.in_progress.is_none());
        assert_eq!(success_stored.last_verified_rev.as_deref(), Some("bbb"));
        assert_eq!(success_stored.verified_history, vec!["bbb"]);
        let rollout = rollout_store.get().expect("completed rollout");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(rollout.hosts["b"].state, GitOpsHostRolloutState::Deployed);
    }

    #[tokio::test]
    async fn catch_up_with_an_offline_always_on_host_makes_no_applied_or_verified_claim() {
        let now = now_secs();
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        let rollout_store = MemoryRolloutStore::new(Some(saved.clone()));

        let mut git = MockGit::new();
        git.expect_is_dirty().returning(|_| Ok(false));
        git.expect_local_head().returning(|_| Ok("bbb".into()));
        git.expect_remote_head()
            .returning(|_, _, _| Ok("bbb".into()));
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        state.verified_at = Some(123);
        state.consecutive_failures = 1;
        state.backoff_until = Some(0);
        state.backoff_rev = Some("bbb".into());
        state.last_verification_at = Some(now);
        let policy = RetryPolicy {
            base_secs: 60,
            max_secs: 1800,
            gone_after_secs: 86_400,
        };
        state.observe_offline("a", now.saturating_sub(120), &policy);
        state.observe_offline("b", now.saturating_sub(120), &policy);
        let saved_state = Arc::new(StdMutex::new(None::<SyncState>));
        let save_write = saved_state.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *save_write.lock().unwrap() = Some(next.clone());
            Ok(())
        });
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .returning(|_, requests, _| Ok(distinct_resolved(requests)));
        evaluator
            .expect_realize_closures()
            .times(1)
            .returning(|_, requests, _, _| Ok(distinct_realized(requests)));
        evaluator.expect_build_toplevel().times(0);
        let mut local = MockDeployer::new();
        local
            .expect_check_reachability()
            .times(1)
            .returning(|_| Ok(false));
        local.expect_current_closure().times(0);
        local.expect_deploy_and_activate().times(0);
        let mut remote = MockDeployer::new();
        remote
            .expect_check_reachability()
            .times(2)
            .returning(|_| Ok(true));
        remote
            .expect_current_closure()
            .times(1)
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));
        remote
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        let ctx = Arc::new(
            AppContext::new(Arc::new(evaluator), Arc::new(local), Arc::new(remote))
                .with_git_port(Arc::new(git))
                .with_sync_state(Arc::new(store))
                .with_gitops_rollout(rollout_store.clone()),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(intermittent_pair())
            })
            .await
            .unwrap();
        assert!(!report.applied, "{report:?}");
        assert!(!report.verified, "{report:?}");
        assert!(report.error.is_none(), "{report:?}");
        let stored = saved_state.lock().unwrap().clone().expect("saved state");
        assert!(
            stored.in_progress.is_some(),
            "unsettled catch-up must preserve the retry marker"
        );
        assert_eq!(stored.consecutive_failures, 1);
        assert_eq!(stored.backoff_until, Some(0));
        assert_eq!(stored.backoff_rev.as_deref(), Some("bbb"));
        assert_eq!(stored.verified_at, Some(123));
        assert_eq!(stored.last_verified_rev.as_deref(), Some("bbb"));
        let rollout = rollout_store.get().expect("completed rollout");
        assert_eq!(rollout.phase, GitOpsRolloutPhase::Completed);
        assert_eq!(rollout.hosts["b"].state, GitOpsHostRolloutState::Deployed);
    }

    #[tokio::test]
    async fn no_record_catch_up_does_not_carry_a_permit_watermark_into_next_rollout() {
        let options = two_host_options();
        let plan = compute_two_host_plan(&options).await;
        let mut saved = GitOpsRolloutState::from_plan(&plan, nod_domain::time::now());
        saved.mark_completed(nod_domain::time::now());
        saved.hosts.remove("b");
        let now = nod_domain::time::now();
        let next = GitOpsRolloutState::from_plan_after(&plan, Some(&saved), now);
        assert_eq!(
            next.hosts["b"].last_permit_sequence, 0,
            "no-record catch-up persists no rollout watermark for b"
        );
        // The first normal rollout after a target accepted sequence 1 may be
        // rejected once with gitops.permit_stale_sequence; its failed rollout
        // state carries watermark 1 forward and the retry issues sequence 2.
        let mut rejected = next;
        rejected.mark_failed("gitops.permit_stale_sequence", now);
        rejected.hosts.get_mut("b").unwrap().last_permit_sequence = 1;
        let retry = GitOpsRolloutState::from_plan_after(&plan, Some(&rejected), now);
        assert_eq!(retry.hosts["b"].last_permit_sequence, 1);
    }

    fn rollback_state() -> SyncState {
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("aaa");
        state.record_success("bbb");
        state
    }

    #[tokio::test]
    async fn sync_rollback_targets_previous_verified_revision_and_pops_history() {
        let state = rollback_state();
        let saved = Arc::new(StdMutex::new(None::<SyncState>));
        let saved_writer = saved.clone();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().returning(move |next| {
            *saved_writer.lock().unwrap() = Some(next.clone());
            Ok(())
        });
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_local_head().times(0);
        git.expect_remote_head().times(0);
        git.expect_fetch().times(0);
        git.expect_fast_forward().times(0);
        git.expect_is_ancestor()
            .times(1)
            .withf(|_, ancestor, descendant| ancestor == "aaa" && descendant == "aaa")
            .returning(|_, _, _| Ok(true));
        git.expect_verify_signature().times(0);
        let evaluator = Arc::new(TargetSourceEvaluator {
            source_path: PathBuf::from("/nix/store/target-source"),
            closure: PathBuf::from("/nix/store/target-closure"),
            revisions: Arc::new(StdMutex::new(Vec::new())),
            closure_paths: Arc::new(StdMutex::new(Vec::new())),
        });
        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/current-closure"))));
        deployer
            .expect_deploy_and_activate()
            .times(1)
            .withf(|host, closure, action, _| {
                host.name == "self"
                    && closure == Path::new("/nix/store/target-closure")
                    && action == "switch"
            })
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        let ctx = Arc::new(
            AppContext::new(
                evaluator.clone(),
                Arc::new(deployer),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store)),
        );
        let options = SyncOptions {
            targets: vec!["self".into()],
            strategy: RolloutStrategy::All,
            ..Default::default()
        };
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![HostEntity::new("self", "self", true)])
            })
            .await
            .unwrap();
        assert!(report.applied, "{report:?}");
        assert!(report.verified, "{report:?}");
        assert_eq!(report.revision, "aaa");
        assert_eq!(report.previous_revision.as_deref(), Some("bbb"));
        let plan = report.gitops_plan.as_ref().unwrap();
        assert_eq!(plan.revision, "aaa");
        assert_eq!(plan.source.revision, "aaa");
        assert_eq!(plan.source.source_path, "/nix/store/target-source");
        assert_eq!(evaluator.revisions.lock().unwrap().as_slice(), &["aaa"]);
        let stored = saved.lock().unwrap().clone().expect("saved state");
        assert_eq!(stored.verified_history, vec!["aaa".to_string()]);
        assert_eq!(stored.last_verified_rev.as_deref(), Some("aaa"));
        assert_eq!(stored.last_applied_rev.as_deref(), Some("aaa"));
    }

    #[tokio::test]
    async fn sync_rollback_refuses_without_a_previous_verified_revision() {
        let mut state = SyncState::new("origin/main", "main");
        state.record_success("bbb");
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_local_head().times(0);
        git.expect_remote_head().times(0);
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockEvaluator::new()),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();
        assert!(!report.applied);
        assert!(report
            .refused
            .as_deref()
            .is_some_and(|reason| reason.contains("no previous verified revision")));
    }

    #[tokio::test]
    async fn sync_rollback_refuses_an_unavailable_target_revision() {
        let state = rollback_state();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_remote_head().times(0);
        git.expect_is_ancestor()
            .times(1)
            .withf(|_, ancestor, descendant| ancestor == "aaa" && descendant == "aaa")
            .returning(|_, _, _| Ok(false));
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockEvaluator::new()),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store)),
        );
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .reconcile_once(Path::new("/repo"), &options(), || async {
                Ok(vec![host()])
            })
            .await
            .unwrap();
        assert!(!report.applied);
        assert!(report
            .refused
            .as_deref()
            .is_some_and(|reason| reason.contains("not available")));
    }

    #[tokio::test]
    async fn sync_rollback_honors_signature_policy() {
        let state = rollback_state();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_remote_head().times(0);
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_verify_signature()
            .times(1)
            .withf(|_, revision| revision == "aaa")
            .returning(|_, _| Ok(false));
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockEvaluator::new()),
                Arc::new(MockDeployer::new()),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store)),
        );
        let mut options = options();
        options.require_signature = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .reconcile_once(Path::new("/repo"), &options, || async { Ok(vec![host()]) })
            .await
            .unwrap();
        assert!(!report.applied);
        assert!(report
            .refused
            .as_deref()
            .is_some_and(|reason| reason.contains("verified signature")));
    }

    #[tokio::test]
    async fn sync_rollback_preview_pins_integration_nodes_at_target_revision() {
        let state = rollback_state();
        let mut store = MockState::new();
        store
            .expect_load()
            .returning(move || Ok(Some(state.clone())));
        store.expect_save().times(0);
        let mut git = MockGit::new();
        git.expect_is_dirty().times(0);
        git.expect_local_head().times(0);
        git.expect_remote_head().times(0);
        git.expect_fetch().times(0);
        git.expect_fast_forward().times(0);
        git.expect_is_ancestor().returning(|_, _, _| Ok(true));
        git.expect_verify_signature().times(0);
        let evaluator = Arc::new(TargetSourceEvaluator {
            source_path: PathBuf::from("/nix/store/target-source"),
            closure: PathBuf::from("/nix/store/target-closure"),
            revisions: Arc::new(StdMutex::new(Vec::new())),
            closure_paths: Arc::new(StdMutex::new(Vec::new())),
        });
        let declarations = PinnedDeclarations::new(vec![inline_declaration(
            "before",
            IntegrationOrder::BeforeHosts,
            true,
            IntegrationFailurePolicy::Abort,
            None,
            &[],
        )]);
        let mut deployer = MockDeployer::new();
        deployer.expect_check_reachability().returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/current-closure"))));
        deployer.expect_deploy_and_activate().times(0);
        let ctx = Arc::new(
            AppContext::new(
                evaluator.clone(),
                Arc::new(deployer),
                Arc::new(MockDeployer::new()),
            )
            .with_git_port(Arc::new(git))
            .with_sync_state(Arc::new(store))
            .with_integration_declarations(declarations.clone()),
        );
        let mut options = options();
        options.dry_run = true;
        let report = SyncReconcilerUseCase::new(ctx)
            .with_mode(ReconcileMode::Rollback)
            .reconcile_once(Path::new("/repo"), &options, || async {
                Ok(vec![HostEntity::new("self", "self", true)])
            })
            .await
            .unwrap();
        assert!(report.refused.is_none(), "{report:?}");
        assert!(!report.applied);
        let plan = report.gitops_plan.as_ref().unwrap();
        assert_eq!(plan.revision, "aaa");
        assert_eq!(plan.source.revision, "aaa");
        assert_eq!(plan.integrations.len(), 1);
        assert_eq!(plan.integrations[0].name, "before");
        assert_eq!(plan.integrations[0].revision, "aaa");
        assert_eq!(
            declarations.paths(),
            vec![PathBuf::from("/nix/store/target-source")]
        );
        let preview = report.integrations.get("before").unwrap();
        assert_eq!(preview.state, GitOpsIntegrationRolloutState::Skipped);
        assert_eq!(preview.revision, "aaa");
        assert!(preview
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("preview")));
    }
}
