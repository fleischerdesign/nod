//! Shared host inspection for reconciliation and status (ADR-028, ADR-071).
//!
//! One sweep answers three questions per host - did it answer, what closure
//! does it declare, and what does it run - so the reconciler, the status
//! command and `--plan` cannot drift apart in what they consider drift.
//!
//! Inspection resolves closures, it never builds them. A status query or a
//! dry run therefore costs one batch evaluation, not a fleet-wide build; the
//! deployment phase realizes only the closures that actually drifted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use crate::concurrency::elapsed_ms;
use crate::context::AppContext;
use nod_domain::closure::{ClosureRequest, Declared, TargetResult};
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::sync::ProbePolicy;

/// Whether a host answered the reachability probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reachability {
    /// The host answered.
    Reachable,
    /// The host did not answer; the optional detail explains why the probe
    /// itself failed (as opposed to answering "not reachable").
    Unreachable { detail: Option<String> },
    /// The host answers but refuses us: a wrong key or a changed host key.
    /// Reported apart from an outage because it needs an operator, not time.
    Misconfigured { detail: String },
    /// Not probed: the retry for a known outage is not due yet.
    Deferred { reason: String },
}

/// One host's observed state during a sweep.
#[derive(Debug, Clone)]
pub struct HostInspection {
    /// The inspected host.
    pub host: HostEntity,
    /// Reachability verdict.
    pub reachability: Reachability,
    /// The closure the flake declares, evaluated but not built.
    pub declared: Declared,
    /// The live closure, when the host answered.
    pub current: Option<PathBuf>,
    /// Wall-clock duration of this inspection in milliseconds, when measured.
    pub duration_ms: Option<u64>,
}

impl HostInspection {
    /// `true` when the host did not answer.
    pub fn is_unreachable(&self) -> bool {
        matches!(
            self.reachability,
            Reachability::Unreachable { .. }
                | Reachability::Misconfigured { .. }
                | Reachability::Deferred { .. }
        )
    }

    /// `true` when the declared closure differs from the live one.
    ///
    /// An unreachable host, an unresolved declaration and a failed evaluation
    /// are never "drifted": each is unknown in its own way, which is a
    /// different statement and must stay distinguishable in reports.
    pub fn drifted(&self) -> bool {
        if self.is_unreachable() {
            return false;
        }
        match (&self.declared, &self.current) {
            (Declared::Closure(declared), Some(current)) => declared.out_path != *current,
            (Declared::Closure(_), None) => true,
            _ => false,
        }
    }
}

/// Inspects every host: probe, resolve the declared closure, read the live one.
///
/// Probes and live-closure reads run concurrently under `concurrency`; the
/// declared closures of all reachable hosts are resolved in one evaluator call
/// and results are sorted by host name, so output order never depends on
/// completion order. A per-host failure is carried on that host's inspection;
/// only a failure that belongs to no host is reported to every affected host.
pub async fn inspect_hosts(
    ctx: &Arc<AppContext>,
    flake_path: &Path,
    hosts: Vec<HostEntity>,
    concurrency: usize,
    verbose: bool,
    policy: &ProbePolicy,
) -> Result<Vec<HostInspection>, NodError> {
    let permits = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    let mut tasks: tokio::task::JoinSet<Result<HostInspection, NodError>> =
        tokio::task::JoinSet::new();

    for host in hosts {
        let ctx = ctx.clone();
        let permits = permits.clone();
        let policy = policy.clone();
        tasks.spawn(async move {
            let _permit = permits.acquire().await.ok();
            let started = Instant::now();
            let result: Result<HostInspection, NodError> = async {
                // A host whose retry is not due is not probed at all: an offline
                // laptop must not cost one transport timeout per cycle.
                if let Some(reason) = policy.reason(&host.name) {
                    return Ok(HostInspection {
                        host,
                        reachability: Reachability::Deferred {
                            reason: reason.to_string(),
                        },
                        declared: Declared::Unknown,
                        current: None,
                        duration_ms: None,
                    });
                }

                let deployer = ctx.deployer_for(&host);
                let reachability = match deployer.check_reachability(&host).await {
                    Ok(true) => Reachability::Reachable,
                    Ok(false) => Reachability::Unreachable { detail: None },
                    Err(error) => classify_probe_error(error),
                };
                Ok(HostInspection {
                    host,
                    reachability,
                    declared: Declared::Unknown,
                    current: None,
                    duration_ms: None,
                })
            }
            .await;
            let mut inspection = result?;
            if inspection.duration_ms.is_none() {
                inspection.duration_ms = Some(elapsed_ms(started));
            }
            Ok(inspection)
        });
    }

    let mut inspections = Vec::new();
    while let Some(joined) = tasks.join_next().await {
        let inspection = joined
            .map_err(|error| NodError::internal(format!("inspection task failed: {error}")))??;
        inspections.push(inspection);
    }
    inspections.sort_by(|left, right| left.host.name.cmp(&right.host.name));

    // Resolve every reachable host's declaration in one evaluator call. A
    // host that declares nothing (an inventory target) has nothing to resolve.
    let requests = inspections
        .iter()
        .filter(|inspection| {
            matches!(inspection.reachability, Reachability::Reachable)
                && inspection.host.closure_attr.is_some()
        })
        .map(|inspection| ClosureRequest::for_host(&inspection.host, None))
        .collect::<Vec<_>>();

    // Reading the live closure is independent of evaluation, so both run at
    // the same time: the batch evaluation warms up while the probes read.
    let mut current_tasks = tokio::task::JoinSet::new();
    for inspection in &inspections {
        if !matches!(inspection.reachability, Reachability::Reachable) {
            continue;
        }
        let ctx = ctx.clone();
        let host = inspection.host.clone();
        let permits = permits.clone();
        current_tasks.spawn(async move {
            let _permit = permits.acquire().await.ok();
            let result = ctx.deployer_for(&host).current_closure(&host).await;
            (host.name, result)
        });
    }

    let resolution = if requests.is_empty() {
        Ok(Vec::new())
    } else {
        ctx.resolve_closures(flake_path, &requests, verbose).await
    };
    let mut declared = HashMap::with_capacity(requests.len());
    match resolution {
        Ok(results) => {
            for TargetResult { target, result } in results {
                declared.insert(
                    target,
                    match result {
                        Ok(closure) => Declared::Closure(closure),
                        Err(error) => Declared::Failed(error),
                    },
                );
            }
        }
        Err(error) => {
            for request in &requests {
                declared.insert(request.target.clone(), Declared::Failed(error.clone()));
            }
        }
    }
    for request in &requests {
        declared.entry(request.target.clone()).or_insert_with(|| {
            Declared::Failed(NodError::internal(format!(
                "closure resolution returned no result for '{}'",
                request.target
            )))
        });
    }

    let mut current = HashMap::with_capacity(current_tasks.len());
    while let Some(joined) = current_tasks.join_next().await {
        let (name, result) = joined
            .map_err(|error| NodError::internal(format!("inspection task failed: {error}")))?;
        current.insert(name, result);
    }

    for inspection in &mut inspections {
        if !matches!(inspection.reachability, Reachability::Reachable) {
            continue;
        }
        if let Some(declared) = declared.remove(&inspection.host.name) {
            inspection.declared = declared;
        }
        match current.remove(&inspection.host.name) {
            Some(Ok(current)) => inspection.current = current,
            Some(Err(error)) => {
                // The host answered the probe but its live closure could not
                // be read. That is "unknown", not "drifted": reporting a
                // permission or transport failure as drift would make the
                // status lie about the fleet.
                inspection.reachability = classify_probe_error(error);
            }
            None => {}
        }
    }

    Ok(inspections)
}

/// Maps a failed probe to a verdict.
///
/// Authentication failures are separated from outages by type, not by
/// matching stderr: a host that refuses our key is a configuration defect an
/// operator must see, while a silent host is usually just off.
fn classify_probe_error(error: NodError) -> Reachability {
    match error {
        NodError::Auth { detail } => Reachability::Misconfigured { detail },
        other => Reachability::Unreachable {
            detail: Some(other.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::closure::DeclaredClosure;
    use nod_domain::health::{DeploymentReport, HealthVerdict};
    use nod_domain::host::BuilderHost;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::PathBuf;

    mock! {
        Evaluator {}
        #[async_trait]
        impl EvaluatorPort for Evaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, closure_attr: Option<String>, builder: Option<&'a BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
            async fn resolve_closures(&self, flake_path: &Path, requests: &[ClosureRequest], verbose: bool) -> Result<Vec<TargetResult<DeclaredClosure>>, NodError>;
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
            async fn observe_health(&self, host: &HostEntity) -> Result<HealthVerdict, NodError>;
        }
    }

    fn declaration(target: &str, out: &str) -> Declared {
        Declared::Closure(DeclaredClosure {
            target: target.to_string(),
            drv_path: PathBuf::from(format!("/nix/store/{target}.drv")),
            out_path: PathBuf::from(out),
        })
    }

    fn inspection(declared: Declared, current: Option<&str>) -> HostInspection {
        HostInspection {
            host: HostEntity::new("atlas", "10.0.0.8", false),
            reachability: Reachability::Reachable,
            declared,
            current: current.map(PathBuf::from),
            duration_ms: None,
        }
    }

    #[tokio::test]
    async fn one_sweep_resolves_all_hosts_in_a_single_call_and_never_builds() {
        let mut evaluator = MockEvaluator::new();
        evaluator
            .expect_resolve_closures()
            .times(1)
            .withf(|_, requests, _| requests.len() == 2)
            .returning(|_, requests, _| {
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
            });
        evaluator.expect_build_toplevel().times(0);

        let mut deployer = MockDeployer::new();
        deployer
            .expect_check_reachability()
            .times(2)
            .returning(|_| Ok(true));
        deployer
            .expect_current_closure()
            .times(2)
            .returning(|_| Ok(Some(PathBuf::from("/nix/store/old"))));

        let ctx = Arc::new(AppContext::new(
            Arc::new(evaluator),
            Arc::new(deployer),
            Arc::new(MockDeployer::new()),
        ));
        let hosts = vec![
            HostEntity::new("atlas", "atlas", true),
            HostEntity::new("juno", "juno", true),
        ];

        let inspections = inspect_hosts(
            &ctx,
            Path::new("/flake"),
            hosts,
            2,
            false,
            &ProbePolicy::probe_all(),
        )
        .await
        .unwrap();

        assert_eq!(inspections.len(), 2);
        assert!(inspections.iter().all(|inspection| inspection.drifted()));
    }

    #[test]
    fn drift_compares_the_declared_output_with_current() {
        assert!(!inspection(declaration("atlas", "/a"), Some("/a")).drifted());
        assert!(inspection(declaration("atlas", "/b"), Some("/a")).drifted());
    }

    #[test]
    fn a_missing_live_closure_counts_as_drift() {
        assert!(inspection(declaration("atlas", "/b"), None).drifted());
    }

    #[test]
    fn an_unresolved_declaration_is_not_drift() {
        assert!(!inspection(Declared::Unknown, Some("/a")).drifted());
        assert!(!inspection(Declared::Unknown, None).drifted());
    }

    #[test]
    fn a_failed_resolution_is_not_drift() {
        let failed = Declared::Failed(NodError::evaluation("broken flake"));
        assert!(!inspection(failed, Some("/a")).drifted());
    }

    #[test]
    fn a_refused_credential_is_not_an_outage() {
        let verdict = classify_probe_error(NodError::auth("Permission denied (publickey)"));
        assert!(
            matches!(verdict, Reachability::Misconfigured { .. }),
            "a wrong key needs an operator, not a retry"
        );
    }

    #[test]
    fn a_transport_failure_is_an_outage() {
        let verdict = classify_probe_error(NodError::deployment("connection timed out"));
        assert!(matches!(verdict, Reachability::Unreachable { .. }));
    }

    #[test]
    fn unreachable_is_not_drift() {
        let unreachable = HostInspection {
            host: HostEntity::new("atlas", "10.0.0.8", false),
            reachability: Reachability::Unreachable { detail: None },
            declared: declaration("atlas", "/b"),
            current: None,
            duration_ms: None,
        };
        assert!(unreachable.is_unreachable());
        assert!(!unreachable.drifted());
    }
}
