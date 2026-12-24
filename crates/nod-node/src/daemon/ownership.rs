//! Daemon ownership preflight (P3).
//!
//! Runs during daemon startup after the socket is bound and served in the
//! `starting` lifecycle, before the runtime becomes `running`. It fails closed
//! when fleet discovery fails or the runtime scope conflicts with the fleet's
//! declared daemon ownership.

use std::path::Path;

use nod_application::context::AppContext;
use nod_domain::control::ScopeSummary;
use nod_domain::daemon_ownership::{ownership_conflicts, scope_equals, DeclaredDaemon};
use nod_domain::errors::NodError;
use nod_domain::host::HostEntity;
use nod_domain::watch::SyncOptions;

/// The actual scope the daemon runtime owns, derived from its sync options.
pub fn actual_scope(options: &SyncOptions) -> ScopeSummary {
    ScopeSummary {
        targets: options.targets.clone(),
        all: options.all,
        tag: options.tag.clone(),
        role: options.role.clone(),
    }
}

/// Checks a resolved fleet inventory against the daemon's actual runtime
/// scope. Pure and deterministic for tests.
pub fn check_declared(
    hosts: &[HostEntity],
    self_host: &str,
    actual_scope: &ScopeSummary,
) -> Result<(), NodError> {
    let declared: Vec<DeclaredDaemon> = hosts.iter().map(DeclaredDaemon::from_host).collect();

    let self_scope = declared
        .iter()
        .find(|daemon| daemon.host == self_host)
        .and_then(|daemon| daemon.scope.as_ref());
    match self_scope {
        Some(scope) if scope_equals(scope, actual_scope) => {}
        Some(_) => {
            return Err(NodError::ownership(
                "ownership.scope_mismatch",
                format!(
                    "declared GitOps scope on self host '{}' differs from the runtime scope",
                    self_host
                ),
                Vec::new(),
            ));
        }
        None => {
            return Err(NodError::ownership(
                "ownership.scope_mismatch",
                format!(
                    "self host '{}' does not declare a GitOps scope for this worker",
                    self_host
                ),
                Vec::new(),
            ));
        }
    }

    let conflicts = ownership_conflicts(&declared, self_host, actual_scope);
    if !conflicts.is_empty() {
        let mut hosts: Vec<String> = conflicts
            .iter()
            .flat_map(|conflict| conflict.hosts.iter().cloned())
            .filter(|host| host != self_host)
            .collect();
        hosts.sort();
        hosts.dedup();
        return Err(NodError::ownership(
            "ownership.overlap",
            format!(
                "GitOps scope on '{}' may overlap declared GitOps scope(s): {}",
                self_host,
                hosts.join(", ")
            ),
            hosts,
        ));
    }
    Ok(())
}

/// Discovers the fleet and enforces ownership before the daemon starts.
pub async fn preflight(
    ctx: &AppContext,
    flake_path: &Path,
    options: &SyncOptions,
) -> Result<(), NodError> {
    let hosts = ctx
        .evaluator()
        .discover_hosts_strict(flake_path, options.verbose)
        .await
        .map_err(|error| {
            NodError::config(format!(
                "ownership preflight failed: cannot discover fleet hosts: {error}"
            ))
        })?;
    let self_host = hosts
        .iter()
        .find(|host| host.is_self)
        .map(|host| host.name.clone())
        .unwrap_or_else(|| {
            hostname::get()
                .map(|host| host.to_string_lossy().to_string())
                .unwrap_or_default()
        });
    check_declared(&hosts, &self_host, &actual_scope(options))
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use nod_domain::host::BuilderHost;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn host(
        name: &str,
        enable: bool,
        targets: &[&str],
        all: bool,
        tag: Option<&str>,
        role: Option<&str>,
    ) -> HostEntity {
        let mut host = HostEntity::new(name, "10.0.0.1", false);
        host.nod_config.daemon.enable = enable;
        host.nod_config.node = Some(nod_domain::node_config::NodeConfig {
            gitops: Some(nod_domain::node_config::GitOpsConfig {
                targets: targets.iter().map(|value| value.to_string()).collect(),
                all,
                tag: tag.map(str::to_string),
                role: role.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        });
        host
    }

    fn runtime_only_host(name: &str, enable: bool) -> HostEntity {
        let mut host = HostEntity::new(name, "10.0.0.1", false);
        host.nod_config.daemon.enable = enable;
        host
    }

    fn scope(targets: &[&str], all: bool, tag: Option<&str>, role: Option<&str>) -> ScopeSummary {
        ScopeSummary {
            targets: targets.iter().map(|value| value.to_string()).collect(),
            all,
            tag: tag.map(str::to_string),
            role: role.map(str::to_string),
        }
    }

    #[test]
    fn self_declared_scope_mismatch_is_refused_with_stable_code() {
        let hosts = vec![host("self", true, &["web-01"], false, None, None)];
        let error =
            check_declared(&hosts, "self", &scope(&["db-01"], false, None, None)).unwrap_err();
        match error {
            NodError::Refused { code, hosts, .. } => {
                assert_eq!(code, "ownership.scope_mismatch");
                assert!(hosts.is_empty());
            }
            other => panic!("expected ownership refusal, got {other:?}"),
        }
    }

    #[test]
    fn matching_self_scope_and_disjoint_or_runtime_only_others_pass() {
        let hosts = vec![
            host("self", true, &["web-01"], false, Some("prod"), None),
            host("other", true, &["db-01"], false, None, None),
            runtime_only_host("builder", true),
        ];
        check_declared(
            &hosts,
            "self",
            &scope(&["web-01"], false, Some("prod"), None),
        )
        .unwrap();
    }

    #[test]
    fn undeclared_self_is_refused_for_a_gitops_worker() {
        let hosts = vec![runtime_only_host("self", true)];
        let error =
            check_declared(&hosts, "self", &scope(&["web-01"], false, None, None)).unwrap_err();
        assert!(
            matches!(error, NodError::Refused { code, .. } if code == "ownership.scope_mismatch")
        );
    }

    #[test]
    fn overlap_with_another_declared_daemon_is_refused_with_hosts_details() {
        let hosts = vec![
            host("self", true, &["web-01"], false, None, None),
            host("other", true, &["web-*"], false, None, None),
            host("third", true, &["web-01"], false, None, None),
        ];
        let error =
            check_declared(&hosts, "self", &scope(&["web-01"], false, None, None)).unwrap_err();
        match error {
            NodError::Refused { code, hosts, .. } => {
                assert_eq!(code, "ownership.overlap");
                assert_eq!(hosts, vec!["other", "third"]);
            }
            other => panic!("expected ownership refusal, got {other:?}"),
        }
    }

    #[test]
    fn undeclared_self_is_refused_before_overlap_checks() {
        let hosts = vec![host("other", true, &["web-01"], false, None, None)];
        let error =
            check_declared(&hosts, "self", &scope(&["web-01"], false, None, None)).unwrap_err();
        assert!(
            matches!(error, NodError::Refused { code, .. } if code == "ownership.scope_mismatch")
        );
    }

    #[test]
    fn actual_scope_mirrors_sync_options() {
        let options = SyncOptions {
            targets: vec!["web-*".into()],
            all: false,
            tag: Some("prod".into()),
            role: Some("server".into()),
            ..Default::default()
        };
        assert_eq!(
            actual_scope(&options),
            scope(&["web-*"], false, Some("prod"), Some("server"))
        );
    }

    struct FailingEvaluator;

    #[async_trait]
    impl EvaluatorPort for FailingEvaluator {
        async fn discover_hosts(&self, _: &Path, _: bool) -> Result<Vec<HostEntity>, NodError> {
            Err(NodError::evaluation("eval boom"))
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
    }

    struct NoopDeployer;

    #[async_trait]
    impl DeployerPort for NoopDeployer {
        async fn check_reachability(&self, _: &HostEntity) -> Result<bool, NodError> {
            Err(NodError::internal("not used"))
        }

        async fn current_closure(&self, _: &HostEntity) -> Result<Option<PathBuf>, NodError> {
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

    #[tokio::test]
    async fn discovery_failure_fails_closed_with_a_clear_config_error() {
        let ctx = AppContext::new(
            Arc::new(FailingEvaluator),
            Arc::new(NoopDeployer),
            Arc::new(NoopDeployer),
        );
        let error = preflight(&ctx, Path::new("/flake"), &SyncOptions::default())
            .await
            .unwrap_err();
        match error {
            NodError::Config { detail } => {
                assert!(detail.contains("ownership preflight failed"), "{detail}");
                assert!(detail.contains("eval boom"), "{detail}");
            }
            other => panic!("expected config error, got {other:?}"),
        }
    }
}
