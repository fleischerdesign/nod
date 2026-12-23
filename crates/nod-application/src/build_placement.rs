//! One builder-placement policy for every build path (ADR-071).
//!
//! Precedence, per target:
//!
//! 1. an explicit invocation override (`nod build --builder`),
//! 2. `.nod.toml` `[hosts.<name>.build].build_host`,
//! 3. the flake's `config.nod.build.buildHost`,
//! 4. the target's own `exec.build` when configured without a builder, else a
//!    local build.
//!
//! A configured builder that is this machine, or the literal `local`, means a
//! local build. A builder that cannot be resolved fails only its target: a
//! typo in one host's configuration must not prevent the rest of the fleet
//! from being built and deployed.

use crate::context::AppContext;
use crate::selection::TargetRequirement;
use nod_domain::closure::BuildPlacement;
use nod_domain::errors::NodError;
use nod_domain::host::{BuilderHost, HostEntity};

/// A build placement selected explicitly by the invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuilderOverride {
    /// Use each target's configured build host, falling back to default routing.
    None,
    /// Build every target on this resolved builder host.
    Host(BuilderHost),
    /// Build every target locally.
    Local,
}

/// Resolves one placement per target, in target order.
///
/// `inventory` is every discovered host, not only the selected targets: a
/// build host is often not itself a deployment target, and a target's
/// `buildHost` must still resolve when the builder is outside the selection.
pub async fn assign_builders(
    ctx: &AppContext,
    targets: &[HostEntity],
    inventory: &[HostEntity],
    over: BuilderOverride,
) -> Result<Vec<BuildPlacement>, NodError> {
    let mut placements = Vec::with_capacity(targets.len());
    for host in targets {
        let placement = match &over {
            BuilderOverride::Local => BuildPlacement::Local,
            BuilderOverride::Host(builder) => BuildPlacement::Remote(builder.clone()),
            BuilderOverride::None => resolve_placement(ctx, host, inventory).await,
        };
        placements.push(placement);
    }
    Ok(placements)
}

/// Resolves one target's configured builder without failing its siblings.
async fn resolve_placement(
    ctx: &AppContext,
    host: &HostEntity,
    inventory: &[HostEntity],
) -> BuildPlacement {
    let configured = match effective_build_host(ctx, host).await {
        Ok(value) => value,
        Err(error) => return BuildPlacement::Failed(error),
    };

    let Some(name) = configured else {
        return default_placement(ctx, host).await;
    };
    if name.is_empty() || name == "local" {
        return BuildPlacement::Local;
    }

    let Some(builder_host) = inventory.iter().find(|candidate| candidate.name == name) else {
        return BuildPlacement::Failed(NodError::config(format!(
            "target '{}' configures buildHost '{}', which is not a discovered host",
            host.name, name
        )));
    };
    if builder_host.is_self {
        return BuildPlacement::Local;
    }
    if !TargetRequirement::Build.admits(builder_host) {
        return BuildPlacement::Failed(NodError::config(format!(
            "target '{}' configures buildHost '{}', which does not advertise the exec.build capability",
            host.name, name
        )));
    }
    BuildPlacement::Remote(BuilderHost::from_host(builder_host))
}

/// Default placement when no builder is configured: a remote target that
/// advertises `exec.build` builds itself through the capability router (the
/// SSH-free execution contract, ADR-067); everything else builds locally.
async fn default_placement(ctx: &AppContext, host: &HostEntity) -> BuildPlacement {
    if host.is_self {
        return BuildPlacement::Local;
    }
    match ctx.host_supports_build(host).await {
        Ok(true) => BuildPlacement::Remote(BuilderHost::from_host(host)),
        Ok(false) => BuildPlacement::Local,
        Err(error) => BuildPlacement::Failed(error),
    }
}

/// The target's builder name through the configuration cascade.
///
/// The config store is optional: contexts used by tests and standalone
/// commands may have no `.nod.toml` binding. Their cascade starts at the flake
/// tier, exactly as before.
pub async fn effective_build_host(
    ctx: &AppContext,
    host: &HostEntity,
) -> Result<Option<String>, NodError> {
    if let Some(store) = ctx.config_store_opt() {
        let overrides = store.host_overrides(&host.name).await?;
        if let Some(build_host) = overrides.build.and_then(|build| build.build_host) {
            return Ok(Some(build_host));
        }
    }
    Ok(host.nod_config.build.build_host.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use mockall::mock;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::config::{BuildConfig, FleetDefaults, HostOverrides};
    use nod_domain::health::DeploymentReport;
    use nod_domain::ports::config_store::ConfigStorePort;
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    struct NoEvaluator;

    #[async_trait]
    impl EvaluatorPort for NoEvaluator {
        async fn discover_hosts(
            &self,
            _flake_path: &Path,
            _verbose: bool,
        ) -> Result<Vec<HostEntity>, NodError> {
            Ok(Vec::new())
        }

        async fn build_toplevel<'a>(
            &self,
            _flake_path: &Path,
            _host_name: &str,
            _closure_attr: Option<String>,
            _builder: Option<&'a BuilderHost>,
            _verbose: bool,
        ) -> Result<PathBuf, NodError> {
            Err(NodError::internal("unused evaluator"))
        }
    }

    struct NoDeployer;

    #[async_trait]
    impl DeployerPort for NoDeployer {
        async fn check_reachability(&self, _host: &HostEntity) -> Result<bool, NodError> {
            Ok(false)
        }

        async fn current_closure(&self, _host: &HostEntity) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }

        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Err(NodError::internal("unused deployer"))
        }

        async fn rollback(&self, _host: &HostEntity) -> Result<(), NodError> {
            Err(NodError::internal("unused deployer"))
        }
    }

    mock! {
        Config {}
        #[async_trait]
        impl ConfigStorePort for Config {
            async fn host_overrides(&self, name: &str) -> Result<HostOverrides, NodError>;
            async fn fleet_defaults(&self) -> Result<FleetDefaults, NodError>;
            async fn apply_to(&self, host: HostEntity) -> Result<HostEntity, NodError>;
        }
    }

    fn ctx_with(store: Option<MockConfig>) -> AppContext {
        let ctx = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        );
        match store {
            Some(store) => ctx.with_config_store(Arc::new(store)),
            None => ctx,
        }
    }

    fn host(name: &str) -> HostEntity {
        HostEntity::new(name, format!("{name}-peer"), false)
    }

    fn builder_host(name: &str) -> HostEntity {
        let mut host = HostEntity::new(name, format!("{name}-peer"), false);
        host.expected_capabilities = vec![NodeCapabilityId::parse("exec.build").unwrap()];
        host
    }

    #[tokio::test]
    async fn without_a_builder_every_target_is_local() {
        let ctx = ctx_with(None);
        let placements = assign_builders(
            &ctx,
            &[host("atlas")],
            &[host("atlas")],
            BuilderOverride::None,
        )
        .await
        .unwrap();
        assert_eq!(placements, vec![BuildPlacement::Local]);
    }

    #[tokio::test]
    async fn a_flake_build_host_becomes_a_remote_placement() {
        let mut target = host("atlas");
        target.nod_config.build.build_host = Some("buildy".to_string());
        let inventory = vec![target.clone(), builder_host("buildy")];

        let ctx = ctx_with(None);
        let placements = assign_builders(&ctx, &[target], &inventory, BuilderOverride::None)
            .await
            .unwrap();

        match &placements[0] {
            BuildPlacement::Remote(builder) => {
                assert_eq!(builder.name, "buildy");
                assert_eq!(builder.peer_endpoint.as_deref(), Some("buildy-peer"));
            }
            other => panic!("expected a remote placement, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn the_toml_tier_wins_over_the_flake_tier() {
        let mut target = host("atlas");
        target.nod_config.build.build_host = Some("flakey".to_string());
        let inventory = vec![
            target.clone(),
            builder_host("flakey"),
            builder_host("fast-builder"),
        ];

        let mut store = MockConfig::new();
        store.expect_host_overrides().times(1).returning(|_| {
            Ok(HostOverrides {
                build: Some(BuildConfig {
                    build_host: Some("fast-builder".to_string()),
                    ..BuildConfig::default()
                }),
                ..HostOverrides::default()
            })
        });

        let ctx = ctx_with(Some(store));
        let placements = assign_builders(&ctx, &[target], &inventory, BuilderOverride::None)
            .await
            .unwrap();

        match &placements[0] {
            BuildPlacement::Remote(builder) => assert_eq!(builder.name, "fast-builder"),
            other => panic!("expected the TOML builder, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_builder_that_is_this_machine_builds_locally() {
        let mut target = host("atlas");
        target.nod_config.build.build_host = Some("me".to_string());
        let mut me = host("me");
        me.is_self = true;

        let ctx = ctx_with(None);
        let placements =
            assign_builders(&ctx, &[target], &[host("atlas"), me], BuilderOverride::None)
                .await
                .unwrap();
        assert_eq!(placements, vec![BuildPlacement::Local]);
    }

    #[tokio::test]
    async fn an_unknown_builder_fails_only_that_target() {
        let mut broken = host("atlas");
        broken.nod_config.build.build_host = Some("missing".to_string());
        let healthy = host("juno");

        let ctx = ctx_with(None);
        let placements = assign_builders(
            &ctx,
            &[broken, healthy],
            &[host("atlas"), host("juno")],
            BuilderOverride::None,
        )
        .await
        .unwrap();

        assert!(placements[0].failure().is_some());
        assert_eq!(placements[1], BuildPlacement::Local);
    }

    #[tokio::test]
    async fn a_builder_without_exec_build_fails_its_target() {
        let mut target = host("atlas");
        target.nod_config.build.build_host = Some("device".to_string());
        let mut device = host("device");
        device.expected_capabilities = vec![NodeCapabilityId::parse("exec.status").unwrap()];

        let ctx = ctx_with(None);
        let placements = assign_builders(
            &ctx,
            &[target],
            &[host("atlas"), device],
            BuilderOverride::None,
        )
        .await
        .unwrap();
        assert!(placements[0].failure().is_some());
    }

    #[tokio::test]
    async fn a_forced_builder_overrides_every_target() {
        let builder = BuilderHost::from_host(&builder_host("buildy"));
        let ctx = ctx_with(None);
        let placements = assign_builders(
            &ctx,
            &[host("atlas"), host("juno")],
            &[],
            BuilderOverride::Host(builder.clone()),
        )
        .await
        .unwrap();
        assert_eq!(
            placements,
            vec![
                BuildPlacement::Remote(builder.clone()),
                BuildPlacement::Remote(builder)
            ]
        );
    }

    #[tokio::test]
    async fn a_forced_local_builder_keeps_every_target_local() {
        let ctx = ctx_with(None);
        let placements = assign_builders(
            &ctx,
            &[host("atlas"), host("juno")],
            &[],
            BuilderOverride::Local,
        )
        .await
        .unwrap();
        assert_eq!(
            placements,
            vec![BuildPlacement::Local, BuildPlacement::Local]
        );
    }
}
