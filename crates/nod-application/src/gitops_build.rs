//! Deterministic GitOps integration for distributed build plans and
//! daemon-managed campaigns.
//!
//! Planning is evaluation-only: it builds the distributed `BuildPlan`/graph
//! from the pinned source snapshot, target closure attributes and declared
//! builder candidates, never invoking an executor/verifier or activating a
//! target. `off` returns no distributed fields so existing GitOps plans/hashes
//! stay unchanged. `auto` selects the deterministic single-builder fallback
//! before any build when planning is not distributable; `required` fails typed.
//!
//! Execution resumes/starts one campaign per distributed target under the
//! shared coordinator, verifies the plan hash before leasing, and turns the
//! verified target closure into a `RealizedClosure` provenance value so
//! existing G2/G3 target distribution, pull permits, trust checks and rollout
//! semantics apply unchanged.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use nod_domain::build::descriptor::{AuthorityId, CandidateId, IsolationPolicy, PlatformLabel};
use nod_domain::build::error::BuildError;
use nod_domain::build::model::BuildContentRef;
use nod_domain::build::model::{
    BuildAuthorityPolicy, BuildRequest, BuildRequestConstraints, SourcePin,
};
use nod_domain::build::plan::{BuildPlan, BuildPlanLimits, BuildTrustPolicy, DistributedBuildMode};
use nod_domain::build::{
    BuildCandidate, BuildGraph, BuildSystemId, TargetSelector, VerificationMode,
};
use nod_domain::closure::{ClosureProvenance, RealizedClosure};
use nod_domain::control::ScopeSummary;
use nod_domain::errors::NodError;
use nod_domain::gitops::{
    GitOpsDistributedBuild, GitOpsDistributedBuildStatus, GitOpsDistributedBuildTarget, GitOpsPlan,
    GitOpsTargetPlan, SourceSnapshot,
};
use nod_domain::host::HostEntity;
use nod_domain::identity::NodeId;
use nod_domain::node_config::{GitOpsBuildConfig, NodeConfig};
use nod_domain::time::{now, Timestamp};

use crate::build::{BuildPlanSelection, DistributedBuildPlanRequest, DistributedBuildPlanner};
use crate::build_campaign::{BuildCampaignCoordinator, BuildCampaignCoordinatorConfig};
use crate::build_worker::BuildNodeBinding;
use crate::context::AppContext;
use crate::observability::BuildLifecycleEventBridge;

/// One prepared distributed build target (summary + graph for execution).
#[derive(Debug, Clone)]
pub struct PreparedGitOpsBuild {
    /// Target host.
    pub host: String,
    /// Flake closure attribute selector.
    pub closure_attr: String,
    /// Planned status.
    pub status: GitOpsDistributedBuildStatus,
    /// Deterministic build plan when distributed.
    pub plan: Option<BuildPlan>,
    /// Content-addressed graph when distributed.
    pub graph: Option<BuildGraph>,
    /// Deterministic fallback reason when `auto` fell back.
    pub fallback_reason: Option<String>,
}

/// Result of planning distributed builds for one GitOps plan.
#[derive(Debug, Clone, Default)]
pub struct PreparedGitOpsBuilds {
    /// Summary attached to `GitOpsPlan.distributed_build` (None when off).
    pub summary: Option<GitOpsDistributedBuild>,
    /// Per-target prepared entries (plan+graph) for execution.
    pub targets: Vec<PreparedGitOpsBuild>,
}

impl PreparedGitOpsBuilds {
    /// Finds a prepared entry by host name.
    pub fn target(&self, host: &str) -> Option<&PreparedGitOpsBuild> {
        self.targets.iter().find(|entry| entry.host == host)
    }
}

/// Computes deterministic distributed build plans/fallback decisions for the
/// planned GitOps targets. Never builds or activates anything.
pub async fn plan_gitops_distributed_builds(
    ctx: &AppContext,
    config: &GitOpsBuildConfig,
    inventory: &[HostEntity],
    targets: &[GitOpsTargetPlan],
    snapshot: &SourceSnapshot,
    scope: &ScopeSummary,
) -> Result<PreparedGitOpsBuilds, NodError> {
    if config.distributed == DistributedBuildMode::Off {
        return Ok(PreparedGitOpsBuilds::default());
    }
    let registry = ctx.build_registry().ok_or_else(|| {
        NodError::config(
            "gitops.build.distributed requires a bound distributed build adapter registry",
        )
    })?;
    let node_config = ctx.node_config();
    let build_config = node_config.map(|node| node.build.clone()).ok_or_else(|| {
        NodError::config("distributed GitOps builds require a node configuration")
    })?;
    let adapter_id = build_config.adapters.first().cloned().ok_or_else(|| {
        NodError::config(
            "gitops.build.distributed requires at least one adapter in [build].adapters",
        )
    })?;
    let descriptor = registry.descriptor(&adapter_id)?;
    let source_digest = snapshot
        .digest
        .as_deref()
        .and_then(|value| nod_domain::build::CanonicalDigest::parse(value).ok());
    let source_locator = format!("path:{}", snapshot.source_path.display());
    let source = SourcePin::pinned(
        snapshot.revision.clone(),
        source_digest,
        Some(source_locator),
    )
    .map_err(NodError::from)?;
    let planner = DistributedBuildPlanner::new(registry.clone());
    let mut prepared = Vec::new();
    let mut summary_targets = Vec::new();
    for target_plan in targets {
        if !target_plan.drifted {
            continue;
        }
        let Some(host) = inventory.iter().find(|host| host.name == target_plan.host) else {
            continue;
        };
        let closure_attr = target_plan
            .closure_attr
            .clone()
            .or_else(|| host.closure_attr.clone());
        let Some(closure_attr) = closure_attr else {
            continue;
        };
        let selector = closure_attr.trim_start_matches('#').to_string();
        if selector.trim().is_empty() {
            continue;
        }
        let candidates = distributed_candidates(
            ctx,
            config,
            host,
            target_plan,
            inventory,
            node_config,
            &build_config,
            &adapter_id,
            &descriptor,
        );
        let pool_selectors =
            nod_domain::build::normalize_pool_selectors(&config.pool).map_err(NodError::from)?;
        let trusted_nodes = trusted_builder_nodes(node_config);
        let authority_id = coordinator_authority_id(ctx, node_config)?;
        let mut authority_scope = scope.targets.clone();
        if !scope.all && authority_scope.is_empty() {
            authority_scope.push(target_plan.host.clone());
        }
        let authority = BuildAuthorityPolicy {
            authority_id,
            scope: authority_scope,
            tenant: node_config.and_then(|node| node.trust.tenant.clone()),
            trust_domain: node_config.and_then(|node| node.trust.trust_domain.clone()),
        };
        let limits = BuildPlanLimits {
            max_parallel: u32::try_from(config.max_parallel)
                .unwrap_or(u32::MAX)
                .max(1),
            max_retries: build_config.max_retries,
            step_timeout_ms: Some(build_config.step_timeout_secs.saturating_mul(1000)),
            lease_ttl_secs: build_config.lease_ttl_secs,
            batching: build_config.batching,
        };
        let request = DistributedBuildPlanRequest {
            request: BuildRequest {
                adapter_id: adapter_id.clone(),
                source: source.clone(),
                targets: vec![TargetSelector::parse(&selector).map_err(NodError::from)?],
                verification: Some(config.verification),
                constraints: BuildRequestConstraints {
                    allow_fixed_output: false,
                    allow_network: false,
                    allow_impure_evaluation: false,
                    max_steps: nod_domain::build::model::MAX_GRAPH_STEPS,
                    max_parallel: Some(limits.max_parallel),
                    max_retries: Some(limits.max_retries),
                    step_timeout_ms: limits.step_timeout_ms,
                },
                authority: Some(authority.clone()),
                campaign_id: None,
                metadata: BTreeMap::new(),
            },
            mode: config.distributed,
            verification: config.verification,
            planner_config: nod_domain::ports::build::BuildPlannerConfig {
                settings: build_config.adapter_settings.clone(),
            },
            pool_selectors: pool_selectors.clone(),
            candidates,
            trust: BuildTrustPolicy {
                trusted_builder_node_ids: trusted_nodes,
                distribution_trusted_nodes: Vec::new(),
                trust_local: true,
                allow_untrusted_verified_builders: config.verification
                    != VerificationMode::TrustedBuilder,
                require_signed_outputs: true,
            },
            authority,
            limits,
            metadata: BTreeMap::new(),
        };
        let selection = planner.plan(&request).await.map_err(|error| match error {
            NodError::Build(error) => NodError::build(
                BuildError::from_code(
                    error.code(),
                    format!("target `{}`: {}", target_plan.host, error.detail()),
                )
                .unwrap_or(error),
            ),
            other => other,
        })?;
        match selection {
            BuildPlanSelection::Distributed { plan, graph } => {
                let plan = *plan;
                let graph = *graph;
                summary_targets.push(GitOpsDistributedBuildTarget {
                    host: target_plan.host.clone(),
                    closure_attr: closure_attr.clone(),
                    status: GitOpsDistributedBuildStatus::Distributed,
                    plan: Some(Box::new(plan.clone())),
                    fallback_reason: None,
                });
                prepared.push(PreparedGitOpsBuild {
                    host: target_plan.host.clone(),
                    closure_attr,
                    status: GitOpsDistributedBuildStatus::Distributed,
                    plan: Some(plan),
                    graph: Some(graph),
                    fallback_reason: None,
                });
            }
            BuildPlanSelection::Fallback { reason, .. } => {
                summary_targets.push(GitOpsDistributedBuildTarget {
                    host: target_plan.host.clone(),
                    closure_attr: closure_attr.clone(),
                    status: GitOpsDistributedBuildStatus::Fallback,
                    plan: None,
                    fallback_reason: Some(reason.clone()),
                });
                prepared.push(PreparedGitOpsBuild {
                    host: target_plan.host.clone(),
                    closure_attr,
                    status: GitOpsDistributedBuildStatus::Fallback,
                    plan: None,
                    graph: None,
                    fallback_reason: Some(reason),
                });
            }
            BuildPlanSelection::Disabled => {
                return Err(NodError::build(BuildError::NotDistributable(
                    "distributed build selection returned disabled despite non-off mode".into(),
                )));
            }
        }
    }
    summary_targets.sort_by(|left, right| {
        left.host
            .cmp(&right.host)
            .then_with(|| left.closure_attr.cmp(&right.closure_attr))
    });
    prepared.sort_by(|left, right| {
        left.host
            .cmp(&right.host)
            .then_with(|| left.closure_attr.cmp(&right.closure_attr))
    });
    let summary = GitOpsDistributedBuild {
        mode: config.distributed,
        verification: config.verification,
        targets: summary_targets,
    };
    Ok(PreparedGitOpsBuilds {
        summary: Some(summary),
        targets: prepared,
    })
}

fn trusted_builder_nodes(node_config: Option<&NodeConfig>) -> Vec<NodeId> {
    // Security coupling (design §4.1): `[store.trust].trusted_nodes` is the
    // single node trust list for store pulling and distributed-builder trust.
    // Generic artifact trust (`[artifacts].trusted_nodes`) never grants store
    // or builder eligibility.
    let mut nodes = Vec::new();
    if let Some(node) = node_config {
        nodes.extend(node.store.trust.trusted_nodes.iter().copied());
    }
    nodes.sort();
    nodes.dedup();
    nodes
}

fn coordinator_authority_id(
    ctx: &AppContext,
    node_config: Option<&NodeConfig>,
) -> Result<AuthorityId, NodError> {
    let raw = ctx
        .node_keypair()
        .map(|keypair| keypair.node_id().to_hex())
        .or_else(|| {
            node_config
                .and_then(|node| node.identity.node_id.clone())
                .filter(|value| !value.is_empty())
        })
        .unwrap_or_else(|| "local".into());
    AuthorityId::parse(&raw).map_err(NodError::from)
}

#[allow(clippy::too_many_arguments)]
fn distributed_candidates(
    ctx: &AppContext,
    config: &GitOpsBuildConfig,
    target: &HostEntity,
    target_plan: &GitOpsTargetPlan,
    inventory: &[HostEntity],
    node_config: Option<&NodeConfig>,
    build_config: &nod_domain::build::BuildConfig,
    adapter_id: &BuildSystemId,
    descriptor: &nod_domain::build::BuildSystemDescriptor,
) -> Vec<BuildCandidate> {
    let mut ordered: Vec<BuildCandidate> = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |candidate: BuildCandidate| {
        if seen.insert(candidate.candidate_id.as_str().to_string()) {
            ordered.push(candidate);
        }
    };
    let local_node_id = ctx
        .node_keypair()
        .map(|keypair| keypair.node_id())
        .or_else(|| {
            node_config.and_then(|node| {
                node.identity
                    .node_id
                    .as_deref()
                    .and_then(|value| NodeId::parse_hex(value).ok())
            })
        });
    let local_platforms = if build_config.platforms.is_empty() {
        vec![current_platform()]
    } else {
        build_config.platforms.clone()
    };
    let make_candidate = |candidate_id: &str,
                          node_id: NodeId,
                          local: bool,
                          kind: &str,
                          selector: Option<String>,
                          platforms: Vec<PlatformLabel>,
                          features: Vec<nod_domain::build::FeatureLabel>,
                          slots: u32| {
        BuildCandidate {
            candidate_id: CandidateId::parse(candidate_id).expect("candidate id is bounded"),
            node_id: Some(node_id),
            local,
            kind: Some(kind.to_string()),
            selector,
            adapters: vec![adapter_id.clone()],
            platforms,
            features,
            verification_modes: descriptor.verification_modes.clone(),
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: descriptor.network_policies.clone(),
            max_slots: slots.max(1),
            metadata: BTreeMap::new(),
        }
    };
    let local_builder_eligible =
        node_config.is_some_and(|node| node.is_build_builder() && node.store.serve.enabled);
    let pool = &config.pool;
    for selector in pool {
        match selector.as_str() {
            "local" => {
                if let (Some(node_id), true) = (local_node_id, local_builder_eligible) {
                    push(make_candidate(
                        "local",
                        node_id,
                        true,
                        "pool_local",
                        Some("local".into()),
                        local_platforms.clone(),
                        build_config.features.clone(),
                        build_config.slots,
                    ));
                }
            }
            "target" => {
                if config.allow_self_build {
                    if let Some(candidate) = distributed_host_candidate(
                        target,
                        target.is_self,
                        local_node_id,
                        adapter_id,
                        descriptor,
                        Some("target".into()),
                        node_config,
                    ) {
                        push(candidate);
                    }
                }
            }
            selector if selector.starts_with("tag:") => {
                let tag = selector.trim_start_matches("tag:");
                let mut hosts: Vec<&HostEntity> =
                    inventory.iter().filter(|host| host.has_tag(tag)).collect();
                hosts.sort_by(|left, right| left.name.cmp(&right.name));
                for host in hosts {
                    if let Some(candidate) = distributed_host_candidate(
                        host,
                        host.is_self,
                        local_node_id,
                        adapter_id,
                        descriptor,
                        Some(selector.to_string()),
                        node_config,
                    ) {
                        push(candidate);
                    }
                }
            }
            selector if selector.starts_with("role:") => {
                let role = selector.trim_start_matches("role:");
                let mut hosts: Vec<&HostEntity> = inventory
                    .iter()
                    .filter(|host| host.matches_role(role))
                    .collect();
                hosts.sort_by(|left, right| left.name.cmp(&right.name));
                for host in hosts {
                    if let Some(candidate) = distributed_host_candidate(
                        host,
                        host.is_self,
                        local_node_id,
                        adapter_id,
                        descriptor,
                        Some(selector.to_string()),
                        node_config,
                    ) {
                        push(candidate);
                    }
                }
            }
            exact => {
                if let Some(host) = inventory.iter().find(|host| host.name == exact) {
                    if let Some(candidate) = distributed_host_candidate(
                        host,
                        host.is_self,
                        local_node_id,
                        adapter_id,
                        descriptor,
                        Some(exact.to_string()),
                        node_config,
                    ) {
                        push(candidate);
                    }
                }
            }
        }
    }
    // If the pool is empty, allow an eligible target itself only when
    // self-build is configured; otherwise auto falls back to G2 placement.
    if pool.is_empty() && config.allow_self_build && !target_plan.host.is_empty() {
        if let Some(candidate) = distributed_host_candidate(
            target,
            target.is_self,
            local_node_id,
            adapter_id,
            descriptor,
            None,
            node_config,
        ) {
            push(candidate);
        }
    }
    let _ = target_plan;
    ordered
}

fn distributed_host_candidate(
    host: &HostEntity,
    allow_local: bool,
    local_node_id: Option<NodeId>,
    adapter_id: &BuildSystemId,
    descriptor: &nod_domain::build::BuildSystemDescriptor,
    selector: Option<String>,
    local_node_config: Option<&NodeConfig>,
) -> Option<BuildCandidate> {
    let is_self = host.is_self && allow_local;
    let node_id = if is_self {
        local_node_id.or(host.node_id)?
    } else {
        host.node_id?
    };
    if is_self {
        let node = local_node_config?;
        if !node.is_build_builder() || !node.store.serve.enabled {
            return None;
        }
        if !node.build.adapters.contains(adapter_id) {
            return None;
        }
        let platforms = if node.build.platforms.is_empty() {
            vec![current_platform()]
        } else {
            node.build.platforms.clone()
        };
        return Some(BuildCandidate {
            candidate_id: CandidateId::parse(host.name.as_str()).ok()?,
            node_id: Some(node_id),
            local: true,
            kind: Some("target_self".into()),
            selector,
            adapters: vec![adapter_id.clone()],
            platforms,
            features: node.build.features.clone(),
            verification_modes: descriptor.verification_modes.clone(),
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: descriptor.network_policies.clone(),
            max_slots: node.build.slots.max(1),
            metadata: BTreeMap::new(),
        });
    }
    let node = host.nod_config.node.as_ref()?;
    let advertises_execute = node
        .capabilities
        .enabled
        .iter()
        .any(|capability| capability.as_str() == "build.execute")
        || host
            .expected_capabilities
            .iter()
            .any(|capability| capability.as_str() == "build.execute");
    if !advertises_execute
        || !node.store.serve.enabled
        || !node
            .capabilities
            .enabled
            .iter()
            .any(|capability| capability.as_str() == "store.serve")
    {
        return None;
    }
    if !node.build.adapters.contains(adapter_id) {
        return None;
    }
    if node.build.platforms.is_empty() {
        return None;
    }
    Some(BuildCandidate {
        candidate_id: CandidateId::parse(host.name.as_str()).ok()?,
        node_id: Some(node_id),
        local: false,
        kind: Some("pool_host".into()),
        selector,
        adapters: vec![adapter_id.clone()],
        platforms: node.build.platforms.clone(),
        features: node.build.features.clone(),
        verification_modes: descriptor.verification_modes.clone(),
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: descriptor.network_policies.clone(),
        max_slots: node.build.slots.max(1),
        metadata: BTreeMap::new(),
    })
}

fn current_platform() -> PlatformLabel {
    let value = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
    PlatformLabel::parse(&value).unwrap_or_else(|_| {
        PlatformLabel::parse("linux").expect("built-in fallback platform label is valid")
    })
}

/// Runs or resumes one GitOps distributed campaign for a prepared target and
/// returns the realized final closure with builder/artifact provenance.
pub async fn execute_gitops_distributed_target(
    ctx: &AppContext,
    prepared: &PreparedGitOpsBuild,
    expected_closure: Option<&str>,
) -> Result<RealizedClosure, NodError> {
    let (Some(plan), Some(graph)) = (prepared.plan.as_ref(), prepared.graph.as_ref()) else {
        return Err(NodError::config(format!(
            "target `{}` has no distributed build plan to execute",
            prepared.host
        )));
    };
    plan.verify_against_graph(graph)?;
    plan.verify_hash()?;
    let coordinator = coordinator_for_context(ctx)?;
    let campaign_id =
        nod_domain::build::descriptor::CampaignId::parse(&plan.plan_id).map_err(NodError::from)?;
    let timeout_ms = plan
        .limits
        .step_timeout_ms
        .unwrap_or(30 * 60 * 1000)
        .saturating_mul(u64::try_from(graph.steps.len()).unwrap_or(1).max(1))
        .saturating_mul(u64::from(plan.limits.max_retries).saturating_add(1))
        / 2;
    let timeout_ms = timeout_ms.clamp(60_000, 6 * 60 * 60 * 1000);
    let deadline =
        now() + chrono::Duration::milliseconds(i64::try_from(timeout_ms).unwrap_or(3_600_000));
    let state = coordinator
        .drive_campaign(
            &campaign_id,
            plan,
            graph,
            deadline,
            Duration::from_millis(150),
        )
        .await?;
    if state.plan_hash != plan.plan_hash {
        return Err(NodError::build(BuildError::PlanMismatch(format!(
            "persisted campaign plan hash {} does not match target plan {}",
            state.plan_hash, plan.plan_hash
        ))));
    }
    if !state.phase.is_terminal()
        || state.phase != nod_domain::build::state::BuildCampaignPhase::Completed
    {
        let error = match &state.failure {
            Some(failure) => failure.to_error()?,
            None => BuildError::ExecutionFailed(format!(
                "campaign `{campaign_id}` finished in phase {}",
                state.phase.as_str()
            )),
        };
        return Err(NodError::build(error));
    }
    let target_ref = graph.targets.first().ok_or_else(|| {
        NodError::build(BuildError::GraphInvalid(
            "graph has no target outputs".into(),
        ))
    })?;
    let step_state = state.steps.get(&target_ref.step_id).ok_or_else(|| {
        NodError::build(BuildError::StateInconsistent(format!(
            "campaign state is missing target step `{}`",
            target_ref.step_id
        )))
    })?;
    let evidence = step_state
        .outputs
        .iter()
        .find(|evidence| evidence.output == target_ref.output)
        .ok_or_else(|| {
            NodError::build(BuildError::OutputMismatch(format!(
                "campaign state has no evidence for target output `{}:{}`",
                target_ref.step_id, target_ref.output
            )))
        })?;
    let closure_reference = match &evidence.reference {
        BuildContentRef::StoreClosure(reference) => reference,
        BuildContentRef::Artifact(_) => {
            return Err(NodError::build(BuildError::OutputMismatch(
                "distributed build output evidence did not carry a store closure reference".into(),
            )))
        }
    };
    closure_reference
        .validate()
        .map_err(|error| NodError::build(BuildError::VerificationFailed(error.to_string())))?;
    let path = closure_reference.root.clone();
    if let Some(expected) = expected_closure {
        if !expected.is_empty() && path != expected {
            return Err(NodError::build(BuildError::OutputMismatch(format!(
                "distributed build produced `{path}` but target `{}` declared `{expected}`",
                prepared.host
            ))));
        }
    }
    let builder_node_id = evidence.provenance.builder_node_id;
    if closure_reference.source_node_id != builder_node_id {
        return Err(NodError::build(BuildError::OutputMismatch(format!(
            "store closure reference signer {} does not match output builder {}",
            closure_reference.source_node_id, builder_node_id
        ))));
    }
    let builder = plan
        .candidates
        .iter()
        .find(|candidate| candidate.node_id == Some(builder_node_id))
        .map(|candidate| candidate.candidate_id.to_string())
        .unwrap_or_else(|| builder_node_id.to_hex());
    Ok(RealizedClosure {
        target: prepared.host.clone(),
        path: std::path::PathBuf::from(path),
        provenance: Some(ClosureProvenance {
            builder,
            builder_node_id: Some(builder_node_id.to_hex()),
            store_closure: Some(closure_reference.clone()),
        }),
    })
}

fn coordinator_for_context(ctx: &AppContext) -> Result<Arc<BuildCampaignCoordinator>, NodError> {
    if let Some(coordinator) = ctx.build_coordinator() {
        return Ok(coordinator);
    }
    let keypair = ctx
        .node_keypair()
        .ok_or_else(|| NodError::config("distributed build campaign requires a node keypair"))?;
    let config = ctx
        .node_config()
        .map(|node| node.build.clone())
        .unwrap_or_default();
    let state_store = ctx
        .build_state_store()
        .ok_or_else(|| NodError::config("distributed build requires a campaign state store"))?;
    let artifacts = ctx.build_artifacts().ok_or_else(|| {
        NodError::config("distributed build requires a build artifact transfer adapter")
    })?;
    let transport = ctx
        .build_transport()
        .ok_or_else(|| NodError::config("distributed build requires a build transport adapter"))?;
    let registry = ctx
        .build_registry()
        .ok_or_else(|| NodError::config("distributed build requires an adapter registry"))?;
    let events = ctx.event_sink().map(|sink| {
        Arc::new(BuildLifecycleEventBridge::new(sink))
            as Arc<dyn nod_domain::ports::build::BuildEventSinkPort>
    });
    let audit = ctx.audit_store().ok();
    Ok(Arc::new(BuildCampaignCoordinator::new(
        BuildCampaignCoordinatorConfig {
            keypair,
            config,
            binding: BuildNodeBinding {
                tenant: ctx.node_config().and_then(|node| node.trust.tenant.clone()),
                trust_domain: ctx
                    .node_config()
                    .and_then(|node| node.trust.trust_domain.clone()),
            },
            state_store,
            lock: ctx.build_lock(),
            artifacts,
            transport,
            registry,
            policy: None,
            events,
            usage: None,
            audit,
        },
    )))
}

/// Ensures the GitOps plan's embedded distributed summary matches a freshly
/// recomputed preparation (plan hash binding before build/transfer/activation).
pub fn verify_distributed_summary(
    summary: Option<&GitOpsDistributedBuild>,
    prepared: &PreparedGitOpsBuilds,
) -> Result<(), NodError> {
    let Some(expected) = summary else {
        return Ok(());
    };
    let Some(actual) = prepared.summary.as_ref() else {
        return Err(NodError::build(BuildError::PlanMismatch(
            "GitOps plan expects distributed build plans but none were recomputed".into(),
        )));
    };
    if expected.mode != actual.mode || expected.verification != actual.verification {
        return Err(NodError::build(BuildError::PlanMismatch(
            "GitOps distributed build policy changed since plan approval".into(),
        )));
    }
    let expected_by_host: BTreeMap<(&str, &str), &GitOpsDistributedBuildTarget> = expected
        .targets
        .iter()
        .map(|target| ((target.host.as_str(), target.closure_attr.as_str()), target))
        .collect();
    let actual_by_host: BTreeMap<(&str, &str), &GitOpsDistributedBuildTarget> = actual
        .targets
        .iter()
        .map(|target| ((target.host.as_str(), target.closure_attr.as_str()), target))
        .collect();
    if expected_by_host.len() != actual_by_host.len() {
        return Err(NodError::build(BuildError::PlanMismatch(
            "GitOps distributed build target set changed since plan approval".into(),
        )));
    }
    for (key, expected_target) in expected_by_host {
        let Some(actual_target) = actual_by_host.get(&key) else {
            return Err(NodError::build(BuildError::PlanMismatch(format!(
                "GitOps distributed build target `{}` disappeared since plan approval",
                key.0
            ))));
        };
        if expected_target.status != actual_target.status {
            return Err(NodError::build(BuildError::PlanMismatch(format!(
                "GitOps distributed build status for `{}` changed since plan approval",
                key.0
            ))));
        }
        match (&expected_target.plan, &actual_target.plan) {
            (Some(expected_plan), Some(actual_plan)) => {
                if expected_plan.plan_hash != actual_plan.plan_hash
                    || expected_plan.graph_digest != actual_plan.graph_digest
                {
                    return Err(NodError::build(BuildError::PlanMismatch(format!(
                        "GitOps distributed build plan hash/graph for `{}` changed since plan approval",
                        key.0
                    ))));
                }
            }
            (None, None) => {
                if expected_target.fallback_reason != actual_target.fallback_reason {
                    return Err(NodError::build(BuildError::PlanMismatch(format!(
                        "GitOps distributed fallback decision for `{}` changed since plan approval",
                        key.0
                    ))));
                }
            }
            _ => {
                return Err(NodError::build(BuildError::PlanMismatch(format!(
                    "GitOps distributed/fallback selection for `{}` changed since plan approval",
                    key.0
                ))));
            }
        }
    }
    Ok(())
}

/// Attaches a freshly computed distributed summary to a GitOps plan using the
/// same scope/source inputs used for execution.
pub async fn attach_gitops_distributed_build(
    ctx: &AppContext,
    plan: &mut GitOpsPlan,
    inventory: &[HostEntity],
    snapshot: &SourceSnapshot,
    build_config: &GitOpsBuildConfig,
) -> Result<PreparedGitOpsBuilds, NodError> {
    let prepared = plan_gitops_distributed_builds(
        ctx,
        build_config,
        inventory,
        &plan.targets,
        snapshot,
        &plan.scope,
    )
    .await?;
    plan.distributed_build = prepared.summary.clone();
    Ok(prepared)
}

/// Utility used by callers that need the deadline/summary before starting.
#[allow(dead_code)]
pub fn campaign_deadline(plan: &BuildPlan, graph: &BuildGraph) -> Timestamp {
    let timeout_ms = plan
        .limits
        .step_timeout_ms
        .unwrap_or(30 * 60 * 1000)
        .saturating_mul(u64::try_from(graph.steps.len()).unwrap_or(1).max(1));
    let clamped = timeout_ms.clamp(60_000, 6 * 60 * 60 * 1000);
    now() + chrono::Duration::milliseconds(i64::try_from(clamped).unwrap_or(3_600_000))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use nod_domain::build::descriptor::{
        ActionKind, ActionSchema, BuildRebuildSupport, BuildRequirements, OutputName,
    };
    use nod_domain::build::model::{
        ActionEnvelope, BuildGraph, BuildOutputSpec, BuildStep, CanonicalDigest, OutputRef,
    };
    use nod_domain::build::BuildSystemDescriptor;
    use nod_domain::gitops::GitOpsTargetStatus;
    use nod_domain::health::DeploymentReport;
    use nod_domain::host::BuilderHost;
    use nod_domain::identity::NodeKeypair;
    use nod_domain::node_config::NodeConfig;
    use nod_domain::ports::build::{
        BuildPlannerConfig, BuildPlannerOutcome, BuildPlannerPort, BuildSystemAdapter,
    };
    use nod_domain::ports::deployer::DeployerPort;
    use nod_domain::ports::evaluator::EvaluatorPort;

    use crate::build::InMemoryBuildAdapterRegistry;

    #[test]
    fn builder_trust_coupling_uses_store_trust_only() {
        let store_trusted = NodeKeypair::from_secret_bytes([51; 32]).node_id();
        let artifact_trusted = NodeKeypair::from_secret_bytes([52; 32]).node_id();
        let mut config = NodeConfig::default();
        config.store.trust.trusted_nodes = vec![store_trusted];
        config.artifacts.trusted_nodes = vec![artifact_trusted.to_hex()];
        assert_eq!(
            trusted_builder_nodes(Some(&config)),
            vec![store_trusted],
            "builder trust must come from [store.trust].trusted_nodes only"
        );
    }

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
        ) -> Result<std::path::PathBuf, NodError> {
            Err(NodError::internal("unused"))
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
        ) -> Result<Option<std::path::PathBuf>, NodError> {
            Ok(None)
        }
        async fn deploy_and_activate(
            &self,
            _host: &HostEntity,
            _closure: &std::path::Path,
            _action: &str,
            _verbose: bool,
        ) -> Result<DeploymentReport, NodError> {
            Err(NodError::internal("unused"))
        }
        async fn rollback(&self, _host: &HostEntity) -> Result<(), NodError> {
            Err(NodError::internal("unused"))
        }
    }

    enum FakePlan {
        Distributable(String),
        NotDistributable,
    }

    struct FakePlanner {
        outcome: Mutex<FakePlan>,
    }

    #[async_trait]
    impl BuildPlannerPort for FakePlanner {
        async fn plan(
            &self,
            request: &BuildRequest,
            _config: &BuildPlannerConfig,
        ) -> Result<BuildPlannerOutcome, NodError> {
            let outcome = self.outcome.lock().unwrap();
            match &*outcome {
                FakePlan::NotDistributable => Ok(BuildPlannerOutcome::not_distributable(
                    "fake graph not distributable",
                    nod_domain::build::BuildFallback::single_builder_closure("not distributable"),
                )),
                FakePlan::Distributable(tag) => {
                    let adapter = request.adapter_id.clone();
                    let expected = CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
                    let step_id = format!("leaf-{tag}");
                    let step = BuildStep {
                        id: nod_domain::build::StepId::parse(&step_id).map_err(NodError::from)?,
                        action: ActionEnvelope::new(
                            adapter.clone(),
                            ActionKind::parse("fake.action").unwrap(),
                            1,
                            format!("payload-{tag}").into_bytes(),
                        )?,
                        inputs: Vec::new(),
                        depends_on: Vec::new(),
                        outputs: vec![BuildOutputSpec {
                            name: OutputName::parse("out").unwrap(),
                            expected_identity: Some(expected),
                            verification_hints: BTreeMap::new(),
                        }],
                        requirements: BuildRequirements {
                            systems: vec![PlatformLabel::parse("linux").unwrap()],
                            rebuild_verifiability:
                                nod_domain::build::RebuildVerifiability::ContentAddressed,
                            ..BuildRequirements::default()
                        },
                        metadata: BTreeMap::new(),
                    };
                    let targets = vec![OutputRef {
                        step_id: step.id.clone(),
                        output: OutputName::parse("out").unwrap(),
                    }];
                    let graph = BuildGraph::new(
                        request.source.clone(),
                        adapter,
                        "1",
                        1,
                        vec![step],
                        targets,
                        BTreeMap::new(),
                        None,
                    )?;
                    Ok(BuildPlannerOutcome::distributable(graph))
                }
            }
        }
    }

    struct FakeAdapter {
        planner: Arc<FakePlanner>,
        descriptor: BuildSystemDescriptor,
    }

    impl BuildSystemAdapter for FakeAdapter {
        fn descriptor(&self) -> BuildSystemDescriptor {
            self.descriptor.clone()
        }
        fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
            Some(self.planner.clone())
        }
    }

    fn fake_descriptor() -> BuildSystemDescriptor {
        BuildSystemDescriptor {
            adapter_id: BuildSystemId::parse("fake").unwrap(),
            adapter_version: "1".into(),
            descriptor_schema_version: 1,
            action_schemas: vec![ActionSchema {
                action_kind: ActionKind::parse("fake.action").unwrap(),
                schema_version: 1,
            }],
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: Vec::new(),
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![nod_domain::build::NetworkPolicy::None],
            supports_distributed_graph: true,
            rebuild_support: BuildRebuildSupport {
                comparable: true,
                content_addressed: true,
                requires_explicit_opt_in: true,
            },
            metadata: BTreeMap::new(),
        }
    }

    fn test_context(outcome: FakePlan, trusted: Option<NodeId>) -> (AppContext, Arc<FakePlanner>) {
        let planner = Arc::new(FakePlanner {
            outcome: Mutex::new(outcome),
        });
        let adapter: Arc<dyn BuildSystemAdapter> = Arc::new(FakeAdapter {
            planner: planner.clone(),
            descriptor: fake_descriptor(),
        });
        let registry = Arc::new(InMemoryBuildAdapterRegistry::with_adapters([adapter]).unwrap());
        let mut config = NodeConfig::parse(
            r#"
[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["desired.gitops", "build.execute", "store.serve", "store.pull"]
[build]
adapters = ["fake"]
[store.serve]
enabled = true
"#,
        )
        .unwrap();
        if let Some(node_id) = trusted {
            config.store.trust.trusted_nodes = vec![node_id];
        }
        let ctx = AppContext::new(
            Arc::new(NoEvaluator),
            Arc::new(NoDeployer),
            Arc::new(NoDeployer),
        )
        .with_node_config(config)
        .with_build_registry(registry);
        (ctx, planner)
    }

    fn builder_host(name: &str, node_id: NodeId) -> HostEntity {
        let node = NodeConfig::parse(
            r#"
[identity]
node_id = "8a88e3dd7409f195fd52db2d3cba5d72ca6709bf1d94121bf3748801b40f6f5c"

[transport.iroh]
enabled = true

[capabilities]
enabled = ["build.execute", "store.serve", "store.pull"]
[store.serve]
enabled = true
[build]
adapters = ["fake"]
slots = 2
platforms = ["linux"]
"#,
        )
        .unwrap();
        let mut host = HostEntity::new(name, format!("{name}-ticket"), false);
        host.node_id = Some(node_id);
        host.tags = vec!["builder".into()];
        host.expected_capabilities =
            vec![nod_domain::capability::NodeCapabilityId::parse("build.execute").unwrap()];
        host.nod_config.node = Some(node);
        host
    }

    fn target_host(name: &str) -> HostEntity {
        HostEntity::new(name, format!("{name}-ticket"), false)
    }

    fn target_plan(host: &str) -> GitOpsTargetPlan {
        GitOpsTargetPlan {
            host: host.into(),
            closure_attr: Some(format!(
                "#nixosConfigurations.{host}.config.system.build.toplevel"
            )),
            declared: None,
            current_closure: None,
            target_closure: Some("/nix/store/00000000000000000000000000000000-target".into()),
            drifted: true,
            status: GitOpsTargetStatus::Planned,
            detail: None,
            execution: nod_domain::gitops::GitOpsExecutionKind::Capability,
            wave: None,
            depends_on: Vec::new(),
            candidates: Vec::new(),
        }
    }

    fn snapshot() -> SourceSnapshot {
        SourceSnapshot {
            revision: "rev-1".into(),
            source_path: "/nix/store/00000000000000000000000000000000-source".into(),
            digest: None,
            pinned: true,
        }
    }

    fn config(
        distributed: DistributedBuildMode,
        verification: VerificationMode,
    ) -> GitOpsBuildConfig {
        GitOpsBuildConfig {
            pool: vec!["tag:builder".into()],
            allow_self_build: false,
            allow_local_fallback: false,
            max_parallel: 2,
            distributed,
            verification,
        }
    }

    fn scope() -> ScopeSummary {
        ScopeSummary {
            targets: vec!["target".into()],
            all: false,
            tag: None,
            role: None,
        }
    }

    fn minimal_gitops_plan(distributed: Option<GitOpsDistributedBuild>) -> GitOpsPlan {
        GitOpsPlan {
            schema_version: nod_domain::gitops::GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: "rev-1".into(),
            source: nod_domain::gitops::GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: "rev-1".into(),
                source_path: "/nix/store/00000000000000000000000000000000-source".into(),
                digest: None,
                pinned: true,
            },
            scope: scope(),
            targets: vec![target_plan("target")],
            build_groups: Vec::new(),
            distribution: Vec::new(),
            waves: nod_domain::gitops::GitOpsWaves {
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
            authority: nod_domain::gitops::GitOpsAuthority::default(),
            distributed_build: distributed,
            integrations: Vec::new(),
            config_gate: None,
            plan_hash: String::new(),
        }
        .with_hash()
    }

    #[tokio::test]
    async fn off_mode_is_parity_and_never_contacts_registry() {
        let (ctx, _planner) = test_context(FakePlan::NotDistributable, None);
        let prepared = plan_gitops_distributed_builds(
            &ctx,
            &config(DistributedBuildMode::Off, VerificationMode::TrustedBuilder),
            &[
                target_host("target"),
                builder_host(
                    "builder-a",
                    NodeKeypair::from_secret_bytes([11; 32]).node_id(),
                ),
            ],
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap();
        assert!(prepared.summary.is_none());
        assert!(prepared.targets.is_empty());
        let plan = minimal_gitops_plan(None);
        let serialized = serde_json::to_string(&plan).unwrap();
        assert!(!serialized.contains("distributed_build"));
    }

    #[tokio::test]
    async fn auto_fallback_and_required_failure_include_failed_build_candidates() {
        let builder_id = NodeKeypair::from_secret_bytes([11; 32]).node_id();
        let (ctx, _) = test_context(FakePlan::NotDistributable, Some(builder_id));
        let inventory = vec![target_host("target"), builder_host("builder-a", builder_id)];
        let mut failed_candidate = target_plan("target");
        failed_candidate.status = GitOpsTargetStatus::Failed;
        failed_candidate.detail = Some("no eligible build candidate".into());
        let auto = plan_gitops_distributed_builds(
            &ctx,
            &config(DistributedBuildMode::Auto, VerificationMode::TrustedBuilder),
            &inventory,
            std::slice::from_ref(&failed_candidate),
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap();
        let summary = auto.summary.as_ref().unwrap();
        assert_eq!(summary.targets.len(), 1);
        assert_eq!(
            summary.targets[0].status,
            GitOpsDistributedBuildStatus::Fallback
        );
        let error = plan_gitops_distributed_builds(
            &ctx,
            &config(
                DistributedBuildMode::Required,
                VerificationMode::TrustedBuilder,
            ),
            &inventory,
            &[failed_candidate],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::NotDistributable(_))
        ));
    }

    #[tokio::test]
    async fn auto_fallback_required_failure_and_verification_no_downgrade() {
        let builder_id = NodeKeypair::from_secret_bytes([11; 32]).node_id();
        let (ctx, _) = test_context(FakePlan::NotDistributable, Some(builder_id));
        let inventory = vec![target_host("target"), builder_host("builder-a", builder_id)];
        let auto = plan_gitops_distributed_builds(
            &ctx,
            &config(DistributedBuildMode::Auto, VerificationMode::TrustedBuilder),
            &inventory,
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap();
        let summary = auto.summary.as_ref().unwrap();
        assert_eq!(summary.mode, DistributedBuildMode::Auto);
        assert_eq!(summary.targets.len(), 1);
        assert_eq!(
            summary.targets[0].status,
            GitOpsDistributedBuildStatus::Fallback
        );
        assert!(summary.targets[0].plan.is_none());
        assert!(summary.targets[0]
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("not distributable"));

        let error = plan_gitops_distributed_builds(
            &ctx,
            &config(
                DistributedBuildMode::Required,
                VerificationMode::TrustedBuilder,
            ),
            &inventory,
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::NotDistributable(_))
        ));

        // Auto never downgrades an explicit stronger verification policy to
        // the unverified single-builder fallback.
        let error = plan_gitops_distributed_builds(
            &ctx,
            &config(
                DistributedBuildMode::Auto,
                VerificationMode::ContentAddressed,
            ),
            &inventory,
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::NotDistributable(_))
        ));
    }

    #[tokio::test]
    async fn distributed_plan_is_in_gitops_hash_and_rebuild_needs_second_builder() {
        let builder_a = NodeKeypair::from_secret_bytes([11; 32]).node_id();
        let builder_b = NodeKeypair::from_secret_bytes([12; 32]).node_id();
        let (ctx, _) = test_context(FakePlan::Distributable("one".into()), Some(builder_a));
        let inventory = vec![
            target_host("target"),
            builder_host("builder-a", builder_a),
            builder_host("builder-b", builder_b),
        ];
        let prepared = plan_gitops_distributed_builds(
            &ctx,
            &config(
                DistributedBuildMode::Required,
                VerificationMode::ContentAddressed,
            ),
            &inventory,
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap();
        let summary = prepared.summary.clone().unwrap();
        assert_eq!(
            summary.targets[0].status,
            GitOpsDistributedBuildStatus::Distributed
        );
        let plan = summary.targets[0].plan.as_ref().unwrap();
        assert_eq!(plan.verification, VerificationMode::ContentAddressed);
        assert!(!plan.candidates.is_empty());
        let with_distributed = minimal_gitops_plan(Some(summary.clone()));
        let without = minimal_gitops_plan(None);
        assert_ne!(with_distributed.plan_hash, without.plan_hash);
        verify_distributed_summary(Some(&summary), &prepared).unwrap();
        let mut tampered = summary.clone();
        if let Some(target) = tampered.targets.first_mut() {
            target.host = "other".into();
        }
        assert!(matches!(
            verify_distributed_summary(Some(&tampered), &prepared),
            Err(NodError::Build(BuildError::PlanMismatch(_)))
        ));

        // Changing verification policy or graph changes the plan hash and
        // invalidates the old summary binding.
        let prepared_rebuild = plan_gitops_distributed_builds(
            &ctx,
            &config(
                DistributedBuildMode::Required,
                VerificationMode::RebuildVerify,
            ),
            &inventory,
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap();
        let rebuild_summary = prepared_rebuild.summary.clone().unwrap();
        assert_ne!(
            rebuild_summary.targets[0].plan.as_ref().unwrap().plan_hash,
            plan.plan_hash
        );
        assert_ne!(
            minimal_gitops_plan(Some(rebuild_summary.clone())).plan_hash,
            with_distributed.plan_hash
        );
        assert!(matches!(
            verify_distributed_summary(Some(&summary), &prepared_rebuild),
            Err(NodError::Build(BuildError::PlanMismatch(_))
                | NodError::Build(BuildError::GraphInvalid(_)))
        ));

        // Rebuild verify with only one candidate fails typed (independent second builder missing).
        let (ctx_single, _) = test_context(FakePlan::Distributable("one".into()), Some(builder_a));
        let error = plan_gitops_distributed_builds(
            &ctx_single,
            &config(
                DistributedBuildMode::Required,
                VerificationMode::RebuildVerify,
            ),
            &[target_host("target"), builder_host("builder-a", builder_a)],
            &[target_plan("target")],
            &snapshot(),
            &scope(),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::VerificationFailed(_))
        ));
    }
}
