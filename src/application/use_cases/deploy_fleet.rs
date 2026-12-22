//! `DeployFleetUseCase`: rollout the fleet under the ADR-005 concurrency
//! policy, one ADR-003 state machine per host (ADR-003).
//!
//! Each host acquires a semaphore permit (bounding in-flight hosts to
//! `--concurrency N`), drives its lifecycle, and reports a `HostOutcome`.
//! Rollout strategy and error mode are pure decisions in `domain/plan.rs` +
//! this module; the port calls remain mockable for tests.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::application::concurrency::elapsed_ms;
use crate::application::context::AppContext;
use crate::application::pipeline::state_machine::{
    DeploymentEvent, DeploymentState, DeploymentStateMachine,
};
use crate::domain::deployment::HostOutcomeDto;
use crate::domain::errors::NodError;
use crate::domain::event::{Event, RunId};
use crate::domain::health::HealthVerdict;
use crate::domain::host::HostEntity;
use crate::domain::plan::{DeploymentAction, DeploymentOptions, DeploymentPlan, RolloutStrategy};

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
    pub health_verdict: Option<crate::domain::health::HealthVerdict>,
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

/// Fleet deployment policy executor (ADR-005).
pub struct DeployFleetUseCase {
    ctx: Arc<AppContext>,
}

impl DeployFleetUseCase {
    /// Builds the use case over a seeded context.
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    /// Runs `options` over `hosts`, respecting concurrency and rollout.
    pub async fn execute(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        flake_path: &Path,
    ) -> Result<FleetSummary, NodError> {
        if hosts.is_empty() {
            return Err(NodError::config("no hosts targeted for deployment"));
        }
        let started = Instant::now();

        let run_id = options.run_id.clone().unwrap_or_else(RunId::generate);
        let mut options = options;
        options.run_id = Some(run_id.clone());
        let host_names: Vec<String> = hosts.iter().map(|host| host.name.clone()).collect();

        if options.is_dry_run() {
            emit_started(&self.ctx, &run_id, &options, &host_names);
            let summary = self.stage_preview(hosts, options, run_id.clone()).await;
            for outcome in &summary.outcomes {
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
            }
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        if options.concurrency == 0 {
            return Err(NodError::config("--concurrency must be at least 1"));
        }

        if options.action == DeploymentAction::Build {
            emit_started(&self.ctx, &run_id, &options, &host_names);
            let summary = self
                .build_only(hosts, options, flake_path, run_id.clone())
                .await;
            for outcome in &summary.outcomes {
                emit_host_state(&self.ctx, &run_id, &outcome.host_name, &outcome.state);
            }
            emit_finished(&self.ctx, &run_id, &summary, Some(elapsed_ms(started)));
            return Ok(summary);
        }

        let plan = self.plan_for(hosts.clone(), options.clone());
        let wave_indices = plan.wave_indices()?;

        emit_started(&self.ctx, &run_id, &options, &host_names);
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
                .run_wave(&hosts, wave, options.clone(), flake_path, run_id.clone())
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
            let observed = match self.ctx.resolved_profile(host).await {
                Ok(profile) => {
                    self.ctx
                        .deployer_for(host)
                        .observe_health(host, &profile)
                        .await
                }
                Err(error) => Err(error),
            };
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
        hosts: &[HostEntity],
        wave: &[usize],
        options: DeploymentOptions,
        flake_path: &Path,
        run_id: RunId,
    ) -> Vec<HostOutcome> {
        let flake = flake_path.display().to_string();
        let mut tasks: Vec<Pin<Box<dyn Future<Output = HostOutcome> + Send>>> = Vec::new();
        for idx in wave.iter() {
            let host_c = hosts[*idx].clone();
            let opts_c = options.clone();
            let ctx_c = self.ctx.clone();
            let flake_c = flake.clone();
            let run_id_c = run_id.clone();
            tasks.push(Box::pin(run_host(ctx_c, host_c, opts_c, flake_c, run_id_c)));
        }
        run_bounded(options.concurrency, tasks).await
    }

    /// `--action build`: evaluate and build each host's toplevel closure,
    /// creating the out-link symlink when requested, and never transferring or
    /// activating (ADR-006 lifecycle commands). Builds run concurrently under
    /// the same semaphore budget as activation waves (ADR-005).
    async fn build_only(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        flake_path: &Path,
        run_id: RunId,
    ) -> FleetSummary {
        let flake = flake_path.display().to_string();
        let out_link = options.out_link.clone();
        let verbose = options.verbose;
        let builder = options.builder.clone();
        let evaluator = self.ctx.evaluator();

        let mut tasks: Vec<Pin<Box<dyn Future<Output = HostOutcome> + Send>>> = Vec::new();
        for host in hosts {
            let evaluator_c = evaluator.clone();
            let flake_c = flake.clone();
            let out_link_c = out_link.clone();
            let builder_c = builder.clone();
            let name_c = host.name.clone();
            let closure_attr_c = host.closure_attr.clone();
            tasks.push(Box::pin(async move {
                let started = Instant::now();
                let built = evaluator_c
                    .build_toplevel(
                        Path::new(&flake_c),
                        &name_c,
                        closure_attr_c.clone(),
                        builder_c.as_ref(),
                        verbose,
                    )
                    .await;
                let mut outcome = match built {
                    Ok(closure) => {
                        if let Some(link) = out_link_c {
                            // Best-effort: a symlink failure does not fail
                            // the build (the closure was already built).
                            std::os::unix::fs::symlink(&closure, &link).ok();
                        }
                        HostOutcome::new(name_c, DeploymentState::Prepared)
                    }
                    Err(err) => {
                        let mut outcome = HostOutcome::new(name_c, DeploymentState::Failed);
                        outcome.failure = Some(err.to_string());
                        outcome
                    }
                };
                outcome.duration_ms = Some(elapsed_ms(started));
                outcome
            }));
        }

        let outcomes = run_bounded(options.concurrency, tasks).await;
        FleetSummary {
            run_id,
            outcomes,
            aborted: false,
            abort_reason: None,
        }
    }

    /// Dry-run: stage every host as `Prepared`; the closures were built but no
    /// switch was ever issued.
    async fn stage_preview(
        &self,
        hosts: Vec<HostEntity>,
        options: DeploymentOptions,
        run_id: RunId,
    ) -> FleetSummary {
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
        HealthVerdict::Degraded { units } => format!("degraded ({})", units.join(", ")),
        HealthVerdict::DegradedPreExisting { units } => {
            format!("degraded pre-existing ({})", units.join(", "))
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
    options: DeploymentOptions,
    flake: String,
    run_id: RunId,
) -> HostOutcome {
    let started = Instant::now();
    let mut outcome = run_host_inner(ctx, host, options, flake, run_id).await;
    outcome.duration_ms = Some(elapsed_ms(started));
    outcome
}

async fn run_host_inner(
    ctx: Arc<AppContext>,
    host: HostEntity,
    options: DeploymentOptions,
    flake: String,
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

    let evaluator = ctx.evaluator();
    let closure = evaluator
        .build_toplevel(
            std::path::Path::new(&flake),
            &host.name,
            host.closure_attr.clone(),
            None,
            options.verbose,
        )
        .await;

    if closure.is_err() {
        return end_host(
            &mut machine,
            DeploymentEvent::EvalFail,
            &host,
            &options,
            &ctx,
            &run_id,
        )
        .await;
    }

    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::EvalOk,
        &run_id,
        &host.name,
    );
    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::BuildOk,
        &run_id,
        &host.name,
    );
    tick_and_emit(
        &ctx,
        &mut machine,
        DeploymentEvent::TransferOk,
        &run_id,
        &host.name,
    );

    let deployer = ctx.deployer_for(&host);
    let activation_action = options.action.to_str();
    let profile = match ctx.resolved_profile(&host).await {
        Ok(profile) => profile,
        Err(_) => {
            return end_host(
                &mut machine,
                DeploymentEvent::SwitchFail,
                &host,
                &options,
                &ctx,
                &run_id,
            )
            .await
        }
    };
    let report = match deployer
        .deploy_and_activate(
            &host,
            &profile,
            &closure.unwrap(),
            &activation_action,
            options.verbose,
        )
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

    use crate::domain::health::HealthVerdict;

    // Only a regression is the deployment's own damage; everything else is
    // reported, not punished (ADR-029).
    if let HealthVerdict::Degraded { units } = &report.health {
        tracing::error!(
            host = %host.name,
            units = %units.join(", "),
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
        HealthVerdict::DegradedPreExisting { units } => tracing::warn!(
            host = %host.name,
            units = %units.join(", "),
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
    tick_and_emit(ctx, machine, event, run_id, &host.name);
    let deployer = ctx.deployer_for(host);
    if options.auto_rollback {
        let profile = match ctx.resolved_profile(host).await {
            Ok(profile) => profile,
            Err(_) => {
                tick_and_emit(
                    ctx,
                    machine,
                    DeploymentEvent::RollbackFail,
                    run_id,
                    &host.name,
                );
                return HostOutcome::new(host.name.clone(), machine.state());
            }
        };
        let rollback = deployer.rollback(host, &profile).await;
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
    use crate::domain::health::{DeploymentReport, HealthVerdict};
    use crate::domain::host::{BuilderHost, SshProfile};
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use async_trait::async_trait;
    use mockall::mock;
    use std::path::PathBuf;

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

    /// Context with the evaluator and both deployer slots bound to mocks.
    fn ctx_with(
        eval: MockFakeEvaluator,
        local: MockFakeDeployer,
        ssh: MockFakeDeployer,
    ) -> Arc<AppContext> {
        Arc::new(AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(ssh),
        ))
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
            .withf(|_, _, _, action, _| action == "test")
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));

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
            .withf(|_, _, _, action, _| action == "boot")
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));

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
        let mut eval = MockFakeEvaluator::new();
        eval.expect_build_toplevel()
            .times(1)
            .withf(|_, _, _, builder, _| {
                builder.map(|b| b.target_host == "buildy").unwrap_or(false)
            })
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-remote")));

        let local = MockFakeDeployer::new();
        let ctx = ctx_with(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let mut options = options_with(DeploymentAction::Build);
        options.builder = Some(BuilderHost {
            target_host: "buildy".to_string(),
            profile: crate::domain::host::SshProfile::new("builder", 22),
        });

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 1);
        assert_eq!(summary.outcomes[0].state, DeploymentState::Prepared);
        assert!(summary.outcomes[0].ok);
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
            .returning(|_, _, _, _, _| Ok(DeploymentReport::unverified("probe failed")));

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
            Some(crate::domain::health::HealthVerdict::Unverified { .. })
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
            .returning(|_, _, _, _, _| {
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
            .returning(|_, _, _, _, _| {
                Ok(DeploymentReport {
                    health: crate::domain::health::HealthVerdict::Degraded {
                        units: vec!["crowdsec.service".to_string()],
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
            Some(crate::domain::health::HealthVerdict::Degraded { .. })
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
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));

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
            Some(crate::domain::health::HealthVerdict::Healthy)
        );
    }

    #[tokio::test]
    async fn cyclic_dependency_in_hosts_fails_early_without_deploying() {
        let eval = MockFakeEvaluator::new();
        let local = MockFakeDeployer::new();
        let ssh = MockFakeDeployer::new();
        let ctx = ctx_with(eval, local, ssh);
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

    impl crate::domain::ports::events::EventSink for RecordingSink {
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
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));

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
            .returning(|_, _, _, _, _| Err(NodError::deployment("activation failed")));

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
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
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
            .returning(move |_, _, _, _, _| {
                deploy_order.lock().unwrap().push("deploy");
                Ok(DeploymentReport::healthy())
            });
        let observe_order = order.clone();
        local
            .expect_observe_health()
            .times(1)
            .returning(move |_, _| {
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
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-gate-fail")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));
        local.expect_rollback().times(0);
        local.expect_observe_health().times(1).returning(|_, _| {
            Ok(HealthVerdict::DegradedPreExisting {
                units: vec!["old.service".to_string()],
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
            .times(1)
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/aaa-unverified")));
        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .returning(|_, _, _, _, _| Ok(DeploymentReport::unverified("probe disabled")));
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
}
