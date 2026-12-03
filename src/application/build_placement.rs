//! One builder-placement policy for every build path (ADR-047).
//!
//! Precedence, per target:
//!
//! 1. an explicit invocation override (`nod build --builder`),
//! 2. `.nod.toml` `[hosts.<name>.build].build_host`,
//! 3. the flake's `config.nod.build.buildHost`,
//! 4. a local build.
//!
//! A configured builder that is this machine, or the literal `local`, means a
//! local build. A builder that cannot be resolved fails only its target: a
//! typo in one host's configuration must not prevent the rest of the fleet
//! from being built and deployed.

use crate::application::context::AppContext;
use crate::domain::closure::BuildPlacement;
use crate::domain::errors::NodError;
use crate::domain::host::{BuilderHost, HostEntity};

/// A build placement selected explicitly by the invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuilderOverride {
    /// Use each target's configured build host, falling back to local.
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
        return BuildPlacement::Local;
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
    if !builder_host.target_kind.has_command_channel() {
        return BuildPlacement::Failed(NodError::config(format!(
            "target '{}' configures buildHost '{}', which has no shell to build on",
            host.name, name
        )));
    }

    match ctx.resolved_profile(builder_host).await {
        Ok(profile) => BuildPlacement::Remote(BuilderHost {
            target_host: builder_host.target_host.clone(),
            profile,
        }),
        Err(error) => BuildPlacement::Failed(error),
    }
}

/// The target's builder name through the configuration cascade.
///
/// The config store is optional: contexts used by tests and standalone
/// commands may have no `.nod.toml` binding. Their cascade starts at the flake
/// tier, exactly as it did before.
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
    use crate::domain::config::{BuildConfig, FleetDefaults, HostOverrides};
    use crate::domain::health::DeploymentReport;
    use crate::domain::host::SshProfile;
    use crate::domain::ports::config_store::ConfigStorePort;
    use crate::domain::ports::deployer::DeployerPort;
    use crate::domain::ports::evaluator::EvaluatorPort;
    use async_trait::async_trait;
    use mockall::mock;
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

        async fn current_closure(
            &self,
            _host: &HostEntity,
            _profile: &SshProfile,
        ) -> Result<Option<PathBuf>, NodError> {
            Ok(None)
        }

        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _profile: &SshProfile,
            _closure: &Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Err(NodError::internal("unused deployer"))
        }

        async fn rollback(
            &self,
            _host: &HostEntity,
            _profile: &SshProfile,
        ) -> Result<(), NodError> {
            Err(NodError::internal("unused deployer"))
        }
    }

    mock! {
        Config {}
        #[async_trait]
        impl ConfigStorePort for Config {
            async fn resolve(&self, host: &HostEntity) -> Result<SshProfile, NodError>;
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
        HostEntity::new(name, format!("{name}.example"), false)
    }

    fn builder_host(name: &str) -> HostEntity {
        HostEntity::new(name, format!("{name}.example"), false)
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
                assert_eq!(builder.target_host, "buildy.example");
                assert_eq!(builder.profile, SshProfile::for_host(&inventory[1]));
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
            builder_host("buildy"),
        ];

        let mut store = MockConfig::new();
        store.expect_host_overrides().times(1).returning(|_| {
            Ok(HostOverrides {
                build: Some(BuildConfig {
                    build_host: Some("buildy".to_string()),
                    ..BuildConfig::default()
                }),
                ..HostOverrides::default()
            })
        });
        store
            .expect_resolve()
            .times(1)
            .returning(|host| Ok(SshProfile::for_host(host)));

        let ctx = ctx_with(Some(store));
        let placements = assign_builders(&ctx, &[target], &inventory, BuilderOverride::None)
            .await
            .unwrap();

        match &placements[0] {
            BuildPlacement::Remote(builder) => assert_eq!(builder.target_host, "buildy.example"),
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
    async fn an_agentless_builder_fails_its_target() {
        let mut target = host("atlas");
        target.nod_config.build.build_host = Some("device".to_string());
        let mut device = host("device");
        device.target_kind = crate::domain::host::TargetKind::Agentless;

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
        let builder = BuilderHost {
            target_host: "buildy.example".to_string(),
            profile: SshProfile::new("builder", 22),
        };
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
