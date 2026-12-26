//! One builder-placement policy for every build path (ADR-071, GitOps 2.0).
//!
//! Precedence per target:
//!
//! 1. explicit invocation override (`nod build --builder`, sync `--builder`),
//! 2. `.nod.toml` / flake `buildHost`,
//! 3. `[gitops.build].pool` selectors (balanced across eligible builders),
//! 4. target self-build when eligible,
//! 5. local executor fallback.
//!
//! Explicit builders fail only their target when missing/ineligible; pool
//! candidates carry an ordered fallback list so one offline/failing builder
//! can fall through to the next candidate.

use std::collections::{BTreeMap, BTreeSet};

use crate::context::AppContext;
use crate::selection::TargetRequirement;
use nod_domain::capability::builtin;
use nod_domain::closure::BuildPlacement;
use nod_domain::errors::NodError;
use nod_domain::gitops::{GitOpsBuildCandidate, GitOpsBuildCandidateKind, GitOpsBuildGroup};
use nod_domain::host::{BuilderHost, HostEntity};
use nod_domain::node_config::GitOpsBuildConfig;

/// A build placement selected explicitly by the invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuilderOverride {
    /// Use each target's configured build host, falling back to default routing.
    None,
    /// Build every target on this resolved builder host.
    Host(BuilderHost),
    /// Build every target locally.
    Local,
    /// Resolve a CLI builder selector per target (`local` or a host name).
    Named(String),
}

/// Resolved ordered build candidates for one target.
#[derive(Debug, Clone)]
pub struct TargetBuildCandidates {
    /// Target host name.
    pub target: String,
    /// Ordered candidates; empty when `error` is set.
    pub candidates: Vec<GitOpsBuildCandidate>,
    /// Placement failure for this target, if any.
    pub error: Option<NodError>,
}

impl TargetBuildCandidates {
    /// Primary placement (first candidate), or the target's error.
    pub fn primary_placement(&self) -> BuildPlacement {
        if let Some(error) = &self.error {
            return BuildPlacement::Failed(error.clone());
        }
        match self.candidates.first() {
            Some(candidate) if candidate.local => BuildPlacement::Local,
            Some(candidate) => match &candidate.host {
                Some(host) => BuildPlacement::Remote(BuilderHost {
                    name: host.clone(),
                    node_id: candidate
                        .node_id
                        .as_deref()
                        .and_then(|value| nod_domain::identity::NodeId::parse_hex(value).ok()),
                    peer_endpoint: candidate.peer_endpoint.clone(),
                }),
                None => BuildPlacement::Local,
            },
            None => BuildPlacement::Failed(NodError::config(format!(
                "target '{}' has no build candidate",
                self.target
            ))),
        }
    }
}

/// Resolves one placement per target, in target order, from the shared
/// candidate policy (first candidate = primary placement).
pub async fn assign_builders(
    ctx: &AppContext,
    targets: &[HostEntity],
    inventory: &[HostEntity],
    over: BuilderOverride,
) -> Result<Vec<BuildPlacement>, NodError> {
    let resolved =
        resolve_target_build_candidates(ctx, targets, inventory, &over, &ctx.build_config()).await;
    Ok(resolved
        .into_iter()
        .map(|target| target.primary_placement())
        .collect())
}

/// Resolves the full ordered candidate list per target.
///
/// The result preserves `targets` order. Assignment is balanced across pool
/// host candidates using target names sorted lexicographically so the plan is
/// deterministic regardless of selection order.
pub async fn resolve_target_build_candidates(
    ctx: &AppContext,
    targets: &[HostEntity],
    inventory: &[HostEntity],
    over: &BuilderOverride,
    config: &GitOpsBuildConfig,
) -> Vec<TargetBuildCandidates> {
    let mut sorted_names: Vec<&str> = targets.iter().map(|host| host.name.as_str()).collect();
    sorted_names.sort();
    let ranks: BTreeMap<&str, usize> = sorted_names
        .iter()
        .enumerate()
        .map(|(index, name)| (*name, index))
        .collect();
    let mut resolved = Vec::with_capacity(targets.len());
    for target in targets {
        let rank = ranks.get(target.name.as_str()).copied().unwrap_or(0);
        let result = resolve_one(ctx, target, inventory, over, config, rank).await;
        resolved.push(match result {
            Ok(candidates) => TargetBuildCandidates {
                target: target.name.clone(),
                candidates,
                error: None,
            },
            Err(error) => TargetBuildCandidates {
                target: target.name.clone(),
                candidates: Vec::new(),
                error: Some(error),
            },
        });
    }
    resolved
}

async fn resolve_one(
    ctx: &AppContext,
    target: &HostEntity,
    inventory: &[HostEntity],
    over: &BuilderOverride,
    config: &GitOpsBuildConfig,
    target_rank: usize,
) -> Result<Vec<GitOpsBuildCandidate>, NodError> {
    // 1. Explicit invocation override.
    match over {
        BuilderOverride::Local => {
            return Ok(vec![local_candidate(
                GitOpsBuildCandidateKind::ExplicitCli,
                Some("local".into()),
            )]);
        }
        BuilderOverride::Host(builder) => {
            if builder.name == target.name && target.is_self {
                return Ok(vec![local_candidate(
                    GitOpsBuildCandidateKind::ExplicitCli,
                    Some("local".into()),
                )]);
            }
            return Ok(vec![candidate_for_builder(
                GitOpsBuildCandidateKind::ExplicitCli,
                &builder.name,
                builder.node_id.map(|id| id.to_hex()),
                builder.peer_endpoint.clone(),
                false,
                Some("local".into()),
            )]);
        }
        BuilderOverride::Named(selector) => {
            return explicit_named(target, inventory, selector);
        }
        BuilderOverride::None => {}
    }

    // 2. Configured buildHost (TOML then flake).
    let configured = effective_build_host(ctx, target).await?;
    if let Some(name) = configured {
        if name.is_empty() || name == "local" {
            return Ok(vec![local_candidate(
                GitOpsBuildCandidateKind::ConfiguredBuildHost,
                Some(name),
            )]);
        }
        let Some(builder_host) = inventory.iter().find(|candidate| candidate.name == name) else {
            return Err(NodError::config(format!(
                "target '{}' configures buildHost '{}', which is not a discovered host",
                target.name, name
            )));
        };
        if builder_host.is_self {
            return Ok(vec![local_candidate(
                GitOpsBuildCandidateKind::ConfiguredBuildHost,
                Some(name),
            )]);
        }
        if !eligible_exec_build(builder_host) {
            return Err(NodError::config(format!(
                "target '{}' configures buildHost '{}', which does not advertise the exec.build capability",
                target.name, name
            )));
        }
        return Ok(vec![candidate_for_host(
            GitOpsBuildCandidateKind::ConfiguredBuildHost,
            builder_host,
            Some(name),
        )]);
    }

    // 3. Pool selectors expanded deterministically.
    let mut pool = expand_pool(target, inventory, config);
    let has_pool = !pool.is_empty();
    if has_pool {
        // Balanced assignment rotates primary among pool host candidates.
        let host_indices: Vec<usize> = pool
            .iter()
            .enumerate()
            .filter(|(_, candidate)| {
                candidate.kind == GitOpsBuildCandidateKind::PoolHost && !candidate.local
            })
            .map(|(index, _)| index)
            .collect();
        if !host_indices.is_empty() {
            let primary_slot = target_rank % host_indices.len();
            let primary_index = host_indices[primary_slot];
            let primary = pool.remove(primary_index);
            let mut ordered = Vec::with_capacity(pool.len() + 1);
            ordered.push(primary);
            ordered.extend(pool);
            pool = ordered;
        }
    }

    let mut candidates = pool;
    let mut seen: BTreeSet<String> = candidates.iter().map(GitOpsBuildCandidate::key).collect();

    // 4. Target self-build when advertised/eligible.
    if config.allow_self_build {
        let self_candidate = target_self_candidate(ctx, target).await;
        if let Some(candidate) = self_candidate {
            if seen.insert(candidate.key()) {
                candidates.push(candidate);
            }
        }
    }

    // 5. Local executor fallback (skip when a local candidate is already
    // present so self-build failure is not retried as a duplicate local build).
    if config.allow_local_fallback && !candidates.iter().any(|candidate| candidate.local) {
        let local = local_candidate(GitOpsBuildCandidateKind::LocalFallback, None);
        if seen.insert(local.key()) {
            candidates.push(local);
        }
    }

    if candidates.is_empty() {
        return Err(NodError::config(format!(
            "target '{}' has no eligible build candidate (pool empty, self-build disabled/unavailable, local fallback disabled)",
            target.name
        )));
    }
    Ok(candidates)
}

fn explicit_named(
    target: &HostEntity,
    inventory: &[HostEntity],
    selector: &str,
) -> Result<Vec<GitOpsBuildCandidate>, NodError> {
    if selector.is_empty() || selector == "local" {
        return Ok(vec![local_candidate(
            GitOpsBuildCandidateKind::ExplicitCli,
            Some(selector.to_string()),
        )]);
    }
    let Some(builder_host) = inventory
        .iter()
        .find(|candidate| candidate.name == selector)
    else {
        return Err(NodError::config(format!(
            "target '{}' builder '{}' is not a discovered host",
            target.name, selector
        )));
    };
    if builder_host.is_self {
        return Ok(vec![local_candidate(
            GitOpsBuildCandidateKind::ExplicitCli,
            Some(selector.to_string()),
        )]);
    }
    if !eligible_exec_build(builder_host) {
        return Err(NodError::config(format!(
            "target '{}' builder '{}' does not advertise the exec.build capability",
            target.name, selector
        )));
    }
    Ok(vec![candidate_for_host(
        GitOpsBuildCandidateKind::ExplicitCli,
        builder_host,
        Some(selector.to_string()),
    )])
}

fn expand_pool(
    target: &HostEntity,
    inventory: &[HostEntity],
    config: &GitOpsBuildConfig,
) -> Vec<GitOpsBuildCandidate> {
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |candidate: GitOpsBuildCandidate| {
        if seen.insert(candidate.key()) {
            selected.push(candidate);
        }
    };
    for selector in &config.pool {
        match selector.as_str() {
            "local" => push(local_candidate(
                GitOpsBuildCandidateKind::PoolLocal,
                Some("local".into()),
            )),
            "target" => {
                if target.is_self || pool_builder_eligible(target) {
                    let candidate = if target.is_self {
                        local_candidate(GitOpsBuildCandidateKind::TargetSelf, Some("target".into()))
                    } else {
                        candidate_for_host(
                            GitOpsBuildCandidateKind::TargetSelf,
                            target,
                            Some("target".into()),
                        )
                    };
                    push(candidate);
                }
            }
            selector if selector.starts_with("tag:") => {
                let tag = selector.trim_start_matches("tag:");
                let mut hosts: Vec<&HostEntity> = inventory
                    .iter()
                    .filter(|host| host.has_tag(tag) && pool_builder_eligible(host))
                    .collect();
                hosts.sort_by(|left, right| left.name.cmp(&right.name));
                for host in hosts {
                    push(candidate_for_host(
                        GitOpsBuildCandidateKind::PoolHost,
                        host,
                        Some(selector.to_string()),
                    ));
                }
            }
            selector if selector.starts_with("role:") => {
                let role = selector.trim_start_matches("role:");
                let mut hosts: Vec<&HostEntity> = inventory
                    .iter()
                    .filter(|host| host.matches_role(role) && pool_builder_eligible(host))
                    .collect();
                hosts.sort_by(|left, right| left.name.cmp(&right.name));
                for host in hosts {
                    push(candidate_for_host(
                        GitOpsBuildCandidateKind::PoolHost,
                        host,
                        Some(selector.to_string()),
                    ));
                }
            }
            exact => {
                if let Some(host) = inventory
                    .iter()
                    .find(|host| host.name == exact && pool_builder_eligible(host))
                {
                    push(candidate_for_host(
                        GitOpsBuildCandidateKind::PoolHost,
                        host,
                        Some(exact.to_string()),
                    ));
                }
            }
        }
    }
    selected
}

fn pool_builder_eligible(host: &HostEntity) -> bool {
    !host.is_self && eligible_exec_build(host) && export_capable(host)
}

fn eligible_exec_build(host: &HostEntity) -> bool {
    TargetRequirement::Build.admits(host)
        && (host.expected_capabilities.is_empty()
            || host
                .expected_capabilities
                .iter()
                .any(|capability| capability.as_str() == builtin::EXEC_BUILD)
            || host.nod_config.node.as_ref().is_some_and(|node| {
                node.capabilities
                    .enabled
                    .iter()
                    .any(|capability| capability.as_str() == builtin::EXEC_BUILD)
            }))
}

/// Remote builders must publish built closures through core store serving.
fn export_capable(host: &HostEntity) -> bool {
    host.nod_config.node.as_ref().is_some_and(|node| {
        node.store.serve.enabled
            && node
                .capabilities
                .enabled
                .iter()
                .any(|capability| capability.as_str() == "store.serve")
    })
}

async fn target_self_candidate(
    ctx: &AppContext,
    target: &HostEntity,
) -> Option<GitOpsBuildCandidate> {
    if target.is_self {
        return Some(local_candidate(GitOpsBuildCandidateKind::TargetSelf, None));
    }
    if !eligible_exec_build(target) {
        return None;
    }
    if ctx.host_supports_build(target).await.unwrap_or(false) {
        return Some(candidate_for_host(
            GitOpsBuildCandidateKind::TargetSelf,
            target,
            None,
        ));
    }
    None
}

fn candidate_for_host(
    kind: GitOpsBuildCandidateKind,
    host: &HostEntity,
    selector: Option<String>,
) -> GitOpsBuildCandidate {
    GitOpsBuildCandidate {
        kind,
        host: Some(host.name.clone()),
        node_id: host.node_id.map(|id| id.to_hex()),
        peer_endpoint: (!host.peer_endpoint.is_empty()).then(|| host.peer_endpoint.clone()),
        local: false,
        selector,
    }
}

fn candidate_for_builder(
    kind: GitOpsBuildCandidateKind,
    name: &str,
    node_id: Option<String>,
    peer_endpoint: Option<String>,
    local: bool,
    selector: Option<String>,
) -> GitOpsBuildCandidate {
    GitOpsBuildCandidate {
        kind,
        host: Some(name.to_string()),
        node_id,
        peer_endpoint,
        local,
        selector,
    }
}

fn local_candidate(
    kind: GitOpsBuildCandidateKind,
    selector: Option<String>,
) -> GitOpsBuildCandidate {
    GitOpsBuildCandidate {
        kind,
        host: None,
        node_id: None,
        peer_endpoint: None,
        local: true,
        selector,
    }
}

/// Groups target candidates into deterministic build groups by primary
/// placement and full candidate list.
pub fn group_build_candidates(resolved: &[TargetBuildCandidates]) -> Vec<GitOpsBuildGroup> {
    let mut groups: BTreeMap<(String, Vec<String>), GitOpsBuildGroup> = BTreeMap::new();
    for item in resolved {
        let Some(primary) = item.candidates.first().cloned() else {
            continue;
        };
        let keys: Vec<String> = item
            .candidates
            .iter()
            .map(GitOpsBuildCandidate::key)
            .collect();
        let group_key = (primary.key(), keys);
        let group = groups.entry(group_key).or_insert_with(|| GitOpsBuildGroup {
            primary: primary.clone(),
            candidates: item.candidates.clone(),
            targets: Vec::new(),
        });
        group.targets.push(item.target.clone());
    }
    let mut groups: Vec<GitOpsBuildGroup> = groups.into_values().collect();
    for group in &mut groups {
        group.targets.sort();
        group.targets.dedup();
    }
    groups.sort_by(|left, right| {
        left.primary
            .key()
            .cmp(&right.primary.key())
            .then_with(|| left.targets.cmp(&right.targets))
    });
    groups
}

/// Converts a candidate into the runtime placement value.
pub fn candidate_placement(candidate: &GitOpsBuildCandidate) -> BuildPlacement {
    if candidate.local {
        return BuildPlacement::Local;
    }
    match &candidate.host {
        Some(name) => BuildPlacement::Remote(BuilderHost {
            name: name.clone(),
            node_id: candidate
                .node_id
                .as_deref()
                .and_then(|value| nod_domain::identity::NodeId::parse_hex(value).ok()),
            peer_endpoint: candidate.peer_endpoint.clone(),
        }),
        None => BuildPlacement::Local,
    }
}

/// The remote builder for a candidate, when it is not a local build.
pub fn candidate_builder(candidate: &GitOpsBuildCandidate) -> Option<BuilderHost> {
    match candidate_placement(candidate) {
        BuildPlacement::Remote(builder) => Some(builder),
        _ => None,
    }
}

/// The target's builder name through the configuration cascade.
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
    fn pool_builder(name: &str, tags: &[&str], roles: &[&str]) -> HostEntity {
        let node = nod_domain::node_config::NodeConfig::parse(
            r#"
[capabilities]
enabled = ["exec.build", "store.serve"]
[store.serve]
enabled = true
"#,
        )
        .unwrap();
        let mut host = HostEntity::new(name, format!("{name}-peer"), false);
        host.tags = tags.iter().map(|tag| tag.to_string()).collect();
        host.roles = roles.iter().map(|role| role.to_string()).collect();
        host.expected_capabilities = vec![
            NodeCapabilityId::parse("exec.build").unwrap(),
            NodeCapabilityId::parse("store.serve").unwrap(),
        ];
        host.nod_config.node = Some(node);
        host
    }

    fn build_config(pool: &[&str]) -> GitOpsBuildConfig {
        GitOpsBuildConfig {
            pool: pool.iter().map(|selector| selector.to_string()).collect(),
            allow_self_build: false,
            allow_local_fallback: true,
            max_parallel: 2,
            ..GitOpsBuildConfig::default()
        }
    }

    #[tokio::test]
    async fn pool_selectors_expand_balance_and_keep_ordered_fallbacks() {
        let ctx = ctx_with(None);
        let mut plain = pool_builder("plain", &["builder"], &["gpu"]);
        plain.nod_config.node.as_mut().unwrap().store.serve.enabled = false;
        let inventory = vec![
            pool_builder("builder-b", &["builder"], &["gpu"]),
            pool_builder("builder-a", &["builder"], &["gpu"]),
            plain,
        ];
        let targets = vec![host("t1"), host("t2"), host("t3"), host("t4")];
        let config = build_config(&["tag:builder", "local"]);
        let resolved = resolve_target_build_candidates(
            &ctx,
            &targets,
            &inventory,
            &BuilderOverride::None,
            &config,
        )
        .await;
        assert_eq!(resolved.len(), 4);
        assert!(resolved
            .iter()
            .all(|item| item.error.is_none() && !item.candidates.is_empty()));
        // Only builders with store.serve enabled are eligible; plain is excluded.
        let primaries: Vec<String> = resolved
            .iter()
            .map(|item| {
                item.candidates[0]
                    .host
                    .clone()
                    .unwrap_or_else(|| "local".into())
            })
            .collect();
        assert_eq!(
            primaries,
            vec!["builder-a", "builder-b", "builder-a", "builder-b"]
        );
        // Next candidate is the other builder, then local fallback.
        assert_eq!(resolved[0].candidates[1].host.as_deref(), Some("builder-b"));
        assert!(resolved[0].candidates.last().unwrap().local);
        let groups = group_build_candidates(&resolved);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].targets, vec!["t1".to_string(), "t3".to_string()]);
        assert_eq!(groups[1].targets, vec!["t2".to_string(), "t4".to_string()]);
        assert_eq!(groups[0].candidates.len(), 3);
        assert_eq!(
            groups[0].candidates[0].kind,
            GitOpsBuildCandidateKind::PoolHost
        );
    }

    #[tokio::test]
    async fn pool_excludes_builders_without_store_serving() {
        let ctx = ctx_with(None);
        let mut incomplete = pool_builder("incomplete", &["builder"], &[]);
        incomplete
            .nod_config
            .node
            .as_mut()
            .unwrap()
            .store
            .serve
            .enabled = false;
        let complete = pool_builder("complete", &["builder"], &[]);
        let resolved = resolve_target_build_candidates(
            &ctx,
            &[host("t1")],
            &[incomplete, complete],
            &BuilderOverride::None,
            &build_config(&["tag:builder"]),
        )
        .await;
        assert_eq!(resolved[0].candidates[0].host.as_deref(), Some("complete"));
        assert_eq!(resolved[0].candidates.len(), 2); // complete + local fallback
    }

    #[tokio::test]
    async fn explicit_override_and_configured_build_host_use_single_candidates() {
        let ctx = ctx_with(None);
        let inventory = vec![
            pool_builder("builder-a", &["builder"], &[]),
            pool_builder("builder-b", &["builder"], &[]),
        ];
        let mut target = host("t1");
        target.nod_config.build.build_host = Some("builder-a".to_string());
        let config = build_config(&["tag:builder"]);

        let configured = resolve_target_build_candidates(
            &ctx,
            &[target.clone()],
            &inventory,
            &BuilderOverride::None,
            &config,
        )
        .await;
        assert_eq!(configured[0].candidates.len(), 1);
        assert_eq!(
            configured[0].candidates[0].kind,
            GitOpsBuildCandidateKind::ConfiguredBuildHost
        );
        assert_eq!(
            configured[0].candidates[0].host.as_deref(),
            Some("builder-a")
        );

        let cli = resolve_target_build_candidates(
            &ctx,
            &[target],
            &inventory,
            &BuilderOverride::Named("builder-b".into()),
            &config,
        )
        .await;
        assert_eq!(cli[0].candidates.len(), 1);
        assert_eq!(
            cli[0].candidates[0].kind,
            GitOpsBuildCandidateKind::ExplicitCli
        );
        assert_eq!(cli[0].candidates[0].host.as_deref(), Some("builder-b"));

        let local = resolve_target_build_candidates(
            &ctx,
            &[host("t1")],
            &inventory,
            &BuilderOverride::Named("local".into()),
            &config,
        )
        .await;
        assert!(local[0].candidates[0].local);
        assert_eq!(local[0].candidates.len(), 1);

        let missing = resolve_target_build_candidates(
            &ctx,
            &[host("t1")],
            &inventory,
            &BuilderOverride::Named("missing".into()),
            &config,
        )
        .await;
        assert!(missing[0].error.is_some());
        assert!(missing[0].primary_placement().failure().is_some());
    }

    #[tokio::test]
    async fn disabled_self_build_and_local_fallback_fail_the_target_cleanly() {
        let ctx = ctx_with(None);
        let config = GitOpsBuildConfig {
            pool: Vec::new(),
            allow_self_build: false,
            allow_local_fallback: false,
            max_parallel: 1,
            ..GitOpsBuildConfig::default()
        };
        let resolved = resolve_target_build_candidates(
            &ctx,
            &[host("t1")],
            &[host("t1")],
            &BuilderOverride::None,
            &config,
        )
        .await;
        assert!(resolved[0].error.is_some());
    }
}
