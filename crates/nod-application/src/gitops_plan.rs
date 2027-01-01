//! Pure assembly helpers for deterministic GitOps plan documents.

use std::collections::{BTreeMap, BTreeSet};

use crate::context::AppContext;
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsAuthority, GitOpsBuildCandidate, GitOpsBuildCandidateKind, GitOpsDistribution,
    GitOpsDistributionSource, GitOpsDistributionSourceKind, GitOpsSource, GitOpsWaves,
    SourceSnapshot,
};
use nod_domain::host::HostEntity;
use nod_domain::identity::NodeId;
use nod_domain::node_config::{AuthorityKind, NodeConfig};
use nod_domain::permit::StoreClosureSource;
use nod_domain::plan::{DeploymentOptions, DeploymentPlan, RolloutStrategy};
use nod_domain::rollout::plan_authority_epoch as choose_authority_epoch;
use nod_domain::watch::SyncOptions;

/// Builds the serialized source identity from a resolved snapshot.
pub fn source_for(remote: &str, branch: &str, snapshot: &SourceSnapshot) -> GitOpsSource {
    GitOpsSource {
        remote: remote.to_string(),
        branch: branch.to_string(),
        revision: snapshot.revision.clone(),
        source_path: snapshot.source_path.display().to_string(),
        digest: snapshot.digest.clone(),
        pinned: snapshot.pinned,
    }
}

/// Normalizes the sync options scope into the plan value.
pub fn scope_for(options: &SyncOptions) -> ScopeSummary {
    let mut targets = options.targets.clone();
    targets.sort();
    targets.dedup();
    let all =
        options.all || (targets.len() == 1 && targets.first().map(String::as_str) == Some("all"));
    ScopeSummary {
        targets: if all { Vec::new() } else { targets },
        all,
        tag: options.tag.clone(),
        role: options.role.clone(),
    }
}

/// Extracts rollout authority identity from node configuration.
pub fn authority_for(node_config: Option<&NodeConfig>) -> GitOpsAuthority {
    authority_for_epoch(node_config, None)
}

/// Extracts rollout authority identity with an explicit deterministic epoch.
pub fn authority_for_epoch(
    node_config: Option<&NodeConfig>,
    authority_epoch: Option<u64>,
) -> GitOpsAuthority {
    let Some(authority) = node_config.and_then(|config| config.authority.as_ref()) else {
        return GitOpsAuthority {
            authority_epoch,
            ..GitOpsAuthority::default()
        };
    };
    let kind = match authority.kind {
        AuthorityKind::Platform => "platform",
        AuthorityKind::Coordinator => "coordinator",
        AuthorityKind::LocalGitops => "local_gitops",
        AuthorityKind::CustomerHeld => "customer_held",
    };
    GitOpsAuthority {
        kind: Some(kind.to_string()),
        authority_epoch,
        coordinator_node_id: authority.coordinator_node_id.clone(),
        tenant: authority.tenant.clone(),
    }
}

/// Resolves the deterministic authority epoch for a planned revision/scope.
///
/// Matching an incomplete rollout keeps its epoch so the recomputed plan hash
/// can match; otherwise the epoch advances (or starts at 1).
pub async fn authority_epoch_for(ctx: &AppContext, revision: &str, scope: &ScopeSummary) -> u64 {
    let Some(store) = ctx.gitops_rollout() else {
        return 1;
    };
    let saved = match store.load().await {
        Ok(saved) => saved,
        Err(_) => return 1,
    };
    choose_authority_epoch(saved.as_ref(), revision, scope)
}

/// Rejects `dependsOn` targets outside the selected GitOps scope.
pub fn validate_depends_on_scope(hosts: &[HostEntity]) -> Result<(), NodError> {
    let selected: BTreeSet<&str> = hosts.iter().map(|host| host.name.as_str()).collect();
    for host in hosts {
        let declared = if !host.nod_config.rollout.depends_on.is_empty() {
            &host.nod_config.rollout.depends_on
        } else {
            &host.nod_config.depends_on
        };
        for dependency in declared {
            if dependency == &host.name || !selected.contains(dependency.as_str()) {
                return Err(NodError::gitops(
                    "gitops.cross_scope_dependency",
                    format!(
                        "target `{}` depends on `{}` which is not a target in the selected GitOps scope",
                        host.name, dependency
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Builds the planned wave order from the changed hosts and rollout options.
pub fn waves_for(
    options: &DeploymentOptions,
    changed_hosts: &[HostEntity],
) -> Result<GitOpsWaves, NodError> {
    let mut plan = DeploymentPlan::from_hosts(changed_hosts.to_vec(), options.action.clone());
    plan.options = options.clone();
    let indices = plan.wave_indices()?;
    let waves: Vec<Vec<String>> = indices
        .into_iter()
        .map(|wave| {
            wave.into_iter()
                .filter_map(|index| {
                    plan.targets
                        .get(index)
                        .map(|target| target.host_name.clone())
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let canary_host = if options.strategy == RolloutStrategy::Canary {
        waves.first().and_then(|wave| wave.first()).cloned()
    } else {
        None
    };
    Ok(GitOpsWaves {
        strategy: options.strategy.as_str().to_string(),
        batch_size: options.batch_size,
        concurrency: options.concurrency,
        fail_fast: options.fail_fast,
        auto_rollback: options.auto_rollback,
        canary_host,
        canary_hold_secs: options.canary_hold_secs,
        require_canary_healthy: options.require_canary_healthy,
        last_hosts: Vec::new(),
        waves,
    })
}

/// Planned distribution order and trust requirements for one target closure.
/// Earlier-wave store candidates are deterministic optional fallbacks derived
/// from the plan waves, inventory store-serving metadata and target store trust.
///
/// Security coupling (design §4.1): all builder/store source trust decisions
/// here use `[store.trust].trusted_nodes` only; generic artifact trust never
/// authorizes store-path distribution.
pub fn distribution_for(
    host: &HostEntity,
    target_closure: &str,
    candidate: Option<&GitOpsBuildCandidate>,
    local_node_config: Option<&NodeConfig>,
    inventory: &[HostEntity],
    waves: &[Vec<String>],
) -> GitOpsDistribution {
    let local_node_id = local_node_config
        .and_then(|config| config.identity.node_id.clone())
        .filter(|id| !id.is_empty());
    let target_trusted: Vec<String> = host
        .nod_config
        .node
        .as_ref()
        .map(|node| {
            node.store
                .trust
                .trusted_nodes
                .iter()
                .map(|trusted| trusted.to_hex())
                .collect()
        })
        .unwrap_or_default();
    let host_trusts = |node_id: Option<&str>| {
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        target_trusted.iter().any(|trusted| trusted == node_id)
    };
    let local_trusts = |node_id: Option<&str>| {
        let Some(config) = local_node_config else {
            return true;
        };
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        config
            .store
            .trust
            .trusted_nodes
            .iter()
            .any(|trusted| trusted.to_hex() == node_id)
    };
    let mut sources = Vec::new();
    let mut builder = None;
    let mut builder_node_id = None;
    match candidate {
        None => {
            sources.push(distribution_source(
                GitOpsDistributionSourceKind::TargetExisting,
                None,
                Vec::new(),
                Some("closure already present or no build candidate".to_string()),
            ));
        }
        Some(candidate) if candidate.local => {
            if host.is_self
                || candidate.kind == GitOpsBuildCandidateKind::TargetSelf && host.is_self
            {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::TargetExisting,
                    local_node_id.clone(),
                    Vec::new(),
                    Some("built locally on the target".to_string()),
                ));
            } else {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::ExecutorServe,
                    local_node_id.clone(),
                    local_node_id.clone().into_iter().collect(),
                    Some("executor serves local closure to target".to_string()),
                ));
            }
        }
        Some(candidate) => {
            builder = candidate.host.clone();
            builder_node_id = candidate.node_id.clone();
            if candidate.host.as_deref() == Some(host.name.as_str()) {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::TargetExisting,
                    builder_node_id.clone(),
                    Vec::new(),
                    Some("target built its own closure".to_string()),
                ));
            } else if host_trusts(builder_node_id.as_deref()) {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::BuilderStore,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("target pulls directly from the builder store closure".to_string()),
                ));
            } else if local_trusts(builder_node_id.as_deref()) {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::ExecutorPullFromBuilder,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("executor pulls store closure from builder".to_string()),
                ));
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::ExecutorServe,
                    local_node_id.clone(),
                    local_node_id.clone().into_iter().collect(),
                    Some("executor serves imported store closure to target".to_string()),
                ));
            } else {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::BuilderStore,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("builder store closure source (trust path unavailable)".to_string()),
                ));
            }
        }
    }

    // Optional deterministic earlier-wave store candidates. Only inventory
    // hosts that advertise store.serve with serving enabled and whose node id
    // the target explicitly trusts are listed.
    if let Some(target_wave) = waves
        .iter()
        .position(|wave| wave.iter().any(|name| name == &host.name))
    {
        let mut earlier: Vec<&HostEntity> = Vec::new();
        for wave in &waves[..target_wave] {
            for name in wave {
                if let Some(peer) = inventory.iter().find(|entry| &entry.name == name) {
                    if peer.name != host.name && !earlier.iter().any(|e| e.name == peer.name) {
                        earlier.push(peer);
                    }
                }
            }
        }
        earlier.sort_by(|left, right| {
            left.name.cmp(&right.name).then_with(|| {
                left.node_id
                    .map(|id| id.to_hex())
                    .cmp(&right.node_id.map(|id| id.to_hex()))
            })
        });
        for peer in earlier {
            let Some(node_id) = peer.node_id else {
                continue;
            };
            let node_hex = node_id.to_hex();
            let serving = peer.nod_config.node.as_ref().is_some_and(|node| {
                node.store.serve.enabled
                    && (node
                        .capabilities
                        .enabled
                        .iter()
                        .any(|capability| capability.as_str() == "store.serve")
                        || peer
                            .expected_capabilities
                            .iter()
                            .any(|capability| capability.as_str() == "store.serve"))
            });
            if serving
                && host_trusts(Some(&node_hex))
                && !sources
                    .iter()
                    .any(|source| source.node_id.as_deref() == Some(node_hex.as_str()))
            {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::EarlierWaveStore,
                    Some(node_hex.clone()),
                    vec![node_hex],
                    Some("optional earlier-wave store source".to_string()),
                ));
            }
        }
    }

    GitOpsDistribution {
        host: host.name.clone(),
        target_closure: target_closure.to_string(),
        builder,
        builder_node_id,
        sources,
    }
}

/// Builds the deterministic optional earlier-wave store source map for one
/// GitOps plan and inventory (keyed by target host).
///
/// Inventory entries marked `is_self` are omitted: the local runtime's actual
/// endpoint ticket is supplied in-band by the serving source and must not be
/// shadowed by a configured `peerEndpoint` (which may name the stable daemon
/// port while a short-lived serving runtime binds a standalone range port).
pub fn earlier_wave_store_sources(
    plan: &nod_domain::gitops::GitOpsPlan,
    inventory: &[HostEntity],
) -> BTreeMap<String, Vec<StoreClosureSource>> {
    earlier_wave_store_sources_with_local_node(plan, inventory, None)
}

/// Like [`earlier_wave_store_sources`] and also excludes `local_node_id` even
/// when the inventory entry is not marked `is_self`.
pub fn earlier_wave_store_sources_with_local_node(
    plan: &nod_domain::gitops::GitOpsPlan,
    inventory: &[HostEntity],
    local_node_id: Option<&str>,
) -> BTreeMap<String, Vec<StoreClosureSource>> {
    let local_node_id = local_node_id.and_then(|value| NodeId::parse_hex(value).ok());
    let mut map: BTreeMap<String, Vec<StoreClosureSource>> = BTreeMap::new();
    for distribution in &plan.distribution {
        for source in &distribution.sources {
            if source.kind != GitOpsDistributionSourceKind::EarlierWaveStore {
                continue;
            }
            let Some(raw_node_id) = source.node_id.as_deref() else {
                continue;
            };
            let Ok(node_id) = NodeId::parse_hex(raw_node_id) else {
                continue;
            };
            if local_node_id == Some(node_id) {
                continue;
            }
            let Some(host) =
                inventory.iter().find(|entry| {
                    entry.node_id == Some(node_id)
                        || entry.nod_config.node.as_ref().is_some_and(|node| {
                            node.identity.node_id.as_deref() == Some(raw_node_id)
                        })
                })
            else {
                continue;
            };
            if host.is_self || host.peer_endpoint.is_empty() {
                continue;
            }
            let entries = map.entry(distribution.host.clone()).or_default();
            if entries.iter().any(|existing| existing.node_id == node_id) {
                continue;
            }
            entries.push(StoreClosureSource {
                node_id,
                source_ticket: host.peer_endpoint.clone(),
            });
        }
    }
    map
}

fn distribution_source(
    kind: GitOpsDistributionSourceKind,
    node_id: Option<String>,
    mut requires_trust: Vec<String>,
    detail: Option<String>,
) -> GitOpsDistributionSource {
    requires_trust.sort();
    requires_trust.dedup();
    GitOpsDistributionSource {
        kind,
        node_id,
        requires_trust,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::gitops::{
        GitOpsAuthority, GitOpsBuildCandidateKind, GitOpsDistributionSourceKind, GitOpsPlan,
        GitOpsSource, GitOpsWaves, GITOPS_PLAN_SCHEMA_VERSION,
    };
    use nod_domain::identity::NodeKeypair;
    use nod_domain::node_config::NodeConfig;

    fn node_id(seed: u8) -> NodeId {
        NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    fn node_config(identity: Option<&str>, trusted: &[NodeId], serve: bool) -> NodeConfig {
        let mut config = NodeConfig::default();
        config.identity.node_id = identity.map(str::to_string);
        config.store.trust.trusted_nodes = trusted.to_vec();
        config.store.serve.enabled = serve;
        if serve {
            config.capabilities.enabled = vec![NodeCapabilityId::parse("store.serve").unwrap()];
        }
        // Artifacts stay disabled: store-path distribution must not require them.
        config.artifacts.enabled = false;
        config
    }

    fn host(name: &str, id: NodeId, config: NodeConfig) -> HostEntity {
        let mut host = HostEntity::new(name, format!("nod-iroh:v1:{name}"), false);
        host.node_id = Some(id);
        host.peer_endpoint = format!("nod-iroh:v1:{name}");
        host.nod_config.node = Some(config);
        host
    }

    fn remote_candidate(name: &str, id: NodeId) -> GitOpsBuildCandidate {
        GitOpsBuildCandidate {
            kind: GitOpsBuildCandidateKind::PoolHost,
            host: Some(name.into()),
            node_id: Some(id.to_hex()),
            peer_endpoint: Some(format!("nod-iroh:v1:{name}")),
            local: false,
            selector: Some("tag:builder".into()),
        }
    }

    fn minimal_plan(distribution: Vec<GitOpsDistribution>) -> GitOpsPlan {
        GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: "rev-1".into(),
            source: GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: "rev-1".into(),
                source_path: "/nix/store/00000000000000000000000000000000-source".into(),
                digest: None,
                pinned: true,
            },
            scope: nod_domain::control::ScopeSummary {
                targets: vec!["target".into()],
                all: false,
                tag: None,
                role: None,
            },
            targets: Vec::new(),
            build_groups: Vec::new(),
            distribution,
            waves: GitOpsWaves {
                strategy: "all".into(),
                batch_size: 0,
                concurrency: 1,
                fail_fast: false,
                auto_rollback: false,
                canary_host: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
                last_hosts: Vec::new(),
                waves: vec![vec!["target".into()]],
            },
            authority: GitOpsAuthority::default(),
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            plan_hash: String::new(),
        }
        .with_hash()
    }

    #[test]
    fn plan_v2_distribution_uses_store_trust_without_artifacts() {
        let builder_id = node_id(11);
        let target_trusted = host(
            "target",
            node_id(10),
            node_config(None, &[builder_id], false),
        );
        let local = node_config(Some(&node_id(12).to_hex()), &[], false);
        let distribution = distribution_for(
            &target_trusted,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder-a", builder_id)),
            Some(&local),
            &[],
            &[vec!["target".into()]],
        );
        assert_eq!(distribution.builder.as_deref(), Some("builder-a"));
        assert_eq!(distribution.sources.len(), 1);
        assert_eq!(
            distribution.sources[0].kind,
            GitOpsDistributionSourceKind::BuilderStore
        );
        assert_eq!(
            distribution.sources[0].node_id.as_deref(),
            Some(builder_id.to_hex().as_str())
        );
        assert_eq!(
            distribution.sources[0].requires_trust,
            vec![builder_id.to_hex()]
        );
        assert!(
            !target_trusted
                .nod_config
                .node
                .as_ref()
                .unwrap()
                .artifacts
                .enabled
        );
    }

    #[test]
    fn builder_trust_coupling_uses_store_trust_only_not_artifact_trust() {
        let builder_id = node_id(41);
        let executor_id = node_id(42);
        let mut target_config = node_config(None, &[], false);
        // Artifact trust must not grant builder/store trust.
        target_config.artifacts.trusted_nodes = vec![builder_id.to_hex()];
        let target = host("target", node_id(40), target_config);
        let local = node_config(Some(&executor_id.to_hex()), &[builder_id], false);
        let distribution = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder-a", builder_id)),
            Some(&local),
            &[],
            &[vec!["target".into()]],
        );
        let kinds: Vec<GitOpsDistributionSourceKind> = distribution
            .sources
            .iter()
            .map(|source| source.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                GitOpsDistributionSourceKind::ExecutorPullFromBuilder,
                GitOpsDistributionSourceKind::ExecutorServe
            ],
            "artifact-only trust must not create a direct BuilderStore source"
        );
    }

    #[test]
    fn plan_v2_orders_direct_builder_and_executor_fallback_by_trust() {
        let builder_id = node_id(21);
        let executor_id = node_id(22);
        let target = host(
            "target",
            node_id(20),
            node_config(None, &[executor_id], false),
        );
        let local = node_config(Some(&executor_id.to_hex()), &[builder_id], false);
        let distribution = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder-a", builder_id)),
            Some(&local),
            &[],
            &[vec!["target".into()]],
        );
        let kinds: Vec<GitOpsDistributionSourceKind> = distribution
            .sources
            .iter()
            .map(|source| source.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![
                GitOpsDistributionSourceKind::ExecutorPullFromBuilder,
                GitOpsDistributionSourceKind::ExecutorServe
            ]
        );
        assert_eq!(distribution.sources[1].node_id, Some(executor_id.to_hex()));
    }

    #[test]
    fn plan_v2_lists_deterministic_trusted_earlier_wave_store_sources_only() {
        let builder_id = node_id(31);
        let peer_a = node_id(32);
        let peer_b = node_id(33);
        let untrusted = node_id(34);
        let target = host(
            "target",
            node_id(30),
            node_config(None, &[builder_id, peer_a, peer_b], false),
        );
        let inventory = vec![
            host("target", node_id(30), node_config(None, &[], false)),
            host("builder-a", builder_id, node_config(None, &[], false)),
            host("peer-b", peer_b, node_config(None, &[], true)),
            host("peer-a", peer_a, node_config(None, &[], true)),
            host("untrusted", untrusted, node_config(None, &[], true)),
            host("later", node_id(35), node_config(None, &[], true)),
        ];
        let waves = vec![
            vec!["peer-b".into(), "peer-a".into(), "untrusted".into()],
            vec!["target".into()],
            vec!["later".into()],
        ];
        let distribution = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder-a", builder_id)),
            Some(&node_config(None, &[builder_id], false)),
            &inventory,
            &waves,
        );
        let earlier: Vec<_> = distribution
            .sources
            .iter()
            .filter(|source| source.kind == GitOpsDistributionSourceKind::EarlierWaveStore)
            .collect();
        assert_eq!(
            earlier
                .iter()
                .map(|source| source.node_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            vec![peer_a.to_hex(), peer_b.to_hex()]
        );
        let map = earlier_wave_store_sources(&minimal_plan(vec![distribution]), &inventory);
        let peer_sources = map.get("target").unwrap();
        assert_eq!(peer_sources.len(), 2);
        assert_eq!(peer_sources[0].node_id, peer_a);
        assert_eq!(peer_sources[0].source_ticket, "nod-iroh:v1:peer-a");
        assert_eq!(peer_sources[1].node_id, peer_b);
    }

    #[test]
    fn earlier_wave_sources_never_use_the_local_configured_peer_endpoint() {
        let builder_id = node_id(36);
        let local_id = node_id(37);
        let peer_id = node_id(38);
        let target_id = node_id(39);
        let target = host(
            "target",
            target_id,
            node_config(None, &[builder_id, local_id, peer_id], false),
        );
        let mut local = host(
            "local",
            local_id,
            node_config(Some(&local_id.to_hex()), &[], true),
        );
        local.is_self = true;
        local.peer_endpoint = "configured-fixed-port-ticket".into();
        let peer = host("peer", peer_id, node_config(None, &[], true));
        let inventory = vec![local, peer, target.clone()];
        let waves = vec![vec!["local".into(), "peer".into()], vec!["target".into()]];
        let builder_candidate = remote_candidate("builder-a", builder_id);
        let distribution = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&builder_candidate),
            None,
            &inventory,
            &waves,
        );
        let plan = minimal_plan(vec![distribution]);
        let map = earlier_wave_store_sources(&plan, &inventory);
        let sources = map.get("target").unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].node_id, peer_id);
        assert_eq!(sources[0].source_ticket, "nod-iroh:v1:peer");

        // Explicit local node id also excludes an inventory entry not marked
        // `is_self` that refers to the local node with a configured endpoint.
        let mut inventory = inventory;
        inventory[0].is_self = false;
        inventory[0].peer_endpoint = "configured-fixed-port-ticket".into();
        let map = earlier_wave_store_sources_with_local_node(
            &plan,
            &inventory,
            Some(local_id.to_hex().as_str()),
        );
        let sources = map.get("target").unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].node_id, peer_id);
    }

    #[test]
    fn plan_v2_hash_is_deterministic_and_changes_with_earlier_wave_sources() {
        let builder_id = node_id(41);
        let peer = node_id(42);
        let target = host(
            "target",
            node_id(40),
            node_config(None, &[builder_id, peer], false),
        );
        let inventory = vec![
            host("peer", peer, node_config(None, &[], true)),
            host("target", node_id(40), node_config(None, &[], false)),
            host("builder", builder_id, node_config(None, &[], false)),
        ];
        let waves = vec![vec!["peer".into()], vec!["target".into()]];
        let with_peer = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder", builder_id)),
            None,
            &inventory,
            &waves,
        );
        let without_peer = distribution_for(
            &target,
            "/nix/store/00000000000000000000000000000000-target",
            Some(&remote_candidate("builder", builder_id)),
            None,
            &inventory,
            &[vec!["target".into()]],
        );
        assert_ne!(with_peer, without_peer);
        let plan_a = minimal_plan(vec![with_peer.clone()]);
        let plan_a2 = minimal_plan(vec![with_peer]);
        let plan_b = minimal_plan(vec![without_peer]);
        assert_eq!(plan_a.plan_hash, plan_a2.plan_hash);
        assert_ne!(plan_a.plan_hash, plan_b.plan_hash);
        let serialized = serde_json::to_value(&plan_a).unwrap();
        assert_eq!(
            serialized["schema_version"],
            serde_json::json!(GITOPS_PLAN_SCHEMA_VERSION)
        );
        assert_eq!(serialized["schema_version"], serde_json::json!(2));
    }
}
