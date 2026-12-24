//! Pure assembly helpers for deterministic GitOps plan documents.

use std::collections::BTreeSet;

use crate::context::AppContext;
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsAuthority, GitOpsBuildCandidate, GitOpsBuildCandidateKind, GitOpsDistribution,
    GitOpsDistributionSource, GitOpsDistributionSourceKind, GitOpsSource, GitOpsWaves,
    SourceSnapshot,
};
use nod_domain::host::HostEntity;
use nod_domain::node_config::{AuthorityKind, NodeConfig};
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
pub fn distribution_for(
    host: &HostEntity,
    target_closure: &str,
    candidate: Option<&GitOpsBuildCandidate>,
    local_node_config: Option<&NodeConfig>,
) -> GitOpsDistribution {
    let local_node_id = local_node_config
        .and_then(|config| config.identity.node_id.clone())
        .filter(|id| !id.is_empty());
    let host_trusts = |node_id: Option<&str>| {
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        host.nod_config.node.as_ref().is_some_and(|node| {
            node.artifacts
                .trusted_nodes
                .iter()
                .any(|trusted| trusted == node_id)
        })
    };
    let local_trusts = |node_id: Option<&str>| {
        let Some(config) = local_node_config else {
            return true;
        };
        let Some(node_id) = node_id.filter(|value| !value.is_empty()) else {
            return false;
        };
        config
            .artifacts
            .trusted_nodes
            .iter()
            .any(|trusted| trusted == node_id)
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
                    GitOpsDistributionSourceKind::BuilderArtifact,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("target pulls directly from the builder artifact source".to_string()),
                ));
            } else if local_trusts(builder_node_id.as_deref()) {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::ExecutorPullFromBuilder,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("executor pulls closure from builder artifact".to_string()),
                ));
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::ExecutorServe,
                    local_node_id.clone(),
                    local_node_id.clone().into_iter().collect(),
                    Some("executor serves imported closure to target".to_string()),
                ));
            } else {
                sources.push(distribution_source(
                    GitOpsDistributionSourceKind::BuilderArtifact,
                    builder_node_id.clone(),
                    builder_node_id.clone().into_iter().collect(),
                    Some("builder artifact source (trust path unavailable)".to_string()),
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
