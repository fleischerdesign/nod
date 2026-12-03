//! `DeployFleetUseCase`: rollout the fleet under the ADR-005 concurrency
//! policy, one ADR-003 state machine per host (ADR-003, ADR-047).
//!
//! Each host acquires a semaphore permit (bounding in-flight hosts to
//! `--concurrency N`), drives its lifecycle, and reports a `HostOutcome`.
//! Rollout strategy and error mode are pure decisions in `domain/plan.rs` +
//! this module; the port calls remain mockable for tests.
//!
//! The build phase runs before the first activation wave: inspection has
//! already evaluated the drift set, so this phase only realizes closures, one
//! Nix invocation per builder group. An evaluation or placement failure
//! therefore fails its host before any machine is touched.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::application::build_placement::{assign_builders, BuilderOverride};
use crate::application::context::AppContext;
use crate::application::pipeline::state_machine::{
    DeploymentEvent, DeploymentState, DeploymentStateMachine,
};
use crate::domain::closure::{BuildPlacement, ClosureRequest, RealizedClosure, TargetResult};
use crate::domain::errors::NodError;
use crate::domain::host::{BuilderHost, HostEntity};
use crate::domain::plan::{DeploymentAction, DeploymentOptions, DeploymentPlan, DeploymentTarget};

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
        }
    }
}

/// Aggregated results of a fleet rollout.
#[derive(Debug, Clone)]
pub struct FleetSummary {
    /// Per-host outcomes in wave order.
    pub outcomes: Vec<HostOutcome>,
    /// True when a `--fail-fast` run aborted before other waves completed.
    pub aborted: bool,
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

/// One builder group: every closure realized by a single Nix invocation.
struct BuildGroup {
    builder: Option<BuilderHost>,
    requests: Vec<ClosureRequest>,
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

    /// Runs `options` over `hosts`, resolving each target's build placement
    /// from the shared policy (ADR-047).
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

        let placements = assign_builders(&self.ctx, &hosts, inventory, over).await?;
        let targets = hosts
            .into_iter()
            .zip(placements)
            .map(|(host, placement)| DeploymentTarget::new(host, None, placement))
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

        if options.is_dry_run() {
            return Ok(self.stage_preview(targets, options));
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
            let hosts = targets
                .iter()
                .map(|target| target.host.clone())
                .collect::<Vec<_>>();
            let plan = self.plan_for(hosts, options.clone());
            plan.wave_indices()?
        };

        let realized = self.build_targets(&targets, &options, flake_path).await?;

        if options.action == DeploymentAction::Build {
            return Ok(self.build_outcomes(&targets, &realized, &options));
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
                outcomes.push(outcome);
            }
            return Ok(FleetSummary {
                outcomes,
                aborted: true,
            });
        }

        let mut summary = FleetSummary {
            outcomes: Vec::new(),
            aborted: false,
        };

        for wave in wave_indices {
            let wave_outcomes = self
                .run_wave(&targets, &realized, &wave, options.clone())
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
        }
        Ok(summary)
    }

    /// Runs one rollout wave; each host drives a state machine concurrently,
    /// with in-flight concurrency bounded by the semaphore.
    async fn run_wave(
        &self,
        targets: &[DeploymentTarget],
        realized: &HashMap<String, Result<RealizedClosure, NodError>>,
        wave: &[usize],
        options: DeploymentOptions,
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
            let host = target.host.clone();
            let opts_c = options.clone();
            tasks.push(Box::pin(run_host(ctx_c, host, built, opts_c)));
        }
        run_bounded(options.concurrency, tasks).await
    }

    /// Realizes every target's closure, grouped by builder.
    ///
    /// A placement failure is a per-target error, never a reason to abort the
    /// group. The number of Nix invocations is the number of distinct builder
    /// groups, not the number of hosts; `--concurrency` bounds those groups.
    async fn build_targets(
        &self,
        targets: &[DeploymentTarget],
        options: &DeploymentOptions,
        flake_path: &Path,
    ) -> Result<HashMap<String, Result<RealizedClosure, NodError>>, NodError> {
        let mut results = HashMap::with_capacity(targets.len());
        let mut groups = Vec::<BuildGroup>::new();

        for target in targets {
            let request = ClosureRequest::for_host(&target.host, target.declared.clone());
            match &target.placement {
                BuildPlacement::Failed(error) => {
                    results.insert(target.host.name.clone(), Err(error.clone()));
                }
                BuildPlacement::Local => {
                    if let Some(group) = groups.iter_mut().find(|group| group.builder.is_none()) {
                        group.requests.push(request);
                    } else {
                        groups.push(BuildGroup {
                            builder: None,
                            requests: vec![request],
                        });
                    }
                }
                BuildPlacement::Remote(builder) => {
                    if let Some(group) = groups
                        .iter_mut()
                        .find(|group| group.builder.as_ref() == Some(builder))
                    {
                        group.requests.push(request);
                    } else {
                        groups.push(BuildGroup {
                            builder: Some(builder.clone()),
                            requests: vec![request],
                        });
                    }
                }
            }
        }

        let semaphore = Arc::new(Semaphore::new(options.concurrency.max(1)));
        let mut set = JoinSet::new();
        for group in groups {
            let evaluator = self.ctx.evaluator();
            let flake = flake_path.to_path_buf();
            let verbose = options.verbose;
            let permit = semaphore.clone();
            set.spawn(async move {
                let _permit = permit.acquire().await.ok();
                let target_names = group
                    .requests
                    .iter()
                    .map(|request| request.target.clone())
                    .collect::<Vec<_>>();
                let result = evaluator
                    .realize_closures(&flake, &group.requests, group.builder.as_ref(), verbose)
                    .await;
                (target_names, result)
            });
        }

        while let Some(joined) = set.join_next().await {
            let (target_names, result) = joined.map_err(|error| {
                NodError::internal(format!("closure realization task failed: {error}"))
            })?;
            match result {
                Ok(target_results) => {
                    let mut seen = HashSet::with_capacity(target_results.len());
                    for TargetResult { target, result } in target_results {
                        seen.insert(target.clone());
                        results.insert(target, result);
                    }
                    for target in target_names {
                        if !seen.contains(&target) {
                            results.insert(
                                target.clone(),
                                Err(NodError::internal(format!(
                                    "closure realization returned no result for '{target}'"
                                ))),
                            );
                        }
                    }
                }
                Err(error) => {
                    for target in target_names {
                        results.insert(target, Err(error.clone()));
                    }
                }
            }
        }

        Ok(results)
    }

    /// `--action build`: report the realized closures without transferring or
    /// activating them, creating the out-link symlink when requested.
    fn build_outcomes(
        &self,
        targets: &[DeploymentTarget],
        realized: &HashMap<String, Result<RealizedClosure, NodError>>,
        options: &DeploymentOptions,
    ) -> FleetSummary {
        let mut outcomes = Vec::with_capacity(targets.len());
        for target in targets {
            match realized.get(&target.host.name) {
                Some(Ok(closure)) => {
                    if let Some(link) = &options.out_link {
                        // Best-effort: a symlink failure does not fail the
                        // build (the closure was already built).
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
            outcomes,
            aborted: false,
        }
    }

    /// Dry-run: stage every host as `Prepared`; no closure is built and no
    /// switch is ever issued.
    fn stage_preview(
        &self,
        targets: Vec<DeploymentTarget>,
        options: DeploymentOptions,
    ) -> FleetSummary {
        let hosts = targets
            .into_iter()
            .map(|target| target.host)
            .collect::<Vec<_>>();
        let plan = self.plan_for(hosts, options);
        let mut outcomes = Vec::<HostOutcome>::with_capacity(plan.targets.len());
        for target in plan.targets {
            outcomes.push(HostOutcome::new(
                target.host_name,
                DeploymentState::Prepared,
            ));
        }
        FleetSummary {
            outcomes,
            aborted: false,
        }
    }

    /// Builds a `DeploymentPlan` (ordered target list + policy).
    pub fn plan_for(&self, hosts: Vec<HostEntity>, options: DeploymentOptions) -> DeploymentPlan {
        let mut plan = DeploymentPlan::from_hosts(hosts, options.action.clone());
        plan.options = options;
        plan
    }
}

/// Drives one host through its ADR-003 lifecycle under a concurrency permit
/// (acquired by [`run_bounded`]).
async fn run_host(
    ctx: Arc<AppContext>,
    host: HostEntity,
    build: Result<RealizedClosure, NodError>,
    options: DeploymentOptions,
) -> HostOutcome {
    let mut machine = DeploymentStateMachine::prepared();
    machine
        .tick(DeploymentEvent::Begin)
        .expect("a fresh machine begins in Prepared and accepts Begin");
    machine
        .tick(DeploymentEvent::EvalOk)
        .expect("Evaluating accepts EvalOk -> Building");

    let closure = match build {
        Ok(closure) => {
            machine
                .tick(DeploymentEvent::BuildOk)
                .expect("Building accepts BuildOk -> Transferring");
            closure
        }
        Err(error) => {
            // Evaluation/build failures happen before anything is activated.
            // Ending in `Failed` is the truthful verdict; rolling back would
            // move an untouched host to the generation before its current one.
            machine
                .tick(DeploymentEvent::BuildFail)
                .expect("Building accepts BuildFail -> Failed");
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            return outcome;
        }
    };

    let profile = match ctx.resolved_profile(&host).await {
        Ok(profile) => profile,
        Err(error) => {
            // Resolving the connection profile belongs to the transfer stage:
            // nothing was activated, so there is nothing to roll back.
            machine
                .tick(DeploymentEvent::TransferFail)
                .expect("Transferring accepts TransferFail -> Failed");
            let mut outcome = HostOutcome::new(host.name.clone(), machine.state());
            outcome.failure = Some(error.to_string());
            return outcome;
        }
    };

    machine
        .tick(DeploymentEvent::TransferOk)
        .expect("Transferring accepts TransferOk -> Switching");

    let deployer = ctx.deployer_for(&host);
    let activation_action = options.action.to_str();
    let report = match deployer
        .deploy_and_activate(
            &host,
            &profile,
            &closure.path,
            &activation_action,
            options.verbose,
        )
        .await
    {
        Ok(report) => report,
        Err(_) => {
            return end_host(
                &mut machine,
                DeploymentEvent::SwitchFail,
                &host,
                &options,
                &ctx,
            )
            .await
        }
    };

    machine
        .tick(DeploymentEvent::SwitchOk)
        .expect("Switching accepts SwitchOk -> Verifying");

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

    machine
        .tick(DeploymentEvent::VerifyOk)
        .expect("Verifying accepts VerifyOk -> Completed");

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
/// each task completes (JoinSet completion order, not spawn order).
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
///
/// Only activation and verification failures reach this function. A failure
/// before activation ends in `Failed` directly (`ADR-047`), because a rollback
/// would switch an untouched host to the generation before its current one.
async fn end_host(
    machine: &mut DeploymentStateMachine,
    event: DeploymentEvent,
    host: &HostEntity,
    options: &DeploymentOptions,
    ctx: &Arc<AppContext>,
) -> HostOutcome {
    debug_assert!(
        matches!(
            event,
            DeploymentEvent::SwitchFail | DeploymentEvent::VerifyFail
        ),
        "pre-activation failures must not enter the rollback path"
    );
    machine
        .tick(event)
        .expect("an activated host accepts its failure event onto RollbackTriggered");
    let deployer = ctx.deployer_for(host);
    if options.auto_rollback {
        let profile = match ctx.resolved_profile(host).await {
            Ok(profile) => profile,
            Err(_) => {
                machine
                    .tick(DeploymentEvent::RollbackFail)
                    .expect("RollbackTriggered accepts RollbackFail -> Failed");
                return HostOutcome::new(host.name.clone(), machine.state());
            }
        };
        let rollback = deployer.rollback(host, &profile).await;
        if rollback.is_ok() {
            machine
                .tick(DeploymentEvent::RollbackOk)
                .expect("RollbackTriggered accepts RollbackOk -> RolledBack");
            return HostOutcome::new(host.name.clone(), machine.state());
        }
    }
    machine
        .tick(DeploymentEvent::RollbackFail)
        .expect("RollbackTriggered accepts RollbackFail -> Failed");
    HostOutcome::new(host.name.clone(), machine.state())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::closure::{DeclaredClosure, RealizedClosure, TargetResult};
    use crate::domain::health::DeploymentReport;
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
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
            async fn realize_closures<'a>(&self, flake_path: &Path, requests: &[ClosureRequest], builder: Option<&'a BuilderHost>, verbose: bool) -> Result<Vec<TargetResult<RealizedClosure>>, NodError>;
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

    /// Context whose evaluator implements the batch realization method.
    fn ctx_with_batch(
        eval: MockBatchEvaluator,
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

    fn realized(name: &str, path: &str) -> RealizedClosure {
        RealizedClosure {
            target: name.to_string(),
            path: PathBuf::from(path),
        }
    }

    fn declared(name: &str, out: &str) -> DeclaredClosure {
        DeclaredClosure {
            target: name.to_string(),
            drv_path: PathBuf::from(format!("/nix/store/{name}.drv")),
            out_path: PathBuf::from(out),
        }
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
        let mut eval = MockBatchEvaluator::new();
        eval.expect_realize_closures()
            .times(1)
            .withf(|_, _, builder, _| {
                builder
                    .map(|builder| builder.target_host == "buildy")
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
            target_host: "buildy".to_string(),
            profile: SshProfile::new("builder", 22),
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
            .returning(|_, requests, _, _| {
                Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Ok(realized(&request.target, "/nix/store/batch")),
                    })
                    .collect())
            });

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let hosts = vec![
            HostEntity::new("a", "a", true),
            HostEntity::new("b", "b", true),
            HostEntity::new("c", "c", true),
        ];

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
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
                    && requests[0]
                        .declared
                        .as_ref()
                        .map(|declared| {
                            declared.out_path.as_path() == Path::new("/nix/store/declared")
                        })
                        .unwrap_or(false)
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
                            result: Ok(RealizedClosure {
                                target: request.target.clone(),
                                path,
                            }),
                        }
                    })
                    .collect())
            });

        let mut local = MockFakeDeployer::new();
        local
            .expect_deploy_and_activate()
            .times(1)
            .withf(|_, _, closure, _, _| closure == Path::new("/nix/store/declared"))
            .returning(|_, _, _, _, _| Ok(DeploymentReport::healthy()));

        let ctx = ctx_with_batch(eval, local, MockFakeDeployer::new());
        let host = HostEntity::new("jello", "jello-machine", true);
        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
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
            .returning(|_, requests, _, _| {
                Ok(requests
                    .iter()
                    .map(|request| TargetResult {
                        target: request.target.clone(),
                        result: Ok(realized(&request.target, "/nix/store/remote")),
                    })
                    .collect())
            });

        let ctx = ctx_with_batch(eval, MockFakeDeployer::new(), MockFakeDeployer::new());
        let first = BuilderHost {
            target_host: "builder-a".to_string(),
            profile: SshProfile::new("builder", 22),
        };
        let second = BuilderHost {
            target_host: "builder-b".to_string(),
            profile: SshProfile::new("builder", 22),
        };
        let hosts = [("a", first.clone()), ("b", second.clone()), ("c", first)];

        let targets = hosts
            .into_iter()
            .map(|(name, builder)| {
                DeploymentTarget::new(
                    HostEntity::new(name, name, true),
                    None,
                    BuildPlacement::Remote(builder),
                )
            })
            .collect();

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
            .execute_targets(
                targets,
                options_with(DeploymentAction::Build),
                Path::new("/tmp/flake"),
            )
            .await
            .unwrap();

        assert_eq!(summary.outcomes.len(), 3);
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

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
            .execute(vec![host], options, Path::new("/tmp/flake"))
            .await
            .unwrap();

        assert_eq!(summary.outcomes[0].state, DeploymentState::Failed);
        assert!(!summary.outcomes[0].ok);
        assert!(
            summary.outcomes[0].failure.is_some(),
            "the build error must be visible"
        );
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

        let use_case = DeployFleetUseCase::new(ctx);
        let summary = use_case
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
}
