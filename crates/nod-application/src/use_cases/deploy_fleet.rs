//! `DeployFleetUseCase`: rollout the fleet under the ADR-005 concurrency
//! policy, one ADR-003 state machine per host (ADR-003, ADR-071).
//!
//! Each host acquires a semaphore permit (bounding in-flight hosts to
//! `--concurrency N`), drives its lifecycle, and reports a `HostOutcome`.
//! Rollout strategy and error mode are pure decisions in `domain/plan.rs` +
//! this module; the port calls remain mockable for tests.
//!
//! The build phase runs before the first activation wave: inspection has
//! already evaluated the drift set, so this phase only realizes closures, one
//! Nix/capability invocation per builder group. An evaluation, placement or
//! build failure therefore fails its host before any machine is touched.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::build_placement::{candidate_builder, resolve_target_build_candidates, BuilderOverride};
use crate::concurrency::elapsed_ms;
use crate::context::AppContext;
use crate::pipeline::state_machine::{DeploymentEvent, DeploymentState, DeploymentStateMachine};
use crate::rollout::{
    pending_permit_record, provenance_to_build, realized_closure_from_build, PullPermitDraft,
    PullPollPolicy, RolloutPermitContext,
};
use nod_domain::capability::builtin;
use nod_domain::closure::{BuildPlacement, ClosureRequest, RealizedClosure};
use nod_domain::deployment::HostOutcomeDto;
use nod_domain::errors::NodError;
use nod_domain::event::{Event, RunId};
use nod_domain::gitops::{GitOpsBuildCandidate, GitOpsBuildCandidateKind};
use nod_domain::health::HealthVerdict;
use nod_domain::host::HostEntity;
use nod_domain::local_rollback::LocalRollbackStatus;
use nod_domain::node_config::{AuthorityKind, GitOpsPullAction};
use nod_domain::permit::{GitOpsPermit, PullPermitExecutionStatus, PullPermitStatus};
use nod_domain::plan::{
    DeploymentAction, DeploymentOptions, DeploymentPlan, DeploymentTarget, RolloutStrategy,
};
use nod_domain::release_authorization::{
    parse_authorization_bytes, AuthorizationError, AuthorizationKeyId, AuthorizationPolicy,
    ReleaseAuthorization,
};
use nod_domain::rollout::{
    GitOpsBuildResult, GitOpsBuildResultState, GitOpsHostRolloutState, GitOpsRolloutPhase,
};

use serde_json::json;
use std::future::Future;
use std::pin::Pin;

/// The per-host result of a deployment attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOutcome {
    /// The host that was targeted.
    pub host_name: String,
    /// The terminal lifecycle state reached.
    pub state: DeploymentState,
    /// True when the host reached a good terminal state (`Completed` or a dry-
    /// run staged/preview result).
    pub ok: bool,
    /// True when the host was recovered via a rollback.
    pub rolled_back: bool,
    /// Optional diagnostics from the failing build step; `None` when the host
    /// reached a terminal state without a build-level error to surface.
    pub failure: Option<String>,
    /// Post-activation health verdict. `Some(true)` = checker present and
    /// passed, `Some(false)` = checker present and failed, `None` = no
    /// checker was bound (verification never ran).
    pub health_verified: Option<bool>,
    /// The verdict the deployment itself reached (ADR-029). `None` for
    /// outcomes that never activated (dry run, build failure).
    pub health_verdict: Option<nod_domain::health::HealthVerdict>,
    /// The typed error that ended the host, when one was available.
    pub error: Option<NodError>,
    /// Wall-clock duration of this host's deployment in milliseconds, when measured.
    pub duration_ms: Option<u64>,
}

impl HostOutcome {
    /// Builds an outcome for `state`, marking `ok` for good terminal states.
    /// `health_verified` defaults to `None` (no verification performed); the
    /// deploy flow sets it explicitly when a checker is present.
    pub fn new(host_name: impl Into<String>, state: DeploymentState) -> Self {
        let ok = state == DeploymentState::Completed || state == DeploymentState::Prepared;
        Self {
            host_name: host_name.into(),
            state: state.clone(),
            ok,
            rolled_back: state == DeploymentState::RolledBack,
            failure: None,
            health_verified: None,
            health_verdict: None,
            error: None,
            duration_ms: None,
        }
    }

    /// Converts to the machine-facing event/output shape.
    pub fn to_dto(&self) -> HostOutcomeDto {
        HostOutcomeDto {
            host: self.host_name.clone(),
            state: self.state.clone(),
            ok: self.ok,
            rolled_back: self.rolled_back,
            failure: self.failure.clone(),
            health_verified: self.health_verified,
            health_verdict: self.health_verdict.clone(),
            duration_ms: self.duration_ms,
        }
    }
}

/// Aggregated results of a fleet rollout.
#[derive(Debug, Clone)]
pub struct FleetSummary {
    /// Identifier shared by every event of this run.
    pub run_id: RunId,
    /// Per-host outcomes in wave order.
    pub outcomes: Vec<HostOutcome>,
    /// True when a `--fail-fast` run aborted before other waves completed, or
    /// when the canary promotion gate failed.
    pub aborted: bool,
    /// Why the rollout stopped before all waves completed, when known.
    pub abort_reason: Option<String>,
}

impl FleetSummary {
    /// Number of hosts that reached `Completed`.
    pub fn succeeded(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.state == DeploymentState::Completed)
            .count()
    }

    /// Number of hosts recovered through `RolledBack`.
    pub fn rolled_back(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.state == DeploymentState::RolledBack)
            .count()
    }

    /// Number of hosts that ended `Failed`.
    pub fn failed(&self) -> usize {
        self.outcomes
            .iter()
            .filter(|o| o.state == DeploymentState::Failed)
            .count()
    }
}

type BuildGroupKey = (String, Vec<String>);
type PendingBuildGroup = (Vec<GitOpsBuildCandidate>, Vec<ClosureRequest>);

/// Fleet deployment policy executor (ADR-005).
pub struct DeployFleetUseCase {
    ctx: Arc<AppContext>,
    pull_poll: PullPollPolicy,
}

impl DeployFleetUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self {
            ctx,
            pull_poll: PullPollPolicy::default(),
        }
    }

    /// Overrides permit polling timeout/interval (tests use a short policy).
    pub fn with_pull_poll_policy(mut self, policy: PullPollPolicy) -> Self {
        self.pull_poll = policy;
        self
    }

    /// Runs `options` over `hosts`, resolving each target's build placement
    /// from the shared policy (ADR-071).
    pub async fn execute(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        flake_path: &Path,
    ) -> Result<FleetSummary, NodError> {
        let inventory = hosts.clone();
        self.execute_placed(
            hosts,
            &inventory,
            BuilderOverride::None,
            options,
            flake_path,
        )
        .await
    }

    /// Runs `options` over `hosts` with an explicit placement policy.
    ///
    /// `inventory` is the whole discovered fleet: a target's configured build
    /// host need not be one of the deployment targets. `over` is a command
    /// line override, or [`BuilderOverride::None`] for the per-target cascade.
    pub async fn execute_placed(
        &self,
        hosts: Vec<HostEntity>,
        inventory: &[HostEntity],
        over: BuilderOverride,
        options: DeploymentOptions,
        flake_path: &Path,
    ) -> Result<FleetSummary, NodError> {
        self.execute_placed_with_rollout(hosts, inventory, over, options, flake_path, None)
            .await
    }

    /// Like [`Self::execute_placed`], carrying optional rollout state/permit context.
    pub async fn execute_placed_with_rollout(
        &self,
        hosts: Vec<HostEntity>,
        inventory: &[HostEntity],
        over: BuilderOverride,
        options: DeploymentOptions,
        flake_path: &Path,
        rollout: Option<RolloutPermitContext>,
    ) -> Result<FleetSummary, NodError> {
        if hosts.is_empty() {
            return Err(NodError::config("no hosts targeted for deployment"));
        }
        // A preview never builds, so it does not need a builder at all.
        if options.is_dry_run() {
            let targets = hosts
                .into_iter()
                .map(DeploymentTarget::local)
                .collect::<Vec<_>>();
            return self
                .execute_targets_with_rollout(targets, options, flake_path, None)
                .await;
        }

        let resolved = resolve_target_build_candidates(
            &self.ctx,
            &hosts,
            inventory,
            &over,
            &self.ctx.build_config(),
        )
        .await;
        let targets = hosts
            .into_iter()
            .zip(resolved)
            .map(|(host, resolved)| {
                let placement = resolved.primary_placement();
                let candidates = resolved.candidates.clone();
                DeploymentTarget::new(host, None, placement).with_candidates(candidates)
            })
            .collect();
        self.execute_targets_with_rollout(targets, options, flake_path, rollout)
            .await
    }

    /// Like [`Self::execute_placed_with_rollout`] with prebuilt closures (or
    /// pre-activation failures) from distributed build campaigns per host.
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_placed_with_rollout_and_prebuilt(
        &self,
        hosts: Vec<HostEntity>,
        inventory: &[HostEntity],
        over: BuilderOverride,
        options: DeploymentOptions,
        flake_path: &Path,
        rollout: Option<RolloutPermitContext>,
        prebuilt: HashMap<String, Result<RealizedClosure, NodError>>,
    ) -> Result<FleetSummary, NodError> {
        if hosts.is_empty() {
            return Err(NodError::config("no hosts targeted for deployment"));
        }
        if options.is_dry_run() {
            let targets = hosts
                .into_iter()
                .map(DeploymentTarget::local)
                .collect::<Vec<_>>();
            return self
                .execute_targets_with_rollout(targets, options, flake_path, None)
                .await;
        }
        let resolved = resolve_target_build_candidates(
            &self.ctx,
            &hosts,
            inventory,
            &over,
            &self.ctx.build_config(),
        )
        .await;
        let targets = hosts
            .into_iter()
            .zip(resolved)
            .map(|(host, resolved)| {
                let placement = resolved.primary_placement();
                let candidates = resolved.candidates.clone();
                let mut target =
                    DeploymentTarget::new(host, None, placement).with_candidates(candidates);
                if let Some(result) = prebuilt.get(&target.host.name).cloned() {
                    target = target.with_prebuilt(result);
                }
                target
            })
            .collect();
        self.execute_targets_with_rollout(targets, options, flake_path, rollout)
            .await
    }

    /// Runs `options` over runtime targets that already carry an optional
    /// inspected closure and a resolved build placement.
    pub async fn execute_targets(
        &self,
        targets: Vec<DeploymentTarget>,
        options: DeploymentOptions,
        flake_path: &Path,
    ) -> Result<FleetSummary, NodError> {
        self.execute_targets_with_rollout(targets, options, flake_path, None)
            .await
    }

    /// Runs `options` over targets while persisting/reading rollout state and
    /// issuing pull permits for pull-mode targets.
    pub async fn execute_targets_with_rollout(
        &self,
        targets: Vec<DeploymentTarget>,
        options: DeploymentOptions,
        flake_path: &Path,
        rollout: Option<RolloutPermitContext>,
    ) -> Result<FleetSummary, NodError> {
        if targets.is_empty() {
            return Err(NodError::config("no hosts targeted for deployment"));
        }
        let started = Instant::now();
        let run_id = options.run_id.clone().unwrap_or_else(RunId::generate);
        let mut options = options;
        options.run_id = Some(run_id.clone());
        let host_names: Vec<String> = targets.iter().map(|t| t.host.name.clone()).collect();

        if options.is_dry_run() {
            emit_started(&self.ctx, &run_id, &options, &host_names);
            let summary = self.stage_preview(targets, options).await;
            for outcome in &summary.outcomes {
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
            }
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        if options.concurrency == 0 {
            return Err(NodError::config("--concurrency must be at least 1"));
        }

        // The wave plan is validated before any build for an activation: a
        // dependency cycle is a property of the plan, and must be reported
        // without touching the store or a host. A build-only run has no waves,
        // so its dependency graph is irrelevant.
        let wave_indices = if options.action == DeploymentAction::Build {
            Vec::new()
        } else {
            let hosts = targets.iter().map(|target| target.host.clone()).collect();
            let plan = self.plan_for(hosts, options.clone());
            plan.wave_indices()?
        };

        emit_started(&self.ctx, &run_id, &options, &host_names);
        if let Some(rollout) = &rollout {
            rollout
                .recorder
                .set_phase(GitOpsRolloutPhase::Building)
                .await?;
        }
        let realized = self
            .build_targets(&targets, &options, flake_path, rollout.as_ref())
            .await?;

        if options.action == DeploymentAction::Build {
            let summary = self.build_outcomes(&targets, &realized, &options, run_id.clone());
            for outcome in &summary.outcomes {
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
            }
            if let Some(rollout) = &rollout {
                self.record_outcomes(&targets, &summary.outcomes, rollout)
                    .await?;
                if summary.outcomes.iter().all(|outcome| outcome.ok) {
                    rollout.recorder.mark_completed().await?;
                } else {
                    rollout.recorder.mark_failed("build action failed").await?;
                }
            }
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        if options.fail_fast && realized.values().any(|result| result.is_err()) {
            let mut outcomes = Vec::with_capacity(targets.len());
            for target in &targets {
                let outcome = match realized.get(&target.host.name) {
                    Some(Err(error)) => failed_outcome(&target.host.name, error),
                    _ => aborted_outcome(
                        &target.host.name,
                        "not activated: --fail-fast after a build failure",
                    ),
                };
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
                outcomes.push(outcome);
            }
            let summary = FleetSummary {
                run_id: run_id.clone(),
                outcomes,
                aborted: true,
                abort_reason: Some("pre-deployment build failure".to_string()),
            };
            if let Some(rollout) = &rollout {
                self.record_outcomes(&targets, &summary.outcomes, rollout)
                    .await?;
                rollout
                    .recorder
                    .mark_failed("pre-deployment build failure")
                    .await?;
            }
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        let hosts: Vec<HostEntity> = targets.iter().map(|target| target.host.clone()).collect();
        let (starting_wave, persisted_waves) = if let Some(rollout) = &rollout {
            rollout
                .recorder
                .set_phase(GitOpsRolloutPhase::Activating)
                .await?;
            let snapshot = rollout.recorder.snapshot().await;
            (
                snapshot.wave_index,
                snapshot.waves.len().max(wave_indices.len()),
            )
        } else {
            (0, wave_indices.len())
        };
        let total_waves = persisted_waves;
        let mut summary = FleetSummary {
            run_id: run_id.clone(),
            outcomes: Vec::new(),
            aborted: false,
            abort_reason: None,
        };

        // Staged promotion is composed from existing primitives: DAG
        // `dependsOn`/wave ordering, the canary promotion gate below, and
        // policy approvals/windows. No separate environment registry is needed.
        for (wave_index, wave) in wave_indices.iter().enumerate() {
            if let Some(rollout) = &rollout {
                let persisted_wave = starting_wave
                    .saturating_add(wave_index)
                    .min(total_waves.saturating_sub(1));
                rollout.recorder.set_wave_index(persisted_wave).await?;
            }
            let wave_outcomes = self
                .run_wave(
                    &targets,
                    &realized,
                    wave,
                    options.clone(),
                    run_id.clone(),
                    rollout.clone(),
                    self.pull_poll,
                )
                .await;
            let mut failed = false;
            for outcome in wave_outcomes {
                if !outcome.ok {
                    failed = true;
                }
                summary.outcomes.push(outcome);
            }
            if failed && options.fail_fast {
                summary.aborted = true;
                break;
            }
            if wave_index == 0
                && options.strategy == RolloutStrategy::Canary
                && !failed
                && !summary.aborted
            {
                if let Some(reason) = self
                    .evaluate_canary_gate(&hosts, wave, &summary.outcomes, &options, &run_id)
                    .await
                {
                    summary.aborted = true;
                    summary.abort_reason = Some(reason);
                    break;
                }
            }
        }
        if let Some(rollout) = &rollout {
            // Mark any target skipped by an abort so host state is explicit.
            for target in &targets {
                if !summary
                    .outcomes
                    .iter()
                    .any(|outcome| outcome.host_name == target.host.name)
                {
                    let _ = rollout
                        .recorder
                        .set_host_state(
                            &target.host.name,
                            GitOpsHostRolloutState::Skipped,
                            None,
                            None,
                            summary.abort_reason.clone(),
                            None,
                        )
                        .await;
                }
            }
            self.record_outcomes(&targets, &summary.outcomes, rollout)
                .await?;
            if summary.aborted || summary.outcomes.iter().any(|outcome| !outcome.ok) {
                let detail = summary
                    .abort_reason
                    .clone()
                    .unwrap_or_else(|| "one or more hosts failed".to_string());
                rollout.recorder.mark_failed(detail).await?;
            } else {
                rollout.recorder.mark_completed().await?;
            }
        }
        emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
        Ok(summary)
    }

    async fn record_outcomes(
        &self,
        targets: &[DeploymentTarget],
        outcomes: &[HostOutcome],
        rollout: &RolloutPermitContext,
    ) -> Result<(), NodError> {
        for outcome in outcomes {
            let target = targets
                .iter()
                .find(|target| target.host.name == outcome.host_name);
            let target_closure = target.and_then(|target| {
                target
                    .declared
                    .as_ref()
                    .map(|declared| declared.out_path.display().to_string())
            });
            let host_state = match outcome.state {
                DeploymentState::Completed => GitOpsHostRolloutState::Deployed,
                DeploymentState::RolledBack => GitOpsHostRolloutState::RolledBack,
                DeploymentState::Failed => GitOpsHostRolloutState::Failed,
                DeploymentState::Prepared => GitOpsHostRolloutState::Skipped,
                _ => GitOpsHostRolloutState::Skipped,
            };
            let _ = rollout
                .recorder
                .clear_pending_permit(&outcome.host_name)
                .await;
            rollout
                .recorder
                .set_host_state(
                    &outcome.host_name,
                    host_state,
                    target_closure
                        .clone()
                        .filter(|_| outcome.state == DeploymentState::Completed),
                    target_closure,
                    outcome.failure.clone(),
                    outcome.health_verdict.clone(),
                )
                .await?;
        }
        Ok(())
    }

    /// Evaluates the canary promotion gate after the first wave deployed
    /// successfully.
    ///
    /// The gate emits `gate_evaluated { gate: "canary" }` with the final
    /// verdict. When a hold is configured the canary is observed again after
    /// the hold; a failed gate stops promotion but deliberately leaves the
    /// canary deployed so an operator can inspect it (no automatic rollback).
    /// Returns the abort reason when the gate fails.
    async fn evaluate_canary_gate(
        &self,
        hosts: &[HostEntity],
        wave: &[usize],
        outcomes: &[HostOutcome],
        options: &DeploymentOptions,
        run_id: &RunId,
    ) -> Option<String> {
        let canary_index = *wave.first()?;
        let host = &hosts[canary_index];
        let outcome = outcomes
            .iter()
            .find(|outcome| outcome.host_name == host.name)?;

        let mut verdict = outcome.health_verdict.clone();
        let mut hold_note = String::new();
        if options.canary_hold_secs > 0 {
            tokio::time::sleep(Duration::from_secs(options.canary_hold_secs)).await;
            let observed = self.ctx.deployer_for(host).observe_health(host).await;
            verdict = Some(match observed {
                Ok(verdict) => verdict,
                Err(error) => HealthVerdict::Unverified {
                    reason: format!("health re-observation failed: {error}"),
                },
            });
            hold_note = format!(" after {}s hold", options.canary_hold_secs);
        }

        let passed = if options.require_canary_healthy {
            matches!(verdict, Some(HealthVerdict::Healthy))
        } else {
            true
        };
        let detail = match (&verdict, passed) {
            (Some(HealthVerdict::Healthy), true) => {
                format!("canary {} healthy{hold_note}", host.name)
            }
            (Some(verdict), true) => {
                format!(
                    "canary {} gate passed{hold_note} (health: {})",
                    host.name,
                    health_verdict_label(verdict)
                )
            }
            (None, true) => format!("canary {} gate passed{hold_note}", host.name),
            (Some(verdict), false) => format!(
                "canary {} is not healthy{hold_note}: {}",
                host.name,
                health_verdict_label(verdict)
            ),
            (None, false) => format!(
                "canary {} is not healthy{hold_note}: no health verdict recorded",
                host.name
            ),
        };
        emit_gate_evaluated(&self.ctx, run_id, passed, &detail);
        if passed {
            None
        } else {
            Some(format!("canary gate failed: {detail}"))
        }
    }

    /// Runs one rollout wave; each host drives a state machine concurrently,
    /// with in-flight concurrency bounded by the semaphore.
    #[allow(clippy::too_many_arguments)]
    async fn run_wave(
        &self,
        targets: &[DeploymentTarget],
        realized: &HashMap<String, Result<RealizedClosure, NodError>>,
        wave: &[usize],
        options: DeploymentOptions,
        run_id: RunId,
        rollout: Option<RolloutPermitContext>,
        pull_poll: PullPollPolicy,
    ) -> Vec<HostOutcome> {
        let mut tasks: Vec<Pin<Box<dyn Future<Output = HostOutcome> + Send>>> = Vec::new();
        for idx in wave.iter() {
            let target = &targets[*idx];
            let built = realized.get(&target.host.name).cloned().unwrap_or_else(|| {
                Err(NodError::internal(format!(
                    "no realization result for '{}'",
                    target.host.name
                )))
            });
            let ctx_c = self.ctx.clone();
            let host_c = target.host.clone();
            let opts_c = options.clone();
            let run_id_c = run_id.clone();
            let rollout_c = rollout.clone();
            tasks.push(Box::pin(run_host(
                ctx_c, host_c, built, opts_c, run_id_c, rollout_c, pull_poll,
            )));
        }
        run_bounded(options.concurrency, tasks).await
    }

    /// Realizes every target's closure using its ordered candidate list.
    ///
    /// Targets are batched per primary candidate; failed targets are retried
    /// on the next candidate in their plan without retrying closures already
    /// realized. `build_max_parallel` bounds concurrent builder groups.
    async fn build_targets(
        &self,
        targets: &[DeploymentTarget],
        options: &DeploymentOptions,
        flake_path: &Path,
        rollout: Option<&RolloutPermitContext>,
    ) -> Result<HashMap<String, Result<RealizedClosure, NodError>>, NodError> {
        let mut results = HashMap::with_capacity(targets.len());
        // candidate key -> (candidates, requests)
        let mut groups: HashMap<BuildGroupKey, PendingBuildGroup> = HashMap::new();
        for target in targets {
            if let Some(prebuilt) = &target.prebuilt {
                match prebuilt {
                    Ok(closure) => {
                        if let Some(rollout) = rollout {
                            rollout
                                .recorder
                                .record_build_result(GitOpsBuildResult {
                                    target: target.host.name.clone(),
                                    state: GitOpsBuildResultState::Succeeded,
                                    closure_path: Some(closure.path.display().to_string()),
                                    provenance: closure
                                        .provenance
                                        .as_ref()
                                        .map(provenance_to_build),
                                    failure: None,
                                })
                                .await?;
                        }
                        results.insert(target.host.name.clone(), Ok(closure.clone()));
                    }
                    Err(error) => {
                        if let Some(rollout) = rollout {
                            rollout
                                .recorder
                                .record_build_result(GitOpsBuildResult {
                                    target: target.host.name.clone(),
                                    state: GitOpsBuildResultState::Failed,
                                    closure_path: None,
                                    provenance: None,
                                    failure: Some(error.to_string()),
                                })
                                .await?;
                        }
                        results.insert(target.host.name.clone(), Err(error.clone()));
                    }
                }
                continue;
            }
            if let Some(rollout) = rollout {
                if let Some(result) = rollout.recorder.build_result(&target.host.name).await {
                    if let Some(closure) = realized_closure_from_build(&result) {
                        let matches = target
                            .declared
                            .as_ref()
                            .map(|declared| declared.out_path == closure.path)
                            .unwrap_or(true);
                        if matches {
                            results.insert(target.host.name.clone(), Ok(closure));
                            continue;
                        }
                    }
                }
            }
            if let BuildPlacement::Failed(error) = &target.placement {
                if target.candidates.is_empty() {
                    if let Some(rollout) = rollout {
                        rollout
                            .recorder
                            .record_build_result(GitOpsBuildResult {
                                target: target.host.name.clone(),
                                state: GitOpsBuildResultState::Failed,
                                closure_path: None,
                                provenance: None,
                                failure: Some(error.to_string()),
                            })
                            .await?;
                    }
                    results.insert(target.host.name.clone(), Err(error.clone()));
                    continue;
                }
            }
            let candidates = if target.candidates.is_empty() {
                synthetic_candidates(&target.placement)
            } else {
                target.candidates.clone()
            };
            if candidates.is_empty() {
                results.insert(
                    target.host.name.clone(),
                    Err(match &target.placement {
                        BuildPlacement::Failed(error) => error.clone(),
                        _ => NodError::config(format!(
                            "target '{}' has no build candidate",
                            target.host.name
                        )),
                    }),
                );
                continue;
            }
            let request = ClosureRequest::for_host(&target.host, target.declared.clone());
            let key = candidate_group_key(&candidates);
            groups
                .entry(key)
                .or_insert_with(|| (candidates, Vec::new()))
                .1
                .push(request);
        }

        let max_parallel = options.build_max_parallel.max(1);
        let mut pending: Vec<PendingBuildGroup> = groups.into_values().collect();
        pending.sort_by(|left, right| {
            candidate_group_key(&left.0).cmp(&candidate_group_key(&right.0))
        });
        while !pending.is_empty() {
            let semaphore = Arc::new(Semaphore::new(max_parallel));
            let mut set = JoinSet::new();
            for (candidates, requests) in pending {
                let ctx = self.ctx.clone();
                let flake = flake_path.to_path_buf();
                let verbose = options.verbose;
                let permit = semaphore.clone();
                let primary = candidates[0].clone();
                let target_names: Vec<String> = requests
                    .iter()
                    .map(|request| request.target.clone())
                    .collect();
                set.spawn(async move {
                    let _permit = permit.acquire().await.ok();
                    let builder = candidate_builder(&primary);
                    let result = ctx
                        .realize_closures(&flake, &requests, builder.as_ref(), verbose)
                        .await;
                    (target_names, candidates, result)
                });
            }
            let mut retry: HashMap<BuildGroupKey, PendingBuildGroup> = HashMap::new();
            while let Some(joined) = set.join_next().await {
                let (target_names, candidates, result) = joined.map_err(|error| {
                    NodError::internal(format!("closure realization task failed: {error}"))
                })?;
                let mut per_target: HashMap<String, Result<RealizedClosure, NodError>> =
                    HashMap::new();
                match result {
                    Ok(target_results) => {
                        for entry in target_results {
                            per_target.insert(entry.target, entry.result);
                        }
                    }
                    Err(error) => {
                        for target in &target_names {
                            per_target.insert(target.clone(), Err(error.clone()));
                        }
                    }
                }
                let next_candidates = candidates.get(1..).map(ToOwned::to_owned);
                for target in target_names {
                    let outcome = per_target.remove(&target).unwrap_or_else(|| {
                        Err(NodError::internal(format!(
                            "closure realization returned no result for '{target}'"
                        )))
                    });
                    match outcome {
                        Ok(closure) => {
                            if let Some(rollout) = rollout {
                                rollout
                                    .recorder
                                    .record_build_result(GitOpsBuildResult {
                                        target: target.clone(),
                                        state: GitOpsBuildResultState::Succeeded,
                                        closure_path: Some(closure.path.display().to_string()),
                                        provenance: closure
                                            .provenance
                                            .as_ref()
                                            .map(provenance_to_build),
                                        failure: None,
                                    })
                                    .await?;
                            }
                            results.insert(target, Ok(closure));
                        }
                        Err(error) => {
                            if let Some(rest) =
                                next_candidates.as_ref().filter(|rest| !rest.is_empty())
                            {
                                let target_host = targets
                                    .iter()
                                    .find(|candidate| candidate.host.name == target)
                                    .map(|candidate| &candidate.host);
                                if let Some(host) = target_host {
                                    let request = ClosureRequest::for_host(
                                        host,
                                        targets
                                            .iter()
                                            .find(|candidate| candidate.host.name == target)
                                            .and_then(|candidate| candidate.declared.clone()),
                                    );
                                    let key = candidate_group_key(rest);
                                    retry
                                        .entry(key)
                                        .or_insert_with(|| (rest.clone(), Vec::new()))
                                        .1
                                        .push(request);
                                    tracing::warn!(
                                        target = %target,
                                        error = %error,
                                        "builder candidate failed; trying next candidate"
                                    );
                                } else {
                                    if let Some(rollout) = rollout {
                                        rollout
                                            .recorder
                                            .record_build_result(GitOpsBuildResult {
                                                target: target.clone(),
                                                state: GitOpsBuildResultState::Failed,
                                                closure_path: None,
                                                provenance: None,
                                                failure: Some(error.to_string()),
                                            })
                                            .await?;
                                    }
                                    results.insert(target, Err(error));
                                }
                            } else {
                                if let Some(rollout) = rollout {
                                    rollout
                                        .recorder
                                        .record_build_result(GitOpsBuildResult {
                                            target: target.clone(),
                                            state: GitOpsBuildResultState::Failed,
                                            closure_path: None,
                                            provenance: None,
                                            failure: Some(error.to_string()),
                                        })
                                        .await?;
                                }
                                results.insert(target, Err(error));
                            }
                        }
                    }
                }
            }
            pending = retry.into_values().collect();
            pending.sort_by(|left, right| {
                candidate_group_key(&left.0).cmp(&candidate_group_key(&right.0))
            });
        }
        Ok(results)
    }

    /// `--action build`: report realized closures without transferring or
    /// activating them, creating the out-link symlink when requested.
    fn build_outcomes(
        &self,
        targets: &[DeploymentTarget],
        realized: &HashMap<String, Result<RealizedClosure, NodError>>,
        options: &DeploymentOptions,
        run_id: RunId,
    ) -> FleetSummary {
        let mut outcomes = Vec::with_capacity(targets.len());
        for target in targets {
            match realized.get(&target.host.name) {
                Some(Ok(closure)) => {
                    if let Some(link) = &options.out_link {
                        // Best-effort: a symlink failure does not fail the
                        // build (the closure was already realized).
                        std::os::unix::fs::symlink(&closure.path, link).ok();
                    }
                    outcomes.push(HostOutcome::new(
                        target.host.name.clone(),
                        DeploymentState::Prepared,
                    ));
                }
                Some(Err(error)) => outcomes.push(failed_outcome(&target.host.name, error)),
                None => outcomes.push(failed_outcome(
                    &target.host.name,
                    &NodError::internal(format!(
                        "no realization result for '{}'",
                        target.host.name
                    )),
                )),
            }
        }
        FleetSummary {
            run_id,
            outcomes,
            aborted: false,
            abort_reason: None,
        }
    }

    /// Dry-run: stage every host as `Prepared`; no closure is built and no
    /// switch is ever issued.
    async fn stage_preview(
        &self,
        targets: Vec<DeploymentTarget>,
        options: DeploymentOptions,
    ) -> FleetSummary {
        let hosts = targets
            .into_iter()
            .map(|target| target.host)
            .collect::<Vec<_>>();
        let run_id = options.run_id.clone().unwrap_or_else(RunId::generate);
        let plan = self.plan_for(hosts, options);
        let mut outcomes = Vec::<HostOutcome>::with_capacity(plan.targets.len());
        for target in plan.targets {
            outcomes.push(HostOutcome::new(
                target.host_name,
                DeploymentState::Prepared,
            ));
        }
        FleetSummary {
            run_id,
            outcomes,
            aborted: false,
            abort_reason: None,
        }
    }

    /// Builds a `DeploymentPlan` (ordered target list + policy).
    pub fn plan_for(&self, hosts: Vec<HostEntity>, options: DeploymentOptions) -> DeploymentPlan {
        let mut plan = DeploymentPlan::from_hosts(hosts, options.action.clone());
        plan.options = options;
        plan
    }
}

fn synthetic_candidates(placement: &BuildPlacement) -> Vec<GitOpsBuildCandidate> {
    match placement {
        BuildPlacement::Local => vec![GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::LocalFallback,
            host: None,
            node_id: None,
            peer_endpoint: None,
            local: true,
            selector: None,
        }],
        BuildPlacement::Remote(builder) => vec![GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::ConfiguredBuildHost,
            host: Some(builder.name.clone()),
            node_id: builder.node_id.map(|id| id.to_hex()),
            peer_endpoint: builder.peer_endpoint.clone(),
            local: false,
            selector: None,
        }],
        BuildPlacement::Failed(_) => Vec::new(),
    }
}

fn candidate_group_key(candidates: &[GitOpsBuildCandidate]) -> (String, Vec<String>) {
    (
        candidates
            .first()
            .map(GitOpsBuildCandidate::key)
            .unwrap_or_default(),
        candidates.iter().map(GitOpsBuildCandidate::key).collect(),
    )
}

fn emit_started(
    ctx: &Arc<AppContext>,
    run_id: &RunId,
    options: &DeploymentOptions,
    hosts: &[String],
) {
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::DeploymentStarted {
            run_id: run_id.clone(),
            action: options.action.clone(),
            dry_run: options.is_dry_run(),
            hosts: hosts.to_vec(),
        });
    }
}

fn emit_host_state(ctx: &Arc<AppContext>, run_id: &RunId, host: &str, state: &DeploymentState) {
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::HostStateChanged {
            run_id: run_id.clone(),
            host: host.to_string(),
            state: state.clone(),
        });
    }
}

fn emit_finished(
    ctx: &Arc<AppContext>,
    run_id: &RunId,
    summary: &FleetSummary,
    duration_ms: Option<u64>,
) {
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::DeploymentFinished {
            run_id: run_id.clone(),
            aborted: summary.aborted,
            outcomes: summary.outcomes.iter().map(HostOutcome::to_dto).collect(),
            duration_ms,
        });
    }
}

fn emit_gate_evaluated(ctx: &Arc<AppContext>, run_id: &RunId, passed: bool, detail: &str) {
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::GateEvaluated {
            run_id: run_id.clone(),
            gate: "canary".to_string(),
            passed,
            detail: Some(detail.to_string()),
        });
    }
}

fn health_verdict_label(verdict: &HealthVerdict) -> String {
    match verdict {
        HealthVerdict::Healthy => "healthy".to_string(),
        HealthVerdict::Degraded { problems } => format!("degraded ({})", problems.join(", ")),
        HealthVerdict::DegradedPreExisting { problems } => {
            format!("degraded pre-existing ({})", problems.join(", "))
        }
        HealthVerdict::Unverified { reason } => format!("unverified ({reason})"),
        HealthVerdict::PendingReboot => "pending reboot".to_string(),
    }
}

fn tick_and_emit(
    ctx: &Arc<AppContext>,
    machine: &mut DeploymentStateMachine,
    event: DeploymentEvent,
    run_id: &RunId,
    host: &str,
) -> DeploymentState {
    let state = machine
        .tick(event)
        .expect("legal deployment state-machine transition");
    emit_host_state(ctx, run_id, host, &state);
    state
}

/// Drives one host through its ADR-003 lifecycle under a concurrency permit
/// (acquired by [`run_bounded`]), recording its duration.
#[allow(clippy::too_many_arguments)]
async fn run_host(
    ctx: Arc<AppContext>,
    host: HostEntity,
    build: Result<RealizedClosure, NodError>,
    options: DeploymentOptions,
    run_id: RunId,
    rollout: Option<RolloutPermitContext>,
    pull_poll: PullPollPolicy,
) -> HostOutcome {
    let started = Instant::now();
    let target_closure = build
        .as_ref()
        .ok()
        .map(|closure| closure.path.display().to_string());
    let mut outcome = run_host_inner(
        ctx.clone(),
        host.clone(),
        build,
        options,
        run_id,
        rollout.clone(),
        pull_poll,
    )
    .await;
    outcome.duration_ms = Some(elapsed_ms(started));
    if let Some(rollout) = &rollout {
        let _ = rollout.recorder.clear_pending_permit(&host.name).await;
        let host_state = match outcome.state {
            DeploymentState::Completed => GitOpsHostRolloutState::Deployed,
            DeploymentState::RolledBack => GitOpsHostRolloutState::RolledBack,
            DeploymentState::Failed => GitOpsHostRolloutState::Failed,
            _ => GitOpsHostRolloutState::Skipped,
        };
        let current = if outcome.state == DeploymentState::Completed {
            target_closure.clone()
        } else {
            None
        };
        let _ = rollout
            .recorder
            .set_host_state(
                &host.name,
                host_state,
                current,
                target_closure,
                outcome.failure.clone(),
                outcome.health_verdict.clone(),
            )
            .await;
    }
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_host_inner(
    ctx: Arc<AppContext>,
    host: HostEntity,
    build: Result<RealizedClosure, NodError>,
    options: DeploymentOptions,
    run_id: RunId,
    rollout: Option<RolloutPermitContext>,
    pull_poll: PullPollPolicy,
) -> HostOutcome {
    let mut machine = DeploymentStateMachine::prepared();
    emit_host_state(&ctx, &run_id, &host.name, &DeploymentState::Prepared);
    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::Begin,
        &run_id,
        &host.name,
    );
    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::EvalOk,
        &run_id,
        &host.name,
    );

    let closure = match build {
        Ok(closure) => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::BuildOk,
                &run_id,
                &host.name,
            );
            closure
        }
        Err(error) => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::BuildFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
    };

    if is_pull_target(&host) {
        return run_pull_host(
            ctx, host, closure, machine, options, run_id, rollout, pull_poll,
        )
        .await;
    }

    if let Some(rollout) = &rollout {
        let _ = rollout
            .recorder
            .set_host_state(
                &host.name,
                GitOpsHostRolloutState::Prepared,
                None,
                Some(closure.path.display().to_string()),
                None,
                None,
            )
            .await;
    }

    let earlier_sources = rollout
        .as_ref()
        .and_then(|rollout| rollout.earlier_wave_sources.get(&host.name))
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if let Err(error) = ctx
        .prepare_closure_for_with_peers(&host, &closure, earlier_sources)
        .await
    {
        tick_and_emit(
            &ctx,
            &mut machine,
            DeploymentEvent::TransferFail,
            &run_id,
            &host.name,
        );
        let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
        outcome.failure = Some(error.to_string());
        outcome.error = Some(error);
        return outcome;
    }
    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::TransferOk,
        &run_id,
        &host.name,
    );

    let deployer = ctx.deployer_for(&host);
    let activation_action = options.action.to_str();
    let report = match deployer
        .deploy_and_activate(&host, &closure.path, &activation_action, options.verbose)
        .await
    {
        Ok(report) => report,
        Err(error) if matches!(error, NodError::Busy { .. }) => {
            // Another deployment owns this host's lock. Do not roll back:
            // that would be a second writer touching the host.
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::SwitchFail,
                &run_id,
                &host.name,
            );
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::RollbackFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
        Err(error) => {
            let mut outcome = end_host(
                &mut machine,
                DeploymentEvent::SwitchFail,
                &host,
                &options,
                &ctx,
                &run_id,
                rollout.as_ref(),
                pull_poll,
            )
            .await;
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
    };

    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::SwitchOk,
        &run_id,
        &host.name,
    );

    use nod_domain::health::HealthVerdict;

    // Only a regression is the deployment's own damage; everything else is
    // reported, not punished (ADR-029).
    if let HealthVerdict::Degraded { problems } = &report.health {
        tracing::error!(
            host = %host.name,
            problems = %problems.join(", "),
            "deployment degraded the host"
        );
        let mut outcome = end_host(
            &mut machine,
            DeploymentEvent::VerifyFail,
            &host,
            &options,
            &ctx,
            &run_id,
            rollout.as_ref(),
            pull_poll,
        )
        .await;
        outcome.health_verified = Some(false);
        outcome.health_verdict = Some(report.health);
        return outcome;
    }

    match &report.health {
        HealthVerdict::DegradedPreExisting { problems } => tracing::warn!(
            host = %host.name,
            problems = %problems.join(", "),
            "health problems predate this deployment; not rolling back"
        ),
        HealthVerdict::Unverified { reason } => tracing::warn!(
            host = %host.name,
            reason = %reason,
            "deployment could not be verified"
        ),
        HealthVerdict::PendingReboot => tracing::warn!(
            host = %host.name,
            "activation requires a reboot before it takes effect"
        ),
        _ => {}
    }

    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::VerifyOk,
        &run_id,
        &host.name,
    );

    let mut outcome = HostOutcome::new(host.name, machine.state());
    // `health_verified` keeps its historical shape: `Some(true)` when the host
    // was observed healthy, `Some(false)` never reaches this line (Degraded
    // returns above), and `None` when there was nothing to observe.
    outcome.health_verified = match report.health {
        HealthVerdict::Healthy | HealthVerdict::DegradedPreExisting { .. } => Some(true),
        HealthVerdict::Unverified { .. } | HealthVerdict::PendingReboot => None,
        HealthVerdict::Degraded { .. } => Some(false),
    };
    outcome.health_verdict = Some(report.health);
    outcome
}

fn is_pull_target(host: &HostEntity) -> bool {
    host.nod_config
        .node
        .as_ref()
        .and_then(|node| node.gitops.as_ref())
        .is_some_and(|gitops| gitops.pull.enabled)
}

fn is_customer_held_target(host: &HostEntity) -> bool {
    host.nod_config
        .node
        .as_ref()
        .and_then(|node| node.authority.as_ref())
        .is_some_and(|authority| authority.kind == AuthorityKind::CustomerHeld)
}

fn authorization_matches_target(
    host: &HostEntity,
    authorization: &ReleaseAuthorization,
    closure: &str,
    digest: &str,
    action: GitOpsPullAction,
    now: nod_domain::time::Timestamp,
) -> bool {
    let Some(node) = host.nod_config.node.as_ref() else {
        return false;
    };
    let Some(authority) = node
        .authority
        .as_ref()
        .filter(|authority| authority.kind == AuthorityKind::CustomerHeld)
    else {
        return false;
    };
    let Ok(keys) = authority.authorization_key_ids() else {
        return false;
    };
    let policy = AuthorizationPolicy {
        keys: keys.into_iter().map(AuthorizationKeyId::new).collect(),
        max_validity_days: authority.max_validity_days_effective(),
        tenant: node.trust.tenant.clone(),
        trust_domain: node.trust.trust_domain.clone(),
    };
    if authorization.verify_document(&policy, now).is_err() {
        return false;
    }
    let Ok(entry) = authorization.entry_for(&host.name) else {
        return false;
    };
    entry.closure == closure
        && entry.closure_digest == digest
        && authorization.actions.contains(&action)
}

async fn select_customer_authorization(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
    closure: &str,
    digest: &str,
    action: GitOpsPullAction,
    now: nod_domain::time::Timestamp,
) -> Result<ReleaseAuthorization, NodError> {
    let directory = ctx
        .release_authorization_directory()
        .ok_or_else(|| NodError::authorization(AuthorizationError::Missing))?;
    let documents = directory.load_documents().await?;
    let mut best: Option<(u64, i64, String, ReleaseAuthorization)> = None;
    for (_name, bytes) in documents {
        let Ok(authorization) = parse_authorization_bytes(&bytes) else {
            continue;
        };
        if !authorization_matches_target(host, &authorization, closure, digest, action, now) {
            continue;
        }
        let digest_hex = authorization.digest().unwrap_or_default();
        let candidate = (
            authorization.release,
            authorization.expires_at.timestamp(),
            digest_hex,
        );
        if best
            .as_ref()
            .is_none_or(|(release, expires, digest_hex, _)| {
                candidate > (*release, *expires, digest_hex.clone())
            })
        {
            best = Some((candidate.0, candidate.1, candidate.2, authorization));
        }
    }
    best.map(|(_, _, _, authorization)| authorization)
        .ok_or_else(|| NodError::authorization(AuthorizationError::Missing))
}

async fn customer_held_local_rollback_result(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
) -> Result<(), NodError> {
    let value = ctx
        .execute_capability_for(
            host,
            builtin::EXEC_STATUS,
            json!({ "kind": "gitops_pull", "host": host.name }),
            None,
        )
        .await?;
    let status = value
        .get("pull")
        .cloned()
        .and_then(|raw| serde_json::from_value::<PullPermitStatus>(raw).ok())
        .ok_or_else(|| {
            NodError::authorization(AuthorizationError::Invalid(
                "target returned no pull status for local rollback outcome".into(),
            ))
        })?;
    let outcome = status
        .latest_result
        .as_ref()
        .and_then(|result| result.local_rollback.as_ref())
        .ok_or_else(|| {
            NodError::authorization(AuthorizationError::LocalRollbackFailed(
                "target reported no local rollback outcome".into(),
            ))
        })?;
    match outcome.status {
        LocalRollbackStatus::Succeeded | LocalRollbackStatus::Skipped => Ok(()),
        LocalRollbackStatus::Failed | LocalRollbackStatus::RollbackUnhealthy => Err(
            NodError::authorization(AuthorizationError::LocalRollbackFailed(
                outcome
                    .detail
                    .clone()
                    .unwrap_or_else(|| outcome.status.as_str().to_string()),
            )),
        ),
    }
}

fn pull_action_for(action: &DeploymentAction) -> Result<GitOpsPullAction, NodError> {
    match action {
        DeploymentAction::Switch => Ok(GitOpsPullAction::Switch),
        DeploymentAction::Test => Ok(GitOpsPullAction::Test),
        DeploymentAction::Boot => Ok(GitOpsPullAction::Boot),
        DeploymentAction::Rollback => Ok(GitOpsPullAction::Rollback),
        other => Err(NodError::config(format!(
            "deployment action '{}' cannot be executed through a pull permit",
            other.to_str()
        ))),
    }
}

enum PullWaitOutcome {
    Succeeded {
        health: HealthVerdict,
    },
    FailedPreActivation {
        error: NodError,
    },
    FailedActivation {
        error: NodError,
        health: Option<HealthVerdict>,
    },
    Timeout {
        detail: String,
    },
}

#[allow(clippy::too_many_arguments)]
async fn run_pull_host(
    ctx: Arc<AppContext>,
    host: HostEntity,
    closure: RealizedClosure,
    mut machine: DeploymentStateMachine,
    options: DeploymentOptions,
    run_id: RunId,
    rollout: Option<RolloutPermitContext>,
    pull_poll: PullPollPolicy,
) -> HostOutcome {
    let expected = closure.path.display().to_string();
    let Some(rollout) = rollout else {
        tick_and_emit(
            &ctx,
            &mut machine,
            DeploymentEvent::TransferFail,
            &run_id,
            &host.name,
        );
        let error = NodError::gitops(
            "gitops.pull_coordinator_missing",
            "pull target requires a GitOps rollout context/plan hash",
        );
        let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
        outcome.failure = Some(error.to_string());
        outcome.error = Some(error);
        return outcome;
    };
    let action = match pull_action_for(&options.action) {
        Ok(action) => action,
        Err(error) => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
    };
    let _ = rollout
        .recorder
        .set_host_state(
            &host.name,
            GitOpsHostRolloutState::Prepared,
            None,
            Some(expected.clone()),
            None,
            None,
        )
        .await;
    let earlier_sources = rollout
        .earlier_wave_sources
        .get(&host.name)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (expected_closure_digest, sources) = match ctx
        .prepare_store_sources_with_digest(&host, &closure, earlier_sources)
        .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
    };
    let now_ts = nod_domain::time::now();
    let customer_held_target = is_customer_held_target(&host);
    let reusable =
        rollout
            .recorder
            .pending_permit(&host.name)
            .await
            .filter(|pending| {
                pending.permit.action == action
                    && pending.permit.expected_closure == expected
                    && pending.permit.expected_closure_digest == expected_closure_digest
                    && pending.permit.store_sources == sources
                    && pending.permit.plan_hash == rollout.plan_hash
                    && pending.permit.authority_epoch == rollout.authority_epoch
                    && pending.permit.expires_at > now_ts
                    && (!customer_held_target
                        || pending.permit.release_authorization.as_ref().is_some_and(
                            |authorization| {
                                authorization_matches_target(
                                    &host,
                                    authorization,
                                    &expected,
                                    &expected_closure_digest,
                                    action,
                                    now_ts,
                                )
                            },
                        ))
            });
    let permit = if let Some(pending) = reusable {
        pending.permit
    } else {
        let _ = rollout.recorder.clear_pending_permit(&host.name).await;
        let release_authorization = if customer_held_target {
            match select_customer_authorization(
                &ctx,
                &host,
                &expected,
                &expected_closure_digest,
                action,
                now_ts,
            )
            .await
            {
                Ok(authorization) => Some(authorization),
                Err(error) => {
                    tick_and_emit(
                        &ctx,
                        &mut machine,
                        DeploymentEvent::TransferFail,
                        &run_id,
                        &host.name,
                    );
                    let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
                    outcome.failure = Some(error.to_string());
                    outcome.error = Some(error);
                    return outcome;
                }
            }
        } else {
            None
        };
        let sequence = match rollout.recorder.next_permit_sequence(&host.name).await {
            Ok(sequence) => sequence,
            Err(error) => {
                tick_and_emit(
                    &ctx,
                    &mut machine,
                    DeploymentEvent::TransferFail,
                    &run_id,
                    &host.name,
                );
                let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
                outcome.failure = Some(error.to_string());
                outcome.error = Some(error);
                return outcome;
            }
        };
        let draft = PullPermitDraft {
            plan_hash: rollout.plan_hash.clone(),
            revision: rollout.revision.clone(),
            action,
            expected_closure: expected.clone(),
            expected_closure_digest: expected_closure_digest.clone(),
            store_sources: sources,
            release_authorization,
            authority_epoch: rollout.authority_epoch,
            sequence,
        };
        let permit = match ctx.issue_pull_permit(&host, draft) {
            Ok(permit) => permit,
            Err(error) => {
                tick_and_emit(
                    &ctx,
                    &mut machine,
                    DeploymentEvent::TransferFail,
                    &run_id,
                    &host.name,
                );
                let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
                outcome.failure = Some(error.to_string());
                outcome.error = Some(error);
                return outcome;
            }
        };
        if let Err(error) = rollout
            .recorder
            .record_pending_permit(pending_permit_record(&host.name, permit.clone()))
            .await
        {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
        permit
    };
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::GitOpsPermitSent {
            permit_id: permit.permit_id.clone(),
            target: host.name.clone(),
            action: permit.action.as_str().to_string(),
            sequence: permit.sequence,
            authority_epoch: permit.authority_epoch,
            plan_hash: permit.plan_hash.clone(),
        });
    }
    let ack = match ctx.send_gitops_permit(&host, permit.clone()).await {
        Ok(ack) => ack,
        Err(error) => {
            let _ = rollout.recorder.clear_pending_permit(&host.name).await;
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            return outcome;
        }
    };
    let duplicate = !ack.accepted && ack.code.as_deref() == Some("gitops.permit_duplicate");
    if !ack.accepted && !duplicate {
        let error = NodError::gitops(
            ack.code
                .clone()
                .unwrap_or_else(|| "gitops.permit_rejected".into()),
            ack.message
                .clone()
                .unwrap_or_else(|| "target rejected pull permit".into()),
        );
        let _ = rollout.recorder.clear_pending_permit(&host.name).await;
        tick_and_emit(
            &ctx,
            &mut machine,
            DeploymentEvent::TransferFail,
            &run_id,
            &host.name,
        );
        let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
        outcome.failure = Some(error.to_string());
        outcome.error = Some(error);
        return outcome;
    }

    let wait = await_pull_permit(&ctx, &host, &permit, action, &expected, pull_poll).await;
    match wait {
        PullWaitOutcome::Succeeded { health } => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferOk,
                &run_id,
                &host.name,
            );
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::SwitchOk,
                &run_id,
                &host.name,
            );
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::VerifyOk,
                &run_id,
                &host.name,
            );
            match action {
                GitOpsPullAction::Rollback => {
                    if !permit.expected_closure.is_empty()
                        && !permit.expected_closure_digest.is_empty()
                    {
                        let _ = rollout
                            .recorder
                            .set_host_closure_provenance(
                                &host.name,
                                Some(permit.expected_closure_digest.clone()),
                                permit.store_sources.clone(),
                            )
                            .await;
                    }
                }
                _ => {
                    let _ = rollout
                        .recorder
                        .set_host_closure_provenance(
                            &host.name,
                            Some(permit.expected_closure_digest.clone()),
                            permit.store_sources.clone(),
                        )
                        .await;
                }
            }
            let mut outcome = HostOutcome::new(host.name, machine.state());
            outcome.health_verified = match health {
                HealthVerdict::Healthy | HealthVerdict::DegradedPreExisting { .. } => Some(true),
                HealthVerdict::Unverified { .. } | HealthVerdict::PendingReboot => None,
                HealthVerdict::Degraded { .. } => Some(false),
            };
            outcome.health_verdict = Some(health);
            outcome
        }
        PullWaitOutcome::FailedPreActivation { error } => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferFail,
                &run_id,
                &host.name,
            );
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            outcome
        }
        PullWaitOutcome::FailedActivation { error, health } => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferOk,
                &run_id,
                &host.name,
            );
            let event = if health.is_some()
                || error.to_string().contains("health")
                || error.to_string().contains("verification")
            {
                tick_and_emit(
                    &ctx,
                    &mut machine,
                    DeploymentEvent::SwitchOk,
                    &run_id,
                    &host.name,
                );
                DeploymentEvent::VerifyFail
            } else {
                DeploymentEvent::SwitchFail
            };
            let mut outcome = end_host(
                &mut machine,
                event,
                &host,
                &options,
                &ctx,
                &run_id,
                Some(&rollout),
                pull_poll,
            )
            .await;
            outcome.failure = Some(error.to_string());
            outcome.error = Some(error);
            if let Some(verdict) = health {
                outcome.health_verdict = Some(verdict.clone());
                outcome.health_verified = Some(!verdict.is_failure());
            }
            outcome
        }
        PullWaitOutcome::Timeout { detail } => {
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::TransferOk,
                &run_id,
                &host.name,
            );
            tick_and_emit(
                &ctx,
                &mut machine,
                DeploymentEvent::SwitchOk,
                &run_id,
                &host.name,
            );
            let error = NodError::timeout(detail.clone());
            let mut outcome = end_host(
                &mut machine,
                DeploymentEvent::VerifyFail,
                &host,
                &options,
                &ctx,
                &run_id,
                Some(&rollout),
                pull_poll,
            )
            .await;
            outcome.failure = Some(detail);
            outcome.error = Some(error);
            outcome
        }
    }
}

async fn await_pull_permit(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
    permit: &GitOpsPermit,
    action: GitOpsPullAction,
    expected: &str,
    poll: PullPollPolicy,
) -> PullWaitOutcome {
    let deadline = tokio::time::Instant::now() + poll.timeout;
    let mut last_detail = "waiting for target pull permit result".to_string();
    loop {
        let status = ctx
            .execute_capability_for(
                host,
                builtin::EXEC_STATUS,
                json!({ "kind": "gitops_pull", "host": host.name }),
                None,
            )
            .await;
        match status {
            Ok(value) => match value
                .get("pull")
                .cloned()
                .and_then(|raw| serde_json::from_value::<PullPermitStatus>(raw).ok())
            {
                Some(status) => {
                    if let Some(result) = status
                        .latest_result
                        .as_ref()
                        .filter(|result| result.permit_id == permit.permit_id)
                    {
                        if result.status == PullPermitExecutionStatus::Failed {
                            let error = NodError::gitops(
                                "gitops.pull_failed",
                                result.detail.clone().unwrap_or_else(|| {
                                    format!("pull permit failed at stage {}", result.stage)
                                }),
                            );
                            let pre_activation = matches!(
                                result.stage.as_str(),
                                "pull" | "policy" | "authorization"
                            );
                            return if pre_activation {
                                PullWaitOutcome::FailedPreActivation { error }
                            } else {
                                PullWaitOutcome::FailedActivation {
                                    error,
                                    health: result.health.clone(),
                                }
                            };
                        }
                        let mut closure_ok = true;
                        if action == GitOpsPullAction::Switch {
                            match ctx
                                .execute_capability_for(
                                    host,
                                    builtin::EXEC_STATUS,
                                    json!({ "kind": "current_closure", "host": host.name }),
                                    None,
                                )
                                .await
                            {
                                Ok(value) => {
                                    let current = value
                                        .get("current_closure")
                                        .and_then(|value| value.as_str());
                                    closure_ok = current == Some(expected);
                                    if !closure_ok {
                                        last_detail = format!(
                                            "target reports current closure {} instead of {expected}",
                                            current.unwrap_or("none")
                                        );
                                    }
                                }
                                Err(error) => {
                                    closure_ok = false;
                                    last_detail = format!("current closure poll failed: {error}");
                                }
                            }
                        }
                        if closure_ok {
                            match poll_target_health(ctx, host).await {
                                Ok(verdict)
                                    if matches!(
                                        verdict,
                                        HealthVerdict::Healthy
                                            | HealthVerdict::DegradedPreExisting { .. }
                                    ) =>
                                {
                                    return PullWaitOutcome::Succeeded { health: verdict };
                                }
                                Ok(verdict) => {
                                    if matches!(verdict, HealthVerdict::Degraded { .. }) {
                                        return PullWaitOutcome::FailedActivation {
                                            error: NodError::health_check(format!(
                                                "target health is degraded: {}",
                                                health_verdict_label(&verdict)
                                            )),
                                            health: Some(verdict),
                                        };
                                    }
                                    last_detail = format!(
                                        "target health is {}",
                                        health_verdict_label(&verdict)
                                    );
                                }
                                Err(error) => {
                                    last_detail = format!("health poll failed: {error}");
                                }
                            }
                        }
                    } else if status
                        .pending
                        .iter()
                        .any(|pending| pending.permit_id == permit.permit_id)
                    {
                        last_detail = "permit is queued on target".to_string();
                    } else {
                        last_detail = "permit was not observed in target state".to_string();
                    }
                }
                None => last_detail = "target returned no pull permit status".to_string(),
            },
            Err(error) => last_detail = format!("target status poll failed: {error}"),
        }
        if tokio::time::Instant::now() >= deadline {
            return PullWaitOutcome::Timeout {
                detail: format!(
                    "timed out after {}s waiting for pull permit {}: {last_detail}",
                    poll.timeout.as_secs(),
                    permit.permit_id
                ),
            };
        }
        tokio::time::sleep(poll.interval).await;
    }
}

async fn poll_target_health(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
) -> Result<HealthVerdict, NodError> {
    let value = ctx
        .execute_capability_for(
            host,
            builtin::EXEC_HEALTH,
            json!({ "host": host.name }),
            None,
        )
        .await?;
    let raw = value.get("health").cloned().ok_or_else(|| {
        NodError::capability(
            "capability.precondition",
            "target exec.health returned no health verdict",
        )
    })?;
    serde_json::from_value(raw).map_err(|error| {
        NodError::capability(
            "capability.precondition",
            format!("target exec.health returned an invalid verdict: {error}"),
        )
    })
}

async fn rollback_pull_target(
    ctx: &Arc<AppContext>,
    host: &HostEntity,
    rollout: Option<&RolloutPermitContext>,
    pull_poll: PullPollPolicy,
) -> Result<(), NodError> {
    if is_customer_held_target(host) {
        return Err(NodError::authorization(AuthorizationError::RollbackRefused));
    }
    let rollout = rollout.ok_or_else(|| {
        NodError::gitops(
            "gitops.pull_coordinator_missing",
            "pull rollback requires a GitOps rollout context",
        )
    })?;
    let host_rollout = rollout
        .recorder
        .snapshot()
        .await
        .hosts
        .get(&host.name)
        .cloned();
    let expected_closure = host_rollout
        .as_ref()
        .and_then(|state| state.current_closure.clone())
        .unwrap_or_default();
    let expected_closure_digest = host_rollout
        .as_ref()
        .and_then(|state| state.current_closure_digest.clone())
        .unwrap_or_default();
    let store_sources = if expected_closure.is_empty() || expected_closure_digest.is_empty() {
        Vec::new()
    } else {
        host_rollout
            .as_ref()
            .map(|state| state.current_store_sources.clone())
            .unwrap_or_default()
    };
    let sequence = rollout.recorder.next_permit_sequence(&host.name).await?;
    let draft = PullPermitDraft {
        plan_hash: rollout.plan_hash.clone(),
        revision: rollout.revision.clone(),
        action: GitOpsPullAction::Rollback,
        expected_closure,
        expected_closure_digest,
        store_sources,
        release_authorization: None,
        authority_epoch: rollout.authority_epoch,
        sequence,
    };
    let permit = ctx.issue_pull_permit(host, draft)?;
    rollout
        .recorder
        .record_pending_permit(pending_permit_record(&host.name, permit.clone()))
        .await?;
    if let Some(sink) = ctx.event_sink() {
        sink.emit(Event::GitOpsPermitSent {
            permit_id: permit.permit_id.clone(),
            target: host.name.clone(),
            action: permit.action.as_str().to_string(),
            sequence: permit.sequence,
            authority_epoch: permit.authority_epoch,
            plan_hash: permit.plan_hash.clone(),
        });
    }
    let ack = ctx
        .send_gitops_permit(host, permit.clone())
        .await
        .map_err(|error| {
            NodError::rollback_failure(format!(
                "cannot send rollback permit to '{}': {error}",
                host.name
            ))
        })?;
    let duplicate = !ack.accepted && ack.code.as_deref() == Some("gitops.permit_duplicate");
    if !ack.accepted && !duplicate {
        return Err(NodError::rollback_failure(format!(
            "target '{}' rejected rollback permit: {} {}",
            host.name,
            ack.code.as_deref().unwrap_or("gitops.permit_rejected"),
            ack.message.as_deref().unwrap_or("")
        )));
    }
    match await_pull_permit(
        ctx,
        host,
        &permit,
        GitOpsPullAction::Rollback,
        "",
        pull_poll,
    )
    .await
    {
        PullWaitOutcome::Succeeded { .. } => Ok(()),
        PullWaitOutcome::FailedPreActivation { error }
        | PullWaitOutcome::FailedActivation { error, .. } => Err(NodError::rollback_failure(
            format!("rollback permit failed: {error}"),
        )),
        PullWaitOutcome::Timeout { detail } => Err(NodError::rollback_failure(detail)),
    }
}

/// Builds a failed outcome carrying the build error.
fn failed_outcome(host_name: &str, error: &NodError) -> HostOutcome {
    let mut outcome = HostOutcome::new(host_name, DeploymentState::Failed);
    outcome.failure = Some(error.to_string());
    outcome.error = Some(error.clone());
    outcome
}

/// Builds an outcome for a host that was never activated because a
/// `--fail-fast` run stopped after a build failure.
fn aborted_outcome(host_name: &str, detail: &str) -> HostOutcome {
    let mut outcome = HostOutcome::new(host_name, DeploymentState::Prepared);
    outcome.ok = false;
    outcome.failure = Some(detail.to_string());
    outcome
}

/// Bounded concurrent collector (ADR-005): runs `tasks` under a shared
/// semaphore of `concurrency` permits and joins them, returning outcomes as
/// each task completes (JoinSet completion order, not spawn order). Shared by
/// activation waves and `--action build` so both obey the same concurrency
/// budget without hand-rolling the scaffolding.
async fn run_bounded(
    concurrency: usize,
    tasks: Vec<Pin<Box<dyn Future<Output = HostOutcome> + Send>>>,
) -> Vec<HostOutcome> {
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut set = JoinSet::<HostOutcome>::new();
    for task in tasks {
        let sem_c = sem.clone();
        set.spawn(async move {
            // Permit stays alive for the whole task; dropping it frees the slot.
            let _permit = sem_c.acquire().await.ok();
            task.await
        });
    }
    set.join_all().await
}

/// Advances to `RollbackTriggered`, then rolls back when enabled (ADR-003).
#[allow(clippy::too_many_arguments)]
async fn end_host(
    machine: &mut DeploymentStateMachine,
    event: DeploymentEvent,
    host: &HostEntity,
    options: &DeploymentOptions,
    ctx: &Arc<AppContext>,
    run_id: &RunId,
    rollout: Option<&RolloutPermitContext>,
    pull_poll: PullPollPolicy,
) -> HostOutcome {
    debug_assert!(
        matches!(
            event,
            DeploymentEvent::SwitchFail | DeploymentEvent::VerifyFail
        ),
        "pre-activation failures must not enter the rollback path"
    );
    tick_and_emit(ctx, machine, event, run_id, &host.name);
    if options.auto_rollback {
        let rollback = if is_pull_target(host) {
            if is_customer_held_target(host) {
                // Never send rollback permits to customer-held targets: the
                // device rolls back locally and the coordinator reads its result.
                customer_held_local_rollback_result(ctx, host).await
            } else {
                rollback_pull_target(ctx, host, rollout, pull_poll).await
            }
        } else {
            ctx.deployer_for(host).rollback(host).await
        };
        if rollback.is_ok() {
            tick_and_emit(
                ctx,
                machine,
                DeploymentEvent::RollbackOk,
                run_id,
                &host.name,
            );
            return HostOutcome::new(host.name.clone(), machine.state());
        }
    }
    tick_and_emit(
        ctx,
        machine,
        DeploymentEvent::RollbackFail,
        run_id,
        &host.name,
    );
    HostOutcome::new(host.name.clone(), machine.state())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::closure::{ClosureRequest, RealizedClosure, TargetResult};
    use nod_domain::health::{DeploymentReport, HealthVerdict};
    use nod_domain::host::BuilderHost;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::PathBuf;

    mock! {
        FakeDeployer {}
        #[async_trait]
        impl DeployerPort for FakeDeployer {
            async fn check_reachability(&self, host: &HostEntity) -> Result<bool, NodError>;
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
            async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError>;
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
        BatchEvaluator {}
        #[async_trait]
        impl EvaluatorPort for BatchEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
            async fn realize_closures<'a>(&self, flake_path: &Path, requests: &[ClosureRequest], builder: Option<&'a BuilderHost>, verbose: bool) -> Result<Vec<TargetResult<RealizedClosure>>, NodError>;
        }
    }

    /// Context with the evaluator and both deployer slots bound to mocks.
    fn ctx_with(
        eval: MockFakeEvaluator,
        local: MockFakeDeployer,
        remote: MockFakeDeployer,
    ) -> Arc<AppContext> {
        Arc::new(AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(remote),
        ))
    }

    fn ctx_with_batch(
        eval: MockBatchEvaluator,
        local: MockFakeDeployer,
        remote: MockFakeDeployer,
    ) -> Arc<AppContext> {
        Arc::new(AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(remote),
        ))
    }

    fn realized(name: &str, path: &str) -> RealizedClosure {
        RealizedClosure {
            target: name.to_string(),
            path: PathBuf::from(path),
            provenance: None,
        }
    }

    fn realized_batch(
        requests: &[ClosureRequest],
        path: &str,
    ) -> Vec<TargetResult<RealizedClosure>> {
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

    fn declared(name: &str, out: &str) -> nod_domain::closure::DeclaredClosure {
        nod_domain::closure::DeclaredClosure {
            target: name.to_string(),
            drv_path: PathBuf::from(format!("/nix/store/{name}.drv")),
            out_path: PathBuf::from(out),
        }
    }

    fn options_with(action: DeploymentAction) -> DeploymentOptions {
        let mut options = DeploymentOptions::default_policy();
        options.action = action;
        options.concurrency = 1;
        options.fail_fast = false;
        options.auto_rollback = false;
        options
    }

    #[tokio::test]
    async fn test_action_runs_switch_to_configuration_test() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-test")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .withf(|_, _, action, _| action == "test")
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Test),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Completed);
        assert!(summary.outcomes[0].ok);
        assert!(!summary.aborted);
    }

    #[tokio::test]
    async fn boot_action_runs_switch_to_configuration_boot() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-boot")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .withf(|_, _, action, _| action == "boot")
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Boot),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Completed);
        assert!(summary.outcomes[0].ok);
    }

    #[tokio::test]
    async fn build_action_builds_without_transferring() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-build")));

        // The build action must never reach a deployer (no transfer, no
        // activation, no rollback).
        let mut local = MockFakeDeployer::new();
        local.expect_deploy_and_activate().times(0);
        local.expect_rollback().times(0);

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Prepared);
        assert!(summary.outcomes[0].ok);
    }

    #[tokio::test]
    async fn build_action_creates_the_out_link_when_requested() {
        let dir = tempfile::tempdir().unwrap();
        let closure = dir.path().join("closure");
        std::fs::write(&closure, b"toplevel").unwrap();
        let link = dir.path().join("result");

        let mut eval = MockFakeEvaluator::new();
        let closure_c = closure.clone();
        eval.expect_build_toplevel()
            .times(1)
            .returning(move |_, _, _, _, _| Ok(closure_c.clone()));

        let local = MockFakeDeployer::new();
        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Build);
        options.out_link = Some(link.clone());

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert!(summary.outcomes[0].ok);
        assert!(link.exists(), "out-link symlink must be created");
    }

    #[tokio::test]
    async fn build_failure_marks_the_host_failed() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Err(NodError::build_failure("jello", "eval failed")));

        let local = MockFakeDeployer::new();
        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
        assert!(!summary.outcomes[0].ok);
        assert!(
            summary.outcomes[0].failure.is_some(),
            "build failure must carry diagnostics",
        );
        assert!(summary.outcomes[0]
            .failure
            .as_deref()
            .unwrap_or("")
            .contains("eval failed"),);
    }

    #[tokio::test]
    async fn build_with_explicit_builder_forwards_builder_to_evaluator() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(1)
            .withf(|_, _, builder, _| {
                builder
                    .map(|builder| builder.name == "buildy")
                    .unwrap_or(false)
            })
            .returning(|_, requests, _, _| {
                Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Ok(realized(&request.target, "/nix/store/aaa-remote")),
                    })
                    .collect())
            });

        let local = MockFakeDeployer::new();
        let ctx = ctx_with_batch(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let builder = BuilderHost {
            name: "buildy".to_string(),
            node_id: None,
            peer_endpoint: Some("nod-iroh:v1:ticket".to_string()),
        };

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
            .execute_targets(
                vec![DeploymentTarget::new(
                    host,
                    None,
                    BuildPlacement::Remote(builder),
                )],
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Prepared);
        assert!(summary.outcomes[0].ok);
    }

    #[tokio::test]
    async fn several_local_targets_are_realized_in_one_batch() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(1)
            .withf(|_, requests, builder, _| builder.is_none() && requests.len() == 3)
            .returning(|_, requests, _, _| Ok(realized_batch(requests, "/nix/store/batch")));
        eval.expect_build_toplevel().times(0);

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let hosts = vec![
            HostEntity::new("a", "a", true),
            HostEntity::new("b", "b", true),
            HostEntity::new("c", "c", true),
        ];

        let summary = DeployFleetUseCase::new(ctx)
            .execute(
                hosts,
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 3);
        assert!(summary.outcomes.iter().all(|outcome| outcome.ok));
    }

    #[tokio::test]
    async fn a_declared_closure_is_realized_without_evaluating_it_again() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| {
                requests.len() == 1
                    && requests[0].declared.as_ref().is_some_and(|declared| {
                        declared.out_path == Path::new("/nix/store/declared")
                    })
            })
            .returning(|_, requests, _, _| {
                Ok(requests
                    .iter()
                    .map(|request| {
                        let path = request
                            .declared
                            .as_ref()
                            .map(|declared| declared.out_path.clone())
                            .unwrap_or_else(|| PathBuf::from("/nix/store/realized"));
                        TargetResult {
                            target: request.target.clone(),
                            result: Ok(RealizedClosure::local(request.target.clone(), path)),
                        }
                    })
                    .collect())
            });
        eval.expect_build_toplevel().times(0);

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .withf(|_, closure, _, _| closure == Path::new("/nix/store/declared"))
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = ctx_with_batch(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let summary = DeployFleetUseCase::new(ctx)
            .execute_targets(
                vec![DeploymentTarget::new(
                    host,
                    Some(declared("jello", "/nix/store/declared")),
                    BuildPlacement::Local,
                )],
                options_with(DeploymentAction::Switch),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes[0].state, DeploymentState::Completed);
    }

    #[tokio::test]
    async fn two_builders_are_realized_in_two_calls() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(2)
            .returning(|_, requests, _, _| Ok(realized_batch(requests, "/nix/store/remote")));
        eval.expect_build_toplevel().times(0);

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let first = BuilderHost {
            name: "builder-a".to_string(),
            node_id: None,
            peer_endpoint: Some("builder-a-peer".to_string()),
        };
        let second = BuilderHost {
            name: "builder-b".to_string(),
            node_id: None,
            peer_endpoint: Some("builder-b-peer".to_string()),
        };
        let targets = vec![
            DeploymentTarget::new(
                HostEntity::new("a", "a", true),
                None,
                BuildPlacement::Remote(first.clone()),
            ),
            DeploymentTarget::new(
                HostEntity::new("b", "b", true),
                None,
                BuildPlacement::Remote(second),
            ),
            DeploymentTarget::new(
                HostEntity::new("c", "c", true),
                None,
                BuildPlacement::Remote(first),
            ),
        ];

        let summary = DeployFleetUseCase::new(ctx)
            .execute_targets(
                targets,
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 3);
        assert!(summary.outcomes.iter().all(|outcome| outcome.ok));
    }

    #[tokio::test]
    async fn failed_builder_candidate_retries_only_failed_targets_on_next_candidate() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(2)
            .returning(|_, requests, builder, _| {
                let name = builder
                    .map(|builder| builder.name.as_str())
                    .unwrap_or("local");
                if name == "builder-a" {
                    Ok(requests
                        .iter()
                        .map(|request| TargetResult {
                            target: request.target.clone(),
                            result: if request.target == "a" {
                                Err(NodError::build_failure("a", "builder-a offline"))
                            } else {
                                Ok(realized(&request.target, "/nix/store/from-a"))
                            },
                        })
                        .collect())
                } else {
                    assert_eq!(requests.len(), 1, "only the failed target is retried");
                    assert_eq!(requests[0].target, "a");
                    Ok(realized_batch(requests, "/nix/store/from-b"))
                }
            });
        eval.expect_build_toplevel().times(0);

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let first = GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::PoolHost,
            host: Some("builder-a".into()),
            node_id: None,
            peer_endpoint: Some("a-peer".into()),
            local: false,
            selector: Some("tag:builder".into()),
        };
        let second = GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::PoolHost,
            host: Some("builder-b".into()),
            node_id: None,
            peer_endpoint: Some("b-peer".into()),
            local: false,
            selector: Some("tag:builder".into()),
        };
        let targets = vec![
            DeploymentTarget::new(
                HostEntity::new("a", "a", true),
                None,
                BuildPlacement::Remote(BuilderHost {
                    name: "builder-a".into(),
                    node_id: None,
                    peer_endpoint: Some("a-peer".into()),
                }),
            )
            .with_candidates(vec![first.clone(), second.clone()]),
            DeploymentTarget::new(
                HostEntity::new("b", "b", true),
                None,
                BuildPlacement::Remote(BuilderHost {
                    name: "builder-a".into(),
                    node_id: None,
                    peer_endpoint: Some("a-peer".into()),
                }),
            )
            .with_candidates(vec![first, second]),
        ];

        let summary = DeployFleetUseCase::new(ctx)
            .execute_targets(
                targets,
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();
        assert_eq!(summary.outcomes.len(), 2);
        assert!(
            summary.outcomes.iter().all(|outcome| outcome.ok),
            "{summary:?}"
        );
    }

    #[tokio::test]
    async fn a_bad_builder_placement_fails_only_that_target() {
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(1)
            .withf(|_, requests, _, _| requests.len() == 1 && requests[0].target == "healthy")
            .returning(|_, requests, _, _| Ok(realized_batch(requests, "/nix/store/local")));
        eval.expect_build_toplevel().times(0);

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let targets = vec![
            DeploymentTarget::new(
                HostEntity::new("broken", "broken", true),
                None,
                BuildPlacement::Failed(NodError::config("unknown builder 'missing'")),
            ),
            DeploymentTarget::new(
                HostEntity::new("healthy", "healthy", true),
                None,
                BuildPlacement::Local,
            ),
        ];

        let summary = DeployFleetUseCase::new(ctx)
            .execute_targets(
                targets,
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        let broken = summary
            .outcomes
            .iter()
            .find(|outcome| outcome.host_name == "broken")
            .unwrap();
        assert_eq!(broken.state, DeploymentState::Failed);
        assert!(broken
            .failure
            .as_deref()
            .is_some_and(|failure| failure.contains("unknown builder")));
        let healthy = summary
            .outcomes
            .iter()
            .find(|outcome| outcome.host_name == "healthy")
            .unwrap();
        assert_eq!(healthy.state, DeploymentState::Prepared);
        assert!(healthy.ok);
    }

    #[tokio::test]
    async fn a_failed_build_does_not_roll_back_an_untouched_host() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Err(NodError::build_failure("jello", "eval failed")));

        let mut local = MockFakeDeployer::new();
        local.expect_deploy_and_activate().times(0);
        local.expect_rollback().times(0);

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Switch);
        options.auto_rollback = true;

        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
        assert!(!summary.outcomes[0].ok);
        assert!(summary.outcomes[0]
            .failure
            .as_deref()
            .is_some_and(|failure| failure.contains("eval failed")));
    }

    #[tokio::test]
    async fn fail_fast_aborts_before_activation_when_a_build_fails() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(2)
            .returning(|_, host_name, _, _, _| {
                if host_name == "broken" {
                    Err(NodError::build_failure("broken", "eval failed"))
                } else {
                    Ok(PathBuf::from("/nix/store/healthy"))
                }
            });

        let mut local = MockFakeDeployer::new();
        local.expect_deploy_and_activate().times(0);
        local.expect_rollback().times(0);

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let hosts = vec![
            HostEntity::new("broken", "broken", true),
            HostEntity::new("healthy", "healthy", true),
        ];
        let mut options = options_with(DeploymentAction::Switch);
        options.fail_fast = true;

        let summary = DeployFleetUseCase::new(ctx)
            .execute(hosts, options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert!(summary.aborted);
        assert_eq!(summary.outcomes.len(), 2);
        assert!(summary
            .outcomes
            .iter()
            .any(|outcome| outcome.state == DeploymentState::Failed));
        assert!(summary
            .outcomes
            .iter()
            .any(|outcome| outcome.state == DeploymentState::Prepared && !outcome.ok));
    }

    #[tokio::test]
    async fn deployer_reporting_unverified_keeps_health_verified_none() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-nocheck")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::unverified("probe failed")));

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Switch),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.state, DeploymentState::Completed);
        assert!(outcome.ok);
        assert_eq!(outcome.health_verified, None);
        assert!(matches!(
            outcome.health_verdict,
            Some(nod_domain::health::HealthVerdict::Unverified { .. })
        ));
    }

    #[tokio::test]
    async fn busy_deployer_fails_fast_without_rolling_back() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-busy")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| {
                Err(NodError::busy(
                    "host jello is being deployed by another process",
                ))
            });
        local.expect_rollback().times(0);

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Switch);
        options.auto_rollback = true;
        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.state, DeploymentState::Failed);
        assert!(!outcome.ok);
        assert!(matches!(outcome.error, Some(NodError::Busy { .. })));
        assert!(outcome
            .failure
            .as_deref()
            .unwrap_or("")
            .contains("being deployed"));
    }

    #[tokio::test]
    async fn deployer_reporting_degraded_fails_the_host() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-healthfail")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| {
                Ok(DeploymentReport {
                    health: nod_domain::health::HealthVerdict::Degraded {
                        problems: vec!["crowdsec.service".to_string()],
                    },
                })
            });

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        // auto_rollback is false, so VerifyFail lands in `Failed`.
        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Switch),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.state, DeploymentState::Failed);
        assert!(!outcome.ok);
        assert_eq!(outcome.health_verified, Some(false));
        assert!(matches!(
            outcome.health_verdict,
            Some(nod_domain::health::HealthVerdict::Degraded { .. })
        ));
    }

    #[tokio::test]
    async fn deployer_reporting_healthy_marks_health_verified_true() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-healthpass")));

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);

        let summary = use_case
            .execute(
                vec![host],
                options_with(DeploymentAction::Switch),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        let outcome = &summary.outcomes[0];
        assert_eq!(outcome.state, DeploymentState::Completed);
        assert!(outcome.ok);
        assert_eq!(outcome.health_verified, Some(true));
        assert_eq!(
            outcome.health_verdict,
            Some(nod_domain::health::HealthVerdict::Healthy)
        );
    }

    #[tokio::test]
    async fn cyclic_dependency_in_hosts_fails_early_without_deploying() {
        let eval = MockFakeEvaluator::new();
        let local = MockFakeDeployer::new();
        let remote = MockFakeDeployer::new();
        let ctx = ctx_with(eval, local, remote);
        let mut host_a = HostEntity::new("host-a", "host-a", true);
        let mut host_b = HostEntity::new("host-b", "host-b", true);
        host_a.nod_config.depends_on = vec!["host-b".to_string()];
        host_b.nod_config.depends_on = vec!["host-a".to_string()];

        let use_case = DeployFleetUseCase::new(ctx);
        let result = use_case
            .execute(
                vec![host_a, host_b],
                options_with(DeploymentAction::Switch),
                Path::new("/tmp/flake"),
            )
            .await;

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), NodError::Config { .. }));
    }

    struct RecordingSink {
        events: std::sync::Mutex<Vec<Event>>,
    }

    impl nod_domain::ports::events::EventSink for RecordingSink {
        fn emit(&self, event: Event) {
            self.events.lock().unwrap().push(event);
        }
    }

    fn event_types(sink: &RecordingSink) -> Vec<String> {
        sink.events
            .lock()
            .unwrap()
            .iter()
            .map(|event| event.kind().to_string())
            .collect()
    }

    fn host_states(sink: &RecordingSink, host: &str) -> Vec<DeploymentState> {
        sink.events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                Event::HostStateChanged {
                    host: changed,
                    state,
                    ..
                } if changed == host => Some(state.clone()),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn deployment_events_are_ordered_and_use_the_run_id() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-switch")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(eval),
                Arc::new(local),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_event_sink(sink.clone()),
        );
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Switch);
        options.run_id = Some(RunId("run-fixed".to_string()));
        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();
        assert_eq!(summary.run_id.as_str(), "run-fixed");

        assert_eq!(
            event_types(&sink),
            vec![
                "deployment_started",
                "host_state_changed",
                "host_state_changed",
                "host_state_changed",
                "host_state_changed",
                "host_state_changed",
                "host_state_changed",
                "host_state_changed",
                "deployment_finished",
            ]
        );
        assert_eq!(
            host_states(&sink, "jello"),
            vec![
                DeploymentState::Prepared,
                DeploymentState::Evaluating,
                DeploymentState::Building,
                DeploymentState::Transferring,
                DeploymentState::Switching,
                DeploymentState::Verifying,
                DeploymentState::Completed,
            ]
        );
        let events = sink.events.lock().unwrap();
        match &events[0] {
            Event::DeploymentStarted {
                run_id,
                action,
                dry_run,
                hosts,
            } => {
                assert_eq!(run_id.as_str(), "run-fixed");
                assert_eq!(*action, DeploymentAction::Switch);
                assert!(!dry_run);
                assert_eq!(hosts, &vec!["jello".to_string()]);
            }
            other => panic!("unexpected first event: {other:?}"),
        }
        match events.last().unwrap() {
            Event::DeploymentFinished {
                run_id,
                aborted,
                outcomes,
                ..
            } => {
                assert_eq!(run_id.as_str(), "run-fixed");
                assert!(!aborted);
                assert_eq!(outcomes.len(), 1);
                assert_eq!(outcomes[0].host, "jello");
                assert_eq!(outcomes[0].state, DeploymentState::Completed);
                assert!(outcomes[0].ok);
            }
            other => panic!("unexpected last event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn deployment_failure_emits_rollback_and_failed_transitions() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-fail")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Err(NodError::deployment("activation failed")));

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(eval),
                Arc::new(local),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_event_sink(sink.clone()),
        );
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Switch);
        options.auto_rollback = false;
        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();
        assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
        assert_eq!(
            host_states(&sink, "jello"),
            vec![
                DeploymentState::Prepared,
                DeploymentState::Evaluating,
                DeploymentState::Building,
                DeploymentState::Transferring,
                DeploymentState::Switching,
                DeploymentState::RollbackTriggered,
                DeploymentState::Failed,
            ]
        );
        let events = sink.events.lock().unwrap();
        match events.last().unwrap() {
            Event::DeploymentFinished { outcomes, .. } => {
                assert_eq!(outcomes[0].state, DeploymentState::Failed);
                assert!(!outcomes[0].ok);
            }
            other => panic!("unexpected last event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn dry_run_emits_started_host_and_finished_events() {
        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(MockFakeEvaluator::new()),
                Arc::new(MockFakeDeployer::new()),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_event_sink(sink.clone()),
        );
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Switch);
        options.dry_run = true;
        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();
        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(
            event_types(&sink),
            vec![
                "deployment_started",
                "host_state_changed",
                "deployment_finished"
            ]
        );
        let events = sink.events.lock().unwrap();
        match &events[0] {
            Event::DeploymentStarted { dry_run, .. } => assert!(dry_run),
            other => panic!("unexpected first event: {other:?}"),
        }
    }

    fn canary_options() -> DeploymentOptions {
        let mut options = options_with(DeploymentAction::Switch);
        options.strategy = RolloutStrategy::Canary;
        options
    }

    #[tokio::test]
    async fn canary_gate_passes_and_emits_event_between_waves() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(2)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-canary")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(2)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        local.expect_observe_health().times(0);

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(eval),
                Arc::new(local),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_event_sink(sink.clone()),
        );
        let hosts = vec![
            HostEntity::new("canary", "canary-host", true),
            HostEntity::new("rest", "rest-host", true),
        ];
        let mut options = canary_options();
        options.require_canary_healthy = true;
        let summary = DeployFleetUseCase::new(ctx)
            .execute(hosts, options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 2);
        assert!(summary.outcomes.iter().all(|outcome| outcome.ok));
        assert!(!summary.aborted);
        assert!(summary.abort_reason.is_none());

        let events = sink.events.lock().unwrap();
        let gate_index = events
            .iter()
            .position(|event| matches!(event, Event::GateEvaluated { .. }))
            .expect("canary gate event emitted");
        match &events[gate_index] {
            Event::GateEvaluated {
                run_id,
                gate,
                passed,
                detail,
            } => {
                assert_eq!(run_id, &summary.run_id);
                assert_eq!(gate, "canary");
                assert!(*passed);
                assert!(detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains("canary")));
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let canary_done = events
            .iter()
            .rposition(|event| {
                matches!(
                    event,
                    Event::HostStateChanged { host, state, .. }
                        if host == "canary" && *state == DeploymentState::Completed
                )
            })
            .unwrap();
        let rest_start = events
            .iter()
            .position(|event| {
                matches!(
                    event,
                    Event::HostStateChanged { host, .. } if host == "rest"
                )
            })
            .unwrap();
        assert!(canary_done < gate_index);
        assert!(gate_index < rest_start);
    }

    #[tokio::test(start_paused = true)]
    async fn canary_gate_holds_then_reobserves_health_before_promoting() {
        let order = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(2)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-hold")));
        let deploy_order = order.clone();
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(2)
            .returning(move |_, _, _, _| {
                deploy_order.lock().unwrap().push("deploy");
                Ok(DeploymentReport::healthy())
            });
        let observe_order = order.clone();
        local.expect_observe_health().times(1).returning(move |_| {
            observe_order.lock().unwrap().push("observe");
            Ok(HealthVerdict::Healthy)
        });

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let hosts = vec![
            HostEntity::new("canary", "canary-host", true),
            HostEntity::new("rest", "rest-host", true),
        ];
        let mut options = canary_options();
        options.canary_hold_secs = 5;
        options.require_canary_healthy = true;

        let started = tokio::time::Instant::now();
        let summary = DeployFleetUseCase::new(ctx)
            .execute(hosts, options, Path::new("/tmp/flake"))
            .await
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_secs(5),
            "the canary hold must elapse before promotion"
        );
        assert_eq!(summary.outcomes.len(), 2);
        assert!(!summary.aborted);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["deploy", "observe", "deploy"],
            "the canary is re-observed after the hold and before the next wave"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn canary_gate_failure_aborts_promotion_without_rolling_back_canary() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(3)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-gate-fail")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));
        local.expect_rollback().times(0);
        local.expect_observe_health().times(1).returning(|_| {
            Ok(HealthVerdict::DegradedPreExisting {
                problems: vec!["old.service".to_string()],
            })
        });

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let ctx = Arc::new(
            AppContext::new(
                Arc::new(eval),
                Arc::new(local),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_event_sink(sink.clone()),
        );
        let mut base = HostEntity::new("base", "base-host", true);
        base.nod_config.depends_on = Vec::new();
        let mut api = HostEntity::new("api", "api-host", true);
        api.nod_config.depends_on = vec!["base".to_string()];
        let mut edge = HostEntity::new("edge", "edge-host", true);
        edge.nod_config.depends_on = vec!["api".to_string()];
        let mut options = canary_options();
        options.canary_hold_secs = 2;
        options.require_canary_healthy = true;
        options.auto_rollback = true;

        let summary = DeployFleetUseCase::new(ctx)
            .execute(vec![base, api, edge], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert!(summary.aborted);
        let reason = summary.abort_reason.as_deref().unwrap();
        assert!(reason.starts_with("canary gate failed:"), "{reason}");
        assert!(reason.contains("pre-existing"), "{reason}");
        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].host_name, "base");
        assert_eq!(summary.outcomes[0].state, DeploymentState::Completed);
        assert!(summary.outcomes[0].ok);
        assert!(!summary.outcomes[0].rolled_back);

        let events = sink.events.lock().unwrap();
        let gate = events
            .iter()
            .find_map(|event| match event {
                Event::GateEvaluated {
                    run_id,
                    gate,
                    passed,
                    detail,
                } => Some((run_id, gate, passed, detail)),
                _ => None,
            })
            .expect("gate_evaluated emitted");
        assert_eq!(gate.0, &summary.run_id);
        assert_eq!(gate.1, "canary");
        assert!(!gate.2);
        assert!(gate
            .3
            .as_deref()
            .is_some_and(|detail| detail.contains("pre-existing")));
        assert!(events
            .iter()
            .any(|event| matches!(event, Event::DeploymentFinished { aborted: true, .. })));
        assert!(!events.iter().any(|event| matches!(
            event,
            Event::HostStateChanged { host, .. } if host == "api" || host == "edge"
        )));
    }

    #[tokio::test]
    async fn canary_gate_checks_initial_verdict_when_no_hold_is_configured() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(2)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-unverified")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _| Ok(DeploymentReport::unverified("probe disabled")));
        local.expect_observe_health().times(0);

        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let hosts = vec![
            HostEntity::new("canary", "canary-host", true),
            HostEntity::new("rest", "rest-host", true),
        ];
        let mut options = canary_options();
        options.require_canary_healthy = true;
        let summary = DeployFleetUseCase::new(ctx)
            .execute(hosts, options, Path::new("/tmp/flake"))
            .await
            .unwrap();
        assert!(summary.aborted);
        assert!(summary
            .abort_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("unverified")));
        assert_eq!(summary.outcomes.len(), 1);
        assert!(summary.outcomes[0].ok);
    }

    struct ParallelBatchEvaluator {
        active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        maximum: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl EvaluatorPort for ParallelBatchEvaluator {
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
            Err(NodError::internal("build_toplevel must not be called"))
        }
        async fn realize_closures<'a>(
            &self,
            _: &Path,
            requests: &[ClosureRequest],
            _: Option<&'a BuilderHost>,
            _: bool,
        ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
            use std::sync::atomic::Ordering;
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.maximum.fetch_max(current, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(requests
                .iter()
                .map(|request| TargetResult {
                    target: request.target.clone(),
                    result: Ok(realized(&request.target, "/nix/store/pooled")),
                })
                .collect())
        }
    }

    fn remote_pool_target(index: usize) -> DeploymentTarget {
        let builder = format!("builder-{index}");
        let peer = format!("{builder}-peer");
        let candidate = GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::PoolHost,
            host: Some(builder.clone()),
            node_id: None,
            peer_endpoint: Some(peer.clone()),
            local: false,
            selector: Some("tag:builder".into()),
        };
        DeploymentTarget::new(
            HostEntity::new(format!("target-{index}"), "peer", true),
            None,
            BuildPlacement::Remote(BuilderHost {
                name: builder,
                node_id: None,
                peer_endpoint: Some(peer),
            }),
        )
        .with_candidates(vec![candidate])
    }

    #[tokio::test]
    async fn build_max_parallel_bounds_concurrent_builder_groups() {
        let active = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let maximum = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let evaluator = ParallelBatchEvaluator {
            active: active.clone(),
            maximum: maximum.clone(),
        };
        let ctx = Arc::new(AppContext::new(
            Arc::new(evaluator),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        ));
        let mut options = options_with(DeploymentAction::Build);
        options.build_max_parallel = 2;
        let targets: Vec<DeploymentTarget> = (0..4).map(remote_pool_target).collect();
        let summary = DeployFleetUseCase::new(ctx)
            .execute_targets(targets, options, Path::new("/flake"))
            .await
            .unwrap();
        assert_eq!(summary.outcomes.len(), 4);
        assert!(
            summary.outcomes.iter().all(|outcome| outcome.ok),
            "{summary:?}"
        );
        let max = maximum.load(std::sync::atomic::Ordering::SeqCst);
        assert!(max > 1, "builder groups should overlap: {max}");
        assert!(max <= 2, "build_max_parallel must bound groups: {max}");
        assert_eq!(active.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    mod pull_tests_extra {
        use super::*;
        use std::collections::BTreeMap;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex as StdMutex;

        use crate::execution::ExecutionRouter;
        use crate::rollout::RolloutRecorder;
        use nod_domain::capability::NodeDescriptor;
        use nod_domain::control::ScopeSummary;
        use nod_domain::event::Event;
        use nod_domain::host::NodePeer;
        use nod_domain::identity::{NodeId, NodeKeypair};
        use nod_domain::node_config::{
            AuthorityConfig, AuthorityKind, GitOpsConfig, GitOpsPullConfig, NodeConfig,
        };
        use nod_domain::permit::{
            GitOpsPermit, GitOpsPermitAck, PullPermitExecutionRecord, PullPermitExecutionStatus,
            PullPermitPendingSummary, PullPermitStatus,
        };
        use nod_domain::ports::capability_executor::{
            CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest,
            CapabilityResult, RemoteNodePort,
        };
        use nod_domain::ports::events::EventSink;
        use nod_domain::ports::gitops_rollout::GitOpsRolloutStatePort;
        use nod_domain::rollout::{
            GitOpsHostRollout, GitOpsHostRolloutState, GitOpsRolloutPhase, GitOpsRolloutState,
        };

        #[derive(Default)]
        struct MemoryRolloutStore {
            state: StdMutex<Option<GitOpsRolloutState>>,
        }

        #[async_trait]
        impl GitOpsRolloutStatePort for MemoryRolloutStore {
            async fn load(&self) -> Result<Option<GitOpsRolloutState>, NodError> {
                Ok(self.state.lock().unwrap().clone())
            }
            async fn save(&self, state: &GitOpsRolloutState) -> Result<(), NodError> {
                *self.state.lock().unwrap() = Some(state.clone());
                Ok(())
            }
            async fn reset(&self) -> Result<(), NodError> {
                *self.state.lock().unwrap() = None;
                Ok(())
            }
        }

        struct RecordingSink {
            events: StdMutex<Vec<Event>>,
        }

        impl EventSink for RecordingSink {
            fn emit(&self, event: Event) {
                self.events.lock().unwrap().push(event);
            }
        }

        struct DummyLocalExecutor;

        #[async_trait]
        impl CapabilityExecutorPort for DummyLocalExecutor {
            async fn execute_capability(
                &self,
                _request: CapabilityRequest,
                _progress: Option<CapabilityProgressCallback>,
            ) -> Result<CapabilityResult, NodError> {
                Err(NodError::internal("local executor is not expected"))
            }
            fn descriptor(&self) -> NodeDescriptor {
                NodeDescriptor {
                    node_id: "e".repeat(64),
                    ..Default::default()
                }
            }
        }

        struct PullBuildEvaluator {
            expected: PathBuf,
            builder_node: String,
            calls: Arc<AtomicUsize>,
        }

        #[async_trait]
        impl EvaluatorPort for PullBuildEvaluator {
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
                Err(NodError::internal("build_toplevel must not be called"))
            }
            async fn realize_closures<'a>(
                &self,
                _: &Path,
                requests: &[ClosureRequest],
                _: Option<&'a BuilderHost>,
                _: bool,
            ) -> Result<Vec<TargetResult<RealizedClosure>>, NodError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Ok(RealizedClosure {
                            target: request.target.clone(),
                            path: self.expected.clone(),
                            provenance: Some(nod_domain::closure::ClosureProvenance {
                                builder: "builder-a".into(),
                                builder_node_id: Some(self.builder_node.clone()),
                                store_closure: Some(nod_domain::store_path::StoreClosureRef {
                                    root: self.expected.display().to_string(),
                                    closure_digest: nod_domain::artifact::ArtifactHash::parse_hex(
                                        &"a".repeat(64),
                                    )
                                    .unwrap(),
                                    source_node_id: nod_domain::identity::NodeId::parse_hex(
                                        &self.builder_node,
                                    )
                                    .unwrap(),
                                    source_ticket: Some("nod-iroh:v1:builder".into()),
                                }),
                            }),
                        }),
                    })
                    .collect())
            }
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum PullBehavior {
            Success,
            Pending,
            PreActivationFailure,
            ActivationFailureThenRollback,
            DuplicateAckThenSuccess,
        }

        struct ScriptedRemote {
            behavior: StdMutex<PullBehavior>,
            permits: StdMutex<Vec<GitOpsPermit>>,
            send_error: StdMutex<Option<NodError>>,
            status_polls: AtomicUsize,
            health_polls: AtomicUsize,
        }

        impl ScriptedRemote {
            fn new(behavior: PullBehavior) -> Arc<Self> {
                Arc::new(Self {
                    behavior: StdMutex::new(behavior),
                    permits: StdMutex::new(Vec::new()),
                    send_error: StdMutex::new(None),
                    status_polls: AtomicUsize::new(0),
                    health_polls: AtomicUsize::new(0),
                })
            }

            fn permits(&self) -> Vec<GitOpsPermit> {
                self.permits.lock().unwrap().clone()
            }

            fn latest_permit(&self) -> Option<GitOpsPermit> {
                self.permits.lock().unwrap().last().cloned()
            }

            fn record_result(
                permit: &GitOpsPermit,
                status: PullPermitExecutionStatus,
                stage: &str,
                detail: Option<String>,
                health: Option<HealthVerdict>,
            ) -> PullPermitExecutionRecord {
                PullPermitExecutionRecord {
                    permit_id: permit.permit_id.clone(),
                    sequence: permit.sequence,
                    action: permit.action,
                    authority_epoch: permit.authority_epoch,
                    plan_hash: permit.plan_hash.clone(),
                    target_host: permit.target_host.clone(),
                    expected_closure: permit.expected_closure.clone(),
                    status,
                    stage: stage.into(),
                    detail,
                    health,
                    findings: Vec::new(),
                    local_rollback: None,
                    finished_at: nod_domain::time::now(),
                    duration_ms: Some(1),
                }
            }

            fn pull_status(&self) -> PullPermitStatus {
                let behavior = *self.behavior.lock().unwrap();
                let Some(permit) = self.latest_permit() else {
                    return PullPermitStatus {
                        enabled: true,
                        target_host: Some("target-a".into()),
                        ..Default::default()
                    };
                };
                let pending = vec![PullPermitPendingSummary {
                    permit_id: permit.permit_id.clone(),
                    sequence: permit.sequence,
                    action: permit.action,
                    plan_hash: permit.plan_hash.clone(),
                    target_host: permit.target_host.clone(),
                    expected_closure: permit.expected_closure.clone(),
                    authority_epoch: permit.authority_epoch,
                    issued_at: permit.issued_at,
                    expires_at: permit.expires_at,
                }];
                match behavior {
                    PullBehavior::Pending => PullPermitStatus {
                        enabled: true,
                        target_host: Some("target-a".into()),
                        authority_epoch: permit.authority_epoch,
                        last_sequence: permit.sequence,
                        pending,
                        latest_result: None,
                        executed_count: 0,
                        local_rollback: Default::default(),
                        boot_assessment: Default::default(),
                        updated_at: None,
                    },
                    PullBehavior::Success | PullBehavior::DuplicateAckThenSuccess => {
                        PullPermitStatus {
                            enabled: true,
                            target_host: Some("target-a".into()),
                            authority_epoch: permit.authority_epoch,
                            last_sequence: permit.sequence,
                            pending: Vec::new(),
                            latest_result: Some(Self::record_result(
                                &permit,
                                PullPermitExecutionStatus::Succeeded,
                                "completed",
                                None,
                                Some(HealthVerdict::Healthy),
                            )),
                            executed_count: 1,
                            local_rollback: Default::default(),
                            boot_assessment: Default::default(),
                            updated_at: None,
                        }
                    }
                    PullBehavior::PreActivationFailure => PullPermitStatus {
                        enabled: true,
                        target_host: Some("target-a".into()),
                        authority_epoch: permit.authority_epoch,
                        last_sequence: permit.sequence,
                        pending: Vec::new(),
                        latest_result: Some(Self::record_result(
                            &permit,
                            PullPermitExecutionStatus::Failed,
                            "policy",
                            Some("policy.denied: local policy refused".into()),
                            None,
                        )),
                        executed_count: 1,
                        local_rollback: Default::default(),
                        boot_assessment: Default::default(),
                        updated_at: None,
                    },
                    PullBehavior::ActivationFailureThenRollback => {
                        if permit.action == GitOpsPullAction::Rollback {
                            PullPermitStatus {
                                enabled: true,
                                target_host: Some("target-a".into()),
                                authority_epoch: permit.authority_epoch,
                                last_sequence: permit.sequence,
                                pending: Vec::new(),
                                latest_result: Some(Self::record_result(
                                    &permit,
                                    PullPermitExecutionStatus::Succeeded,
                                    "completed",
                                    None,
                                    Some(HealthVerdict::Healthy),
                                )),
                                executed_count: 1,
                                local_rollback: Default::default(),
                                boot_assessment: Default::default(),
                                updated_at: None,
                            }
                        } else {
                            let mut result = Self::record_result(
                                &permit,
                                PullPermitExecutionStatus::Failed,
                                "activation",
                                Some("deployment: activation failed".into()),
                                None,
                            );
                            result.local_rollback =
                                Some(nod_domain::local_rollback::LocalRollbackOutcome {
                                    permit_id: permit.permit_id.clone(),
                                    status:
                                        nod_domain::local_rollback::LocalRollbackStatus::Succeeded,
                                    previous_closure: Some(format!(
                                        "/nix/store/{}-previous",
                                        "1".repeat(32)
                                    )),
                                    reason_code: None,
                                    detail: None,
                                    finished_at: nod_domain::time::now(),
                                });
                            PullPermitStatus {
                                enabled: true,
                                target_host: Some("target-a".into()),
                                authority_epoch: permit.authority_epoch,
                                last_sequence: permit.sequence,
                                pending: Vec::new(),
                                latest_result: Some(result),
                                executed_count: 1,
                                local_rollback: Default::default(),
                                boot_assessment: Default::default(),
                                updated_at: None,
                            }
                        }
                    }
                }
            }
        }

        #[async_trait]
        impl RemoteNodePort for ScriptedRemote {
            async fn execute_capability(
                &self,
                _peer: &NodePeer,
                request: CapabilityRequest,
                _progress: Option<CapabilityProgressCallback>,
            ) -> Result<CapabilityResult, NodError> {
                let result = match request.capability.as_str() {
                    builtin::EXEC_STATUS => {
                        let kind = request
                            .arguments
                            .get("kind")
                            .and_then(serde_json::Value::as_str);
                        match kind {
                            Some("gitops_pull") => {
                                self.status_polls.fetch_add(1, Ordering::SeqCst);
                                json!({ "host": "target-a", "pull": self.pull_status() })
                            }
                            Some("current_closure") => {
                                let closure = self.latest_permit().and_then(|permit| {
                                    (permit.action == GitOpsPullAction::Switch
                                        && *self.behavior.lock().unwrap()
                                            != PullBehavior::ActivationFailureThenRollback
                                        && *self.behavior.lock().unwrap() != PullBehavior::Pending)
                                        .then_some(permit.expected_closure)
                                });
                                json!({ "host": "target-a", "current_closure": closure })
                            }
                            _ => json!({ "host": "target-a" }),
                        }
                    }
                    builtin::EXEC_HEALTH => {
                        self.health_polls.fetch_add(1, Ordering::SeqCst);
                        json!({ "host": "target-a", "health": HealthVerdict::Healthy })
                    }
                    builtin::STORE_SERVE | builtin::STORE_PULL => {
                        return Err(NodError::capability(
                            "capability.unavailable",
                            "the target does not serve or pull during coordinator tests",
                        ))
                    }
                    other => {
                        return Err(NodError::capability(
                            "capability.unavailable",
                            format!("unexpected capability {other}"),
                        ))
                    }
                };
                Ok(CapabilityResult {
                    result,
                    duration_ms: Some(1),
                })
            }

            async fn descriptor(&self, _peer: &NodePeer) -> Result<NodeDescriptor, NodError> {
                Ok(NodeDescriptor::default())
            }

            async fn send_gitops_permit(
                &self,
                _peer: &NodePeer,
                permit: GitOpsPermit,
            ) -> Result<GitOpsPermitAck, NodError> {
                if let Some(error) = self.send_error.lock().unwrap().clone() {
                    return Err(error);
                }
                self.permits.lock().unwrap().push(permit.clone());
                if *self.behavior.lock().unwrap() == PullBehavior::DuplicateAckThenSuccess {
                    return Ok(GitOpsPermitAck::rejected(
                        &permit,
                        "gitops.permit_duplicate",
                        "permit id is already queued",
                    ));
                }
                Ok(GitOpsPermitAck::accepted(&permit))
            }
        }

        fn pull_config(trusted: &[NodeId]) -> NodeConfig {
            let mut config = NodeConfig::default();
            config.capabilities.enabled = [
                nod_domain::capability::builtin::DESIRED_GITOPS,
                nod_domain::capability::builtin::STORE_PULL,
                nod_domain::capability::builtin::STORE_SERVE,
                nod_domain::capability::builtin::EXEC_ACTIVATE,
                nod_domain::capability::builtin::EXEC_ROLLBACK,
                nod_domain::capability::builtin::EXEC_HEALTH,
                nod_domain::capability::builtin::EXEC_STATUS,
            ]
            .iter()
            .map(|capability| nod_domain::capability::NodeCapabilityId::parse(capability).unwrap())
            .collect();
            config.store.trust.trusted_nodes = trusted.to_vec();
            config.gitops = Some(GitOpsConfig {
                pull: GitOpsPullConfig {
                    enabled: true,
                    actions: vec![GitOpsPullAction::Switch, GitOpsPullAction::Rollback],
                    local_rollback: Some(false),
                },
                ..Default::default()
            });
            config.authority = Some(AuthorityConfig {
                kind: AuthorityKind::LocalGitops,
                coordinator_node_id: None,
                tenant: None,
                authorization_keys: Vec::new(),
                max_validity_days: None,
            });
            config
        }

        fn pull_host(builder: &NodeKeypair) -> HostEntity {
            let mut host = HostEntity::new("target-a", "nod-iroh:v1:target", false);
            host.peer_endpoint = "nod-iroh:v1:target".into();
            host.node_id = Some(NodeId::parse_hex(&"c".repeat(64)).unwrap());
            host.nod_config.node = Some(pull_config(&[builder.node_id()]));
            host
        }

        fn customer_pull_host(
            builder: &NodeKeypair,
            coordinator: &NodeKeypair,
            customer: &NodeKeypair,
            backup: &NodeKeypair,
        ) -> HostEntity {
            let mut host = pull_host(builder);
            let mut config = pull_config(&[builder.node_id()]);
            config.gitops = Some(GitOpsConfig {
                pull: GitOpsPullConfig {
                    enabled: true,
                    actions: vec![GitOpsPullAction::Switch],
                    local_rollback: Some(true),
                },
                ..Default::default()
            });
            config.authority = Some(AuthorityConfig {
                kind: AuthorityKind::CustomerHeld,
                coordinator_node_id: Some(coordinator.node_id().to_hex()),
                tenant: None,
                authorization_keys: vec![customer.node_id().to_hex(), backup.node_id().to_hex()],
                max_validity_days: Some(30),
            });
            host.nod_config.node = Some(config);
            host
        }

        struct MemoryAuthorizationDirectory {
            docs: Vec<(String, Vec<u8>)>,
        }

        #[async_trait]
        impl nod_domain::ports::release_authorization::ReleaseAuthorizationDirectoryPort
            for MemoryAuthorizationDirectory
        {
            async fn load_documents(&self) -> Result<Vec<(String, Vec<u8>)>, NodError> {
                Ok(self.docs.clone())
            }
        }

        fn customer_authorization_doc(
            customer: &NodeKeypair,
            release: u64,
            closure: &str,
            digest: &str,
            issued: i64,
            expires: i64,
        ) -> Vec<u8> {
            let mut document = nod_domain::release_authorization::ReleaseAuthorization {
                schema_version: 1,
                authorization_id: format!("auth-{release}"),
                nonce: nod_domain::identity::Nonce::from_bytes([release as u8; 32]),
                release,
                revision: "rev1".into(),
                tenant: None,
                trust_domain: None,
                entries: vec![nod_domain::release_authorization::AuthorizationEntry {
                    target_host: "target-a".into(),
                    closure: closure.into(),
                    closure_digest: digest.into(),
                }],
                actions: vec![GitOpsPullAction::Switch],
                issued_at: nod_domain::time::from_unix_secs(issued as u64),
                expires_at: nod_domain::time::from_unix_secs(expires as u64),
                signatures: Vec::new(),
            };
            document.sign(customer).unwrap();
            serde_json::to_vec(&document).unwrap()
        }

        async fn run_pull_on(
            harness: &PullTestHarness,
            host: HostEntity,
            action: DeploymentAction,
            auto_rollback: bool,
        ) -> FleetSummary {
            let mut options = options_with(action);
            options.auto_rollback = auto_rollback;
            DeployFleetUseCase::new(harness.ctx.clone())
                .with_pull_poll_policy(fast_poll())
                .execute_targets_with_rollout(
                    vec![DeploymentTarget::new(host, None, BuildPlacement::Local)],
                    options,
                    Path::new("/flake"),
                    Some(rollout_ctx(harness)),
                )
                .await
                .unwrap()
        }

        fn rollout_state(plan_hash: &str) -> GitOpsRolloutState {
            let now = nod_domain::time::now();
            let mut hosts = BTreeMap::new();
            hosts.insert(
                "target-a".into(),
                GitOpsHostRollout {
                    host: "target-a".into(),
                    state: GitOpsHostRolloutState::Pending,
                    current_closure: None,
                    current_closure_digest: None,
                    current_store_sources: Vec::new(),
                    target_closure: None,
                    detail: None,
                    health: None,
                    last_permit_sequence: 0,
                },
            );
            GitOpsRolloutState {
                schema_version: nod_domain::rollout::GITOPS_ROLLOUT_SCHEMA_VERSION,
                revision: "rev1".into(),
                plan_hash: plan_hash.into(),
                scope: ScopeSummary {
                    targets: vec!["target-a".into()],
                    all: false,
                    tag: None,
                    role: None,
                },
                authority_epoch: 1,
                phase: GitOpsRolloutPhase::Planned,
                wave_index: 0,
                build_groups: Vec::new(),
                build_results: Default::default(),
                hosts,
                integrations: Default::default(),
                pending_permits: Default::default(),
                waves: vec![vec!["target-a".into()]],
                plan: None,
                last_error: None,
                started_at: now,
                updated_at: now,
            }
        }

        struct PullTestHarness {
            ctx: Arc<AppContext>,
            remote: Arc<ScriptedRemote>,
            store: Arc<MemoryRolloutStore>,
            events: Arc<RecordingSink>,
            expected: String,
            builder: NodeKeypair,
            build_calls: Arc<AtomicUsize>,
        }

        fn harness(behavior: PullBehavior) -> PullTestHarness {
            let authority = NodeKeypair::from_secret_bytes([91; 32]);
            let builder = NodeKeypair::from_secret_bytes([92; 32]);
            let expected = format!("/nix/store/{}", "0".repeat(32) + "-target-a");
            let remote = ScriptedRemote::new(behavior);
            let local_config = pull_config(&[builder.node_id()]);
            let router = Arc::new(
                ExecutionRouter::new(Arc::new(DummyLocalExecutor), remote.clone())
                    .with_local_node_config(local_config)
                    .with_node_keypair(Arc::new(authority)),
            );
            let build_calls = Arc::new(AtomicUsize::new(0));
            let evaluator = Arc::new(PullBuildEvaluator {
                expected: PathBuf::from(&expected),
                builder_node: builder.node_id().to_hex(),
                calls: build_calls.clone(),
            });
            let events = Arc::new(RecordingSink {
                events: StdMutex::new(Vec::new()),
            });
            let ctx = Arc::new(
                AppContext::new(
                    evaluator,
                    Arc::new(MockFakeDeployer::new()),
                    Arc::new(MockFakeDeployer::new()),
                )
                .with_execution_router(router)
                .with_event_sink(events.clone())
                .with_node_config(pull_config(&[builder.node_id()])),
            );
            let store = Arc::new(MemoryRolloutStore::default());
            PullTestHarness {
                ctx,
                remote,
                store,
                events,
                expected,
                builder,
                build_calls,
            }
        }

        fn rollout_ctx(harness: &PullTestHarness) -> RolloutPermitContext {
            let state = harness
                .store
                .state
                .lock()
                .unwrap()
                .clone()
                .unwrap_or_else(|| rollout_state("sha256:rollout-plan"));
            let recorder = RolloutRecorder::new(state, Some(harness.store.clone()));
            RolloutPermitContext {
                plan_hash: "sha256:rollout-plan".into(),
                revision: "rev1".into(),
                authority_epoch: 1,
                earlier_wave_sources: Default::default(),
                recorder,
            }
        }

        fn fast_poll() -> PullPollPolicy {
            PullPollPolicy {
                timeout: Duration::from_millis(80),
                interval: Duration::from_millis(5),
            }
        }

        async fn run_pull(
            harness: &PullTestHarness,
            action: DeploymentAction,
            auto_rollback: bool,
        ) -> FleetSummary {
            let mut options = options_with(action);
            options.auto_rollback = auto_rollback;
            DeployFleetUseCase::new(harness.ctx.clone())
                .with_pull_poll_policy(fast_poll())
                .execute_targets_with_rollout(
                    vec![DeploymentTarget::new(
                        pull_host(&harness.builder),
                        None,
                        BuildPlacement::Local,
                    )],
                    options,
                    Path::new("/flake"),
                    Some(rollout_ctx(harness)),
                )
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn customer_held_target_gets_selected_authorization_and_no_rollback_permit() {
            let coordinator = NodeKeypair::from_secret_bytes([91; 32]);
            let customer = NodeKeypair::from_secret_bytes([95; 32]);
            let backup = NodeKeypair::from_secret_bytes([96; 32]);
            let now_secs = nod_domain::time::now().timestamp();
            let base = harness(PullBehavior::Success);
            let doc = customer_authorization_doc(
                &customer,
                1,
                &base.expected,
                &"a".repeat(64),
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let ctx = (*base.ctx)
                .clone()
                .with_release_authorization_directory(Arc::new(MemoryAuthorizationDirectory {
                    docs: vec![("auth-1.json".into(), doc)],
                }));
            let base = PullTestHarness {
                ctx: Arc::new(ctx),
                ..base
            };
            let host = customer_pull_host(&base.builder, &coordinator, &customer, &backup);
            let summary = run_pull_on(&base, host.clone(), DeploymentAction::Switch, false).await;
            assert_eq!(
                summary.outcomes[0].state,
                DeploymentState::Completed,
                "error={:?} failure={:?}",
                summary.outcomes[0].error,
                summary.outcomes[0].failure
            );
            let permits = base.remote.permits();
            assert_eq!(permits.len(), 1);
            let authorization = permits[0]
                .release_authorization
                .as_ref()
                .expect("customer-held permit carries authorization");
            assert_eq!(authorization.release, 1);
            assert_eq!(permits[0].sequence, 1);

            // Missing matching authorization fails before allocating a sequence or sending.
            let missing = harness(PullBehavior::Success);
            let ctx = (*missing.ctx)
                .clone()
                .with_release_authorization_directory(Arc::new(MemoryAuthorizationDirectory {
                    docs: Vec::new(),
                }));
            let missing = PullTestHarness {
                ctx: Arc::new(ctx),
                ..missing
            };
            let summary = run_pull_on(&missing, host, DeploymentAction::Switch, false).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
            let error = summary.outcomes[0]
                .error
                .as_ref()
                .expect("failure carries typed error");
            assert!(
                matches!(error, NodError::Authorization { code, .. } if code == "authorization.missing"),
                "{error:?}"
            );
            assert!(missing.remote.permits().is_empty());
            let state = missing.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.hosts["target-a"].last_permit_sequence, 0);

            // Activation failure rolls back locally; no rollback permit is sent.
            let rollback = harness(PullBehavior::ActivationFailureThenRollback);
            let doc = customer_authorization_doc(
                &customer,
                2,
                &rollback.expected,
                &"a".repeat(64),
                now_secs - 10,
                now_secs - 10 + 30 * 86_400,
            );
            let ctx = (*rollback.ctx)
                .clone()
                .with_release_authorization_directory(Arc::new(MemoryAuthorizationDirectory {
                    docs: vec![("auth-2.json".into(), doc)],
                }));
            let rollback = PullTestHarness {
                ctx: Arc::new(ctx),
                ..rollback
            };
            let host = customer_pull_host(&rollback.builder, &coordinator, &customer, &backup);
            let summary = run_pull_on(&rollback, host, DeploymentAction::Switch, true).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::RolledBack);
            let permits = rollback.remote.permits();
            assert_eq!(permits.len(), 1, "no rollback permit may be sent");
            assert_eq!(permits[0].action, GitOpsPullAction::Switch);
        }

        #[tokio::test]
        async fn pull_target_sends_permit_polls_and_completes_rollout() {
            let harness = harness(PullBehavior::Success);
            let summary = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert_eq!(summary.outcomes.len(), 1);
            assert_eq!(summary.outcomes[0].state, DeploymentState::Completed);
            assert!(summary.outcomes[0].ok);
            let permits = harness.remote.permits();
            assert_eq!(permits.len(), 1);
            let permit = &permits[0];
            assert_eq!(permit.action, GitOpsPullAction::Switch);
            assert_eq!(permit.plan_hash, "sha256:rollout-plan");
            assert_eq!(permit.authority_epoch, 1);
            assert_eq!(permit.sequence, 1);
            assert_eq!(permit.expected_closure, harness.expected);
            assert_eq!(permit.expected_closure_digest, "a".repeat(64));
            assert_eq!(permit.store_sources.len(), 1);
            assert_eq!(permit.store_sources[0].node_id, harness.builder.node_id());
            assert_eq!(permit.store_sources[0].source_ticket, "nod-iroh:v1:builder");
            assert!(harness.remote.status_polls.load(Ordering::SeqCst) >= 1);
            assert!(harness.remote.health_polls.load(Ordering::SeqCst) >= 1);
            let state = harness.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.phase, GitOpsRolloutPhase::Completed);
            assert_eq!(
                state.hosts["target-a"].state,
                GitOpsHostRolloutState::Deployed
            );
            assert!(state.pending_permits.is_empty());
            assert_eq!(state.hosts["target-a"].last_permit_sequence, 1);
            assert!(harness
                .events
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|event| matches!(
                    event,
                    Event::GitOpsPermitSent { permit_id, target, .. }
                        if permit_id == &permit.permit_id && target == "target-a"
                )));
        }

        #[tokio::test]
        async fn pull_target_duplicate_ack_continues_polling_to_completion() {
            let harness = harness(PullBehavior::DuplicateAckThenSuccess);
            let summary = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert!(
                summary.outcomes[0].ok,
                "duplicate ack is an idempotent retry: {:?}",
                summary.outcomes[0]
            );
            assert_eq!(harness.remote.permits().len(), 1);
        }

        #[tokio::test]
        async fn pull_target_preactivation_failure_does_not_rollback() {
            let harness = harness(PullBehavior::PreActivationFailure);
            let summary = run_pull(&harness, DeploymentAction::Switch, true).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
            assert!(!summary.outcomes[0].ok);
            let permits = harness.remote.permits();
            assert_eq!(
                permits.len(),
                1,
                "no rollback permit for a pre-activation failure"
            );
            assert_eq!(permits[0].action, GitOpsPullAction::Switch);
            let state = harness.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.phase, GitOpsRolloutPhase::Failed);
            assert!(state.pending_permits.is_empty());
        }

        #[tokio::test]
        async fn pull_target_activation_failure_sends_rollback_permit() {
            let harness = harness(PullBehavior::ActivationFailureThenRollback);
            let previous_closure = format!("/nix/store/{}-previous", "1".repeat(32));
            let previous_digest = "b".repeat(64);
            let mut state = rollout_state("sha256:rollout-plan");
            let host = state.hosts.get_mut("target-a").unwrap();
            host.current_closure = Some(previous_closure.clone());
            host.current_closure_digest = Some(previous_digest.clone());
            host.current_store_sources = vec![nod_domain::permit::StoreClosureSource {
                node_id: harness.builder.node_id(),
                source_ticket: "nod-iroh:v1:builder".into(),
            }];
            *harness.store.state.lock().unwrap() = Some(state);
            let summary = run_pull(&harness, DeploymentAction::Switch, true).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::RolledBack);
            assert!(summary.outcomes[0].failure.is_some());
            let permits = harness.remote.permits();
            assert_eq!(
                permits.len(),
                2,
                "activation failure triggers a rollback permit"
            );
            assert_eq!(permits[0].action, GitOpsPullAction::Switch);
            assert_eq!(permits[1].action, GitOpsPullAction::Rollback);
            assert_eq!(permits[1].sequence, 2);
            assert_eq!(permits[1].expected_closure, previous_closure);
            assert_eq!(permits[1].expected_closure_digest, previous_digest);
            assert_eq!(permits[1].store_sources.len(), 1);
            assert_eq!(
                permits[1].store_sources[0].node_id,
                harness.builder.node_id()
            );
            let state = harness.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(
                state.hosts["target-a"].state,
                GitOpsHostRolloutState::RolledBack
            );
            assert_eq!(state.hosts["target-a"].last_permit_sequence, 2);
        }

        #[tokio::test]
        async fn pull_target_timeout_fails_without_silent_success() {
            let harness = harness(PullBehavior::Pending);
            let summary = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
            assert!(summary.outcomes[0]
                .failure
                .as_deref()
                .is_some_and(|detail| detail.contains("timed out")));
            assert!(harness.remote.status_polls.load(Ordering::SeqCst) >= 1);
            let state = harness.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.phase, GitOpsRolloutPhase::Failed);
            assert!(state.pending_permits.is_empty());
        }

        #[tokio::test]
        async fn pull_target_offline_is_retried_on_next_cycle() {
            let harness = harness(PullBehavior::Success);
            *harness.remote.send_error.lock().unwrap() =
                Some(NodError::transport("transport.unavailable", "offline"));
            let first = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert_eq!(first.outcomes[0].state, DeploymentState::Failed);
            assert!(harness.remote.permits().is_empty());
            let builds_after_first = harness.build_calls.load(Ordering::SeqCst);
            assert_eq!(builds_after_first, 1);
            let state = harness.store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.phase, GitOpsRolloutPhase::Failed);
            assert!(state.pending_permits.is_empty());
            *harness.remote.send_error.lock().unwrap() = None;
            let second = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert_eq!(second.outcomes[0].state, DeploymentState::Completed);
            assert_eq!(harness.remote.permits().len(), 1);
            assert_eq!(
                harness.remote.permits()[0].sequence,
                2,
                "sequence stays monotonic across retries"
            );
            assert_eq!(
                harness.build_calls.load(Ordering::SeqCst),
                1,
                "persisted build result is reused on retry"
            );
        }

        #[tokio::test]
        async fn pull_target_unsupported_protocol_fails_before_side_effect() {
            let harness = harness(PullBehavior::Success);
            *harness.remote.send_error.lock().unwrap() = Some(NodError::capability(
                "capability.version_mismatch",
                "peer did not negotiate gitops-permit-v2",
            ));
            let summary = run_pull(&harness, DeploymentAction::Switch, false).await;
            assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
            assert_eq!(harness.remote.status_polls.load(Ordering::SeqCst), 0);
            assert_eq!(harness.remote.health_polls.load(Ordering::SeqCst), 0);
            assert!(harness.remote.permits().is_empty());
        }

        #[tokio::test]
        async fn pull_target_test_action_uses_permit_without_current_closure_wait() {
            let harness = harness(PullBehavior::Success);
            let summary = run_pull(&harness, DeploymentAction::Test, false).await;
            assert!(summary.outcomes[0].ok, "{:?}", summary.outcomes[0]);
            assert_eq!(harness.remote.permits()[0].action, GitOpsPullAction::Test);
        }
    }
}
