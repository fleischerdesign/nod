//! `nod rollback` command: revert a host to its previous known-good generation.

use colored::Colorize;
use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::rollback_host_with_approval;
use crate::application::operations::OperationsContext;
use crate::application::selection::{DefaultScope, TargetAxes, TargetRequirement};
use crate::commands::output::OutputOptions;
use crate::commands::targets;

#[allow(clippy::too_many_arguments)]
pub async fn execute(
    ctx: AppContext,
    target: Option<&str>,
    flake_path: &Path,
    output: &OutputOptions,
    verbose: bool,
    tag: Option<&str>,
    role: Option<&str>,
    all: bool,
    approval_id: Option<&str>,
) -> Result<(), ApiError> {
    let evaluator = ctx.evaluator();
    let hosts = evaluator.discover_hosts_strict(flake_path, verbose).await?;
    let local_hostname = hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_default();
    let resolved = targets::select(
        hosts,
        &local_hostname,
        TargetAxes {
            target,
            tag,
            role,
            all,
            scope: DefaultScope::Local,
        },
        TargetRequirement::Closure,
        "rollback",
    );
    let host = targets::select_one(
        resolved,
        &local_hostname,
        TargetAxes {
            target: None,
            tag: None,
            role: None,
            all: false,
            scope: DefaultScope::Local,
        },
        TargetRequirement::Closure,
        "rollback",
    )?;

    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path).with_verbose(verbose);
    if !output.is_machine() {
        println!(
            "{}",
            format!("> Rolling back {}", host.name).bold().yellow()
        );
    }
    let result = rollback_host_with_approval(&op_ctx, &host, approval_id).await?;
    if output.is_machine() {
        output.emit_success(CapabilityId::RollbackApply.as_str(), &result)?;
    } else {
        println!(
            "  {}",
            format!("✓ Rollback of {} completed successfully.", result.host).green()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::options::{ColorChoice, LogFormat};
    use crate::domain::errors::NodError;
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::{BuilderHost, HostEntity, SshProfile};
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

    fn output() -> OutputOptions {
        OutputOptions::from_flags(
            false,
            false,
            ColorChoice::Never,
            LogFormat::Text,
            false,
            true,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn rollback_rejects_multi_match_fleet() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts().returning(|_, _| {
            Ok(vec![
                HostEntity::new("web-01", "10.0.0.1", false),
                HostEntity::new("web-02", "10.0.0.2", false),
            ])
        });

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        );

        let err = execute(
            ctx,
            Some("web-*"),
            Path::new("."),
            &output(),
            false,
            None,
            None,
            false,
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.body.kind,
            crate::application::contract::ErrorKind::Config
        );
    }

    #[tokio::test]
    async fn rollback_single_host_succeeds() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("rollins", "100.126.5.72", true)]));

        let mut local = MockFakeDeployer::new();
        local.expect_rollback().returning(|_, _| Ok(()));

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(local),
            Arc::new(MockFakeDeployer::new()),
        );

        let res = execute(
            ctx,
            Some("rollins"),
            Path::new("."),
            &output(),
            false,
            None,
            None,
            false,
            None,
        )
        .await;
        assert!(res.is_ok());
    }
}
