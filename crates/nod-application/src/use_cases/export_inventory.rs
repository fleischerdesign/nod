//! `ExportInventoryUseCase`: export fleet inventory to Ansible, Prometheus or JSON (ADR-020).

use std::path::Path;
use std::sync::Arc;

use crate::context::AppContext;
use nod_domain::errors::NodError;
use nod_domain::topology::{FleetNode, FleetTopology, FormatId};

/// Use case that exports the discovered fleet to standard configuration formats.
pub struct ExportInventoryUseCase {
    ctx: Arc<AppContext>,
}

impl ExportInventoryUseCase {
    pub fn new(ctx: Arc<AppContext>) -> Self {
        Self { ctx }
    }

    pub async fn execute(
        &self,
        flake_path: &Path,
        format: FormatId,
        verbose: bool,
    ) -> Result<String, NodError> {
        let evaluator = self.ctx.evaluator();
        let hosts = evaluator
            .discover_hosts_degraded(flake_path, verbose)
            .await?;

        let nodes: Vec<FleetNode> = hosts
            .into_iter()
            .map(|h| FleetNode {
                name: h.name,
                target_host: h.peer_endpoint,
                tags: h.tags,
                roles: h.roles.clone(),
                system: None,
                is_self: h.is_self,
            })
            .collect();

        let topology = FleetTopology {
            nodes,
            flake_uri: flake_path.display().to_string(),
        };

        self.ctx.topology_renderer()?.render(&format, &topology)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::HostEntity;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::PathBuf;

    struct FakeRenderer;

    impl nod_domain::ports::topology_renderer::TopologyRendererPort for FakeRenderer {
        fn render(
            &self,
            format: &nod_domain::topology::FormatId,
            topology: &nod_domain::topology::FleetTopology,
        ) -> Result<String, NodError> {
            Ok(match format.as_str() {
                "mermaid" => format!(
                    "graph TD\n{}",
                    topology
                        .nodes
                        .iter()
                        .map(|node| node.name.clone())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
                "ansible" => topology
                    .nodes
                    .iter()
                    .map(|node| {
                        format!(
                            "{}:\n      ansible_host: \"{}\"",
                            node.name, node.target_host
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                other => format!("{other}:{}", topology.nodes.len()),
            })
        }

        fn formats(&self) -> Vec<String> {
            vec!["mermaid".into(), "ansible".into()]
        }
    }

    mock! {
        FakeEvaluator {}
        #[async_trait]
        impl EvaluatorPort for FakeEvaluator {
            async fn discover_hosts(&self, flake_path: &Path, verbose: bool) -> Result<Vec<HostEntity>, NodError>;
            async fn build_toplevel<'a>(&self, flake_path: &Path, host_name: &str, _closure_attr: Option<String>, builder: Option<&'a nod_domain::host::BuilderHost>, verbose: bool) -> Result<PathBuf, NodError>;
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
    async fn export_inventory_generates_ansible_yaml() {
        let mut eval_mock = MockFakeEvaluator::new();
        eval_mock
            .expect_discover_hosts()
            .returning(|_, _| Ok(vec![HostEntity::new("yorke", "127.0.0.1", true)]));

        let ctx = Arc::new(
            AppContext::new(
                Arc::new(eval_mock),
                Arc::new(MockFakeDeployer::new()),
                Arc::new(MockFakeDeployer::new()),
            )
            .with_topology_renderer(Arc::new(FakeRenderer)),
        );

        let use_case = ExportInventoryUseCase::new(ctx);
        let out = use_case
            .execute(Path::new("."), FormatId::parse("ansible").unwrap(), false)
            .await
            .unwrap();
        assert!(out.contains("yorke:"));
        assert!(out.contains("ansible_host: \"127.0.0.1\""));
    }
}
