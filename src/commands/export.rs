//! `nod export` command: export fleet inventory to Ansible, Prometheus or JSON (ADR-020).

use std::path::Path;
use std::sync::Arc;

use crate::application::context::AppContext;
use crate::application::use_cases::export_inventory::ExportInventoryUseCase;
use crate::domain::errors::NodError;
use crate::domain::topology::FormatId;

pub async fn execute(
    ctx: AppContext,
    flake_path: &Path,
    format: FormatId,
    verbose: bool,
) -> Result<(), NodError> {
    let use_case = ExportInventoryUseCase::new(Arc::new(ctx));
    let exported = use_case.execute(flake_path, format, verbose).await?;
    println!("{exported}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::HostEntity;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use async_trait::async_trait;
    use mockall::mock;
    use std::path::PathBuf;

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a crate::domain::host::BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
        }
    }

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

    #[tokio::test]
    async fn export_command_executes_successfully() {
        let mut eval = MockFakeEvaluator::new();
        eval.expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("yorke", "127.0.0.1", true)]));

        let ctx = AppContext::new(
            Arc::new(eval),
            Arc::new(MockFakeDeployer::new()),
            Arc::new(MockFakeDeployer::new()),
        )
        .with_topology_renderer(Arc::new(
            crate::infrastructure::topology_render::TopologyRendererRegistry::new(),
        ));

        let res = execute(
            ctx,
            Path::new("."),
            FormatId::parse("ansible").unwrap(),
            false,
        )
        .await;
        assert!(res.is_ok());
    }
}
