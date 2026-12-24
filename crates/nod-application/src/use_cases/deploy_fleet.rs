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
use nod_domain::closure::{BuildPlacement, ClosureRequest, RealizedClosure};
use nod_domain::deployment::HostOutcomeDto;
use nod_domain::errors::NodError;
use nod_domain::event::{Event, RunId};
use nod_domain::gitops::{GitOpsBuildCandidate, GitOpsBuildCandidateKind};
use nod_domain::health::HealthVerdict;
use nod_domain::host::HostEntity;
use nod_domain::plan::{
    DeploymentAction, DeploymentOptions, DeploymentPlan, DeploymentTarget, RolloutStrategy,
};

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
}

impl DeployFleetUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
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
        if hosts.is_empty() {
            return Err(NodError::config("no hosts targeted for deployment"));
        }
        // A preview never builds, so it does not need a builder at all.
        if options.is_dry_run() {
            let targets = hosts
                .into_iter()
                .map(DeploymentTarget::local)
                .collect::<Vec<_>>();
            return self.execute_targets(targets, options, flake_path).await;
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
        self.execute_targets(targets, options, flake_path).await
    }

    /// Runs `options` over runtime targets that already carry an optional
    /// inspected closure and a resolved build placement.
    pub async fn execute_targets(
        &self,
        targets: Vec<DeploymentTarget>,
        options: DeploymentOptions,
        flake_path: &Path,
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
        let realized = self.build_targets(&targets, &options, flake_path).await?;

        if options.action == DeploymentAction::Build {
            let summary = self.build_outcomes(&targets, &realized, &options, run_id.clone());
            for outcome in &summary.outcomes {
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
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
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        let hosts: Vec<HostEntity> = targets.iter().map(|target| target.host.clone()).collect();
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
            let wave_outcomes = self
                .run_wave(&targets, &realized, wave, options.clone(), run_id.clone())
                .await;
            let mut failed = false;
            for outcome in wave_outcomes {
                if !outcome.ok {
                    failed = true;
                }
                summary.outcomes.push(outcome);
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
            if failed && options.fail_fast {
                summary.aborted = true;
                break;
            }
        }
        emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
        Ok(summary)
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
    async fn run_wave(
        &self,
        targets: &[DeploymentTarget],
        realized: &HashMap<String, Result<RealizedClosure, NodError>>,
        wave: &[usize],
        options: DeploymentOptions,
        run_id: RunId,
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
            tasks.push(Box::pin(run_host(ctx_c, host_c, built, opts_c, run_id_c)));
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
    ) -> Result<HashMap<String, Result<RealizedClosure, NodError>>, NodError> {
        let mut results = HashMap::with_capacity(targets.len());
        // candidate key -> (candidates, requests)
        let mut groups: HashMap<BuildGroupKey, PendingBuildGroup> = HashMap::new();
        for target in targets {
            if let BuildPlacement::Failed(error) = &target.placement {
                if target.candidates.is_empty() {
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
                                    results.insert(target, Err(error));
                                }
                            } else {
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
async fn run_host(
    ctx: Arc<AppContext>,
    host: HostEntity,
    build: Result<RealizedClosure, NodError>,
    options: DeploymentOptions,
    run_id: RunId,
) -> HostOutcome {
    let started = Instant::now();
    let mut outcome = run_host_inner(ctx, host, build, options, run_id).await;
    outcome.duration_ms = Some(elapsed_ms(started));
    outcome
}

async fn run_host_inner(
    ctx: Arc<AppContext>,
    host: HostEntity,
    build: Result<RealizedClosure, NodError>,
    options: DeploymentOptions,
    run_id: RunId,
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

    if let Err(error) = ctx.prepare_closure_for(&host, &closure).await {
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
async fn end_host(
    machine: &mut DeploymentStateMachine,
    event: DeploymentEvent,
    host: &HostEntity,
    options: &DeploymentOptions,
    ctx: &Arc<AppContext>,
    run_id: &RunId,
) -> HostOutcome {
    debug_assert!(
        matches!(
            event,
            DeploymentEvent::SwitchFail | DeploymentEvent::VerifyFail
        ),
        "pre-activation failures must not enter the rollback path"
    );
    tick_and_emit(ctx, machine, event, run_id, &host.name);
    let deployer = ctx.deployer_for(host);
    if options.auto_rollback {
        let rollback = deployer.rollback(host).await;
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
}
