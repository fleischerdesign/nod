//! Shared execution pipeline for fleet deployment lifecycle commands
//! (`switch`, `test`, `boot`).

use std::path::Path;
use std::sync::Arc;

use crate::application::catalog::CapabilityId;
use crate::application::context::AppContext;
use crate::application::contract::ApiError;
use crate::application::operations::fleet::{deploy_apply_inner, DeployApplyInput};
use crate::application::operations::{OperationsContext, TargetScope};
use crate::commands::output::OutputOptions;
use crate::domain::deployment::DeploymentState;
use crate::domain::errors::NodError;
use crate::domain::plan::{DeploymentAction, RolloutStrategy};

/// Input parameters for a lifecycle deployment command.
#[derive(Debug, Clone)]
pub struct LifecycleParams<'a> {
    pub target: Option<&'a str>,
    pub tag: Option<&'a str>,
    pub role: Option<&'a str>,
    pub all: bool,
    pub dry_run: bool,
    pub concurrency: usize,
    pub strategy: &'a str,
    pub batch_size: usize,
    pub fail_fast: bool,
    pub auto_rollback: bool,
    pub plan_hash: Option<&'a str>,
    pub approval_id: Option<&'a str>,
    pub canary_hold_secs: u64,
    pub require_canary_healthy: bool,
    pub verbose: bool,
    pub quiet: bool,
}

/// Executes a standard deployment lifecycle use case across resolved targets (ADR-010, ADR-013).
pub async fn execute_lifecycle(
    ctx: AppContext,
    flake_path: &Path,
    action: DeploymentAction,
    params: LifecycleParams<'_>,
    output: &OutputOptions,
) -> Result<(), ApiError> {
    if params.concurrency == 0 {
        return Err(ApiError::from(NodError::config(
            "--concurrency must be at least 1",
        )));
    }
    let fleet_action = match action {
        DeploymentAction::Switch | DeploymentAction::Test | DeploymentAction::Boot => action,
        other => {
            return Err(ApiError::from(NodError::config(format!(
                "unsupported deployment action '{}'",
                other.to_str()
            ))))
        }
    };
    let strategy = RolloutStrategy::parse(params.strategy).ok_or_else(|| {
        ApiError::from(NodError::config(format!(
            "unknown rollout strategy '{}'",
            params.strategy
        )))
    })?;

    let mut scope = TargetScope {
        target: params.target.map(str::to_string),
        tag: params.tag.map(str::to_string),
        role: params.role.map(str::to_string),
        all: params.all,
    };
    if scope.is_empty() {
        scope = TargetScope::from_host("local");
    }

    let op_ctx = OperationsContext::new(Arc::new(ctx), flake_path).with_verbose(params.verbose);
    let input = DeployApplyInput {
        scope,
        action: Some(fleet_action),
        strategy: Some(strategy),
        batch_size: Some(params.batch_size),
        concurrency: Some(params.concurrency),
        fail_fast: Some(params.fail_fast),
        auto_rollback: Some(params.auto_rollback),
        plan_hash: params.plan_hash.map(str::to_string),
        approval_id: params.approval_id.map(str::to_string),
        canary_hold_secs: params.canary_hold_secs,
        require_canary_healthy: params.require_canary_healthy,
    };
    let (result, error) = deploy_apply_inner(&op_ctx, input, params.dry_run).await?;

    if output.is_machine() {
        if let Some(error) = error {
            return Err(error
                .with_details(serde_json::to_value(&result).unwrap_or(serde_json::Value::Null)));
        }
        output.emit_success(CapabilityId::DeployApply.as_str(), &result)?;
        return Ok(());
    }

    if !params.quiet {
        render_summary(&result);
    }
    if let Some(error) = error {
        return Err(error);
    }
    Ok(())
}

fn render_summary(result: &crate::application::operations::fleet::DeploymentOutput) {
    use colored::Colorize;
    let mut succeeded = 0usize;
    let mut rolled_back = 0usize;
    let mut failed = 0usize;
    for outcome in &result.outcomes {
        let label = format!("[{}]", outcome.state.to_str());
        let colored = if outcome.ok {
            label.green()
        } else {
            label.red()
        };
        println!("  {} {}", outcome.host.bold(), colored);
        if let Some(failure) = outcome.failure.as_deref() {
            println!("      {}", failure.red().dimmed());
        }
        match outcome.state {
            DeploymentState::Completed => succeeded += 1,
            DeploymentState::RolledBack => rolled_back += 1,
            _ if !outcome.ok => failed += 1,
            _ => {}
        }
    }
    println!(
        "\n  {}",
        format!(
            "{} succeeded, {} rolled back, {} failed (aborted: {})",
            succeeded, rolled_back, failed, result.aborted
        )
        .dimmed()
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::output::OutputOptions;
    use crate::config::options::{ColorChoice, LogFormat};
    use crate::domain::config::{FleetDefaults, HostOverrides};
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::HostEntity;
    use crate::domain::ports::config_store::ConfigStorePort;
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
            async fn current_closure(&self, host: &HostEntity) -> Result<Option<PathBuf>, NodError>;
            async fn deploy_and_activate(&self, host: &HostEntity, closure: &Path, action: &str, verbose: bool) -> Result<DeploymentReport, NodError>;
            async fn rollback(&self, host: &HostEntity) -> Result<(), NodError>;
        }
    }

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a crate::domain::host::BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

    mock! {
        FakeConfigStore {}
        #[async_trait]
        impl ConfigStorePort for FakeConfigStore {
            async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError>;
            async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError>;
            async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError>;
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

    fn dummy_params<'a>() -> LifecycleParams<'a> {
        LifecycleParams {
            target: None,
            tag: None,
            role: None,
            all: false,
            dry_run: false,
            concurrency: 4,
            strategy: "batch",
            batch_size: 0,
            fail_fast: false,
            auto_rollback: false,
            plan_hash: None,
            approval_id: None,
            canary_hold_secs: 0,
            require_canary_healthy: false,
            verbose: false,
            quiet: true,
        }
    }

    fn test_ctx(
        eval: MockFakeEvaluator,
        local: MockFakeDeployer,
        remote: MockFakeDeployer,
        store: MockFakeConfigStore,
    ) -> AppContext {
        AppContext::new(Arc::new(eval), Arc::new(local), Arc::new(remote))
            .with_config_store(Arc::new(store))
    }

    #[tokio::test]
    async fn lifecycle_rejects_zero_concurrency() {
        let ctx = test_ctx(
            MockFakeEvaluator::new(),
            MockFakeDeployer::new(),
            MockFakeDeployer::new(),
            MockFakeConfigStore::new(),
        );
        let mut params = dummy_params();
        params.concurrency = 0;

        let err = execute_lifecycle(
            ctx,
            Path::new("."),
            DeploymentAction::Switch,
            params,
            &output(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.body.kind,
            crate::application::contract::ErrorKind::Config
        );
        assert!(err.to_string().contains("--concurrency must be at least 1"));
    }

    #[tokio::test]
    async fn lifecycle_rejects_unknown_strategy() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_host_overrides()
            .returning(|_| Ok(HostOverrides::default()));
        let ctx = test_ctx(
            eval,
            MockFakeDeployer::new(),
            MockFakeDeployer::new(),
            store,
        );
        let mut params = dummy_params();
        params.strategy = "nonexistent-strategy";

        let err = execute_lifecycle(
            ctx,
            Path::new("."),
            DeploymentAction::Switch,
            params,
            &output(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.body.kind,
            crate::application::contract::ErrorKind::Config
        );
        assert!(err.to_string().contains("unknown rollout strategy"));
    }

    #[tokio::test]
    async fn lifecycle_unmatched_target_returns_error() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "127.0.0.1", false)]));

        let ctx = test_ctx(
            eval,
            MockFakeDeployer::new(),
            MockFakeDeployer::new(),
            MockFakeConfigStore::new(),
        );
        let mut params = dummy_params();
        params.target = Some("nonexistent_host");

        let err = execute_lifecycle(
            ctx,
            Path::new("."),
            DeploymentAction::Switch,
            params,
            &output(),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.body.kind,
            crate::application::contract::ErrorKind::NotFound
        );
        assert!(err.to_string().contains("no hosts matched"));
    }

    #[tokio::test]
    async fn lifecycle_happy_path_runs_deploy() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("jello", "jello-machine", true)]));
        eval.expect_build_toplevel()
            .returning(|_, _, _, _, _| Ok(PathBuf::from("/nix/store/test-system")));

        let mut local = MockFakeDeployer::new();
        local.expect_check_reachability().returning(|_| Ok(true));
        local
            .expect_deploy_and_activate()
            .returning(|_, _, _, _| Ok(DeploymentReport::healthy()));

        let mut store = MockFakeConfigStore::new();
        store.expect_apply_to().returning(Ok);
        store
            .expect_host_overrides()
            .returning(|_| Ok(HostOverrides::default()));

        let ctx = test_ctx(eval, local, MockFakeDeployer::new(), store);
        let mut params = dummy_params();
        params.target = Some("jello");

        let res = execute_lifecycle(
            ctx,
            Path::new("."),
            DeploymentAction::Switch,
            params,
            &output(),
        )
        .await;
        assert!(res.is_ok());
    }
}
