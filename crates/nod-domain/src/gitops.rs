//! Deterministic GitOps plan value objects shared by sync, fleet plan and
//! deployment outputs (ADR-071 follow-on).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

use crate::control::ScopeSummary;
use crate::governance::plan_hash;
use crate::provider::IntegrationFailurePolicy;

/// Schema version of the serialized GitOps plan.
pub const GITOPS_PLAN_SCHEMA_VERSION: u32 = 2;

/// Immutable source identity pinned for one rollout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SourceSnapshot {
    /// Git revision the source snapshot was taken from.
    pub revision: String,
    /// Checkout or immutable store source path used for evaluation/build.
    pub source_path: PathBuf,
    /// Optional source digest (Nix `narHash` or equivalent).
    #[serde(default)]
    pub digest: Option<String>,
    /// Whether `source_path` is an immutable pinned store path.
    #[serde(default)]
    pub pinned: bool,
}

impl SourceSnapshot {
    /// Fallback snapshot when the evaluator cannot resolve an immutable path.
    pub fn checkout(revision: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        Self {
            revision: revision.into(),
            source_path: path.into(),
            digest: None,
            pinned: false,
        }
    }
}

/// Source identity recorded in a GitOps plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsSource {
    /// Git remote name.
    pub remote: String,
    /// Git branch.
    pub branch: String,
    /// Resolved revision.
    pub revision: String,
    /// Source path used for evaluation/build.
    pub source_path: String,
    /// Optional source digest.
    #[serde(default)]
    pub digest: Option<String>,
    /// Whether the source path is pinned in the store.
    #[serde(default)]
    pub pinned: bool,
}

/// How a target executes activation (push capability or pull permit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsExecutionKind {
    /// Push capability routing (`exec.activate`/`exec.health`).
    Capability,
    /// Target-side signed permit execution (`gitops.pull`).
    Pull,
}

/// Resulting state of one target in a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsTargetStatus {
    /// Target drifted and is planned for build/rollout.
    Planned,
    /// Target already matches the declared closure.
    Unchanged,
    /// Target was unreachable/deferred.
    Unreachable,
    /// Target evaluation failed.
    Failed,
    /// Target was skipped (dry run, abort, inventory target).
    Skipped,
}

/// Declared closure recorded in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsDeclaredClosure {
    /// Derivation path.
    pub drv_path: String,
    /// Declared output path.
    pub out_path: String,
}

/// Kind of build candidate in the ordered fallback list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsBuildCandidateKind {
    /// Explicit CLI `--builder` override.
    ExplicitCli,
    /// Explicit configured `buildHost` (base or `.nod.toml`).
    ConfiguredBuildHost,
    /// Host expanded from a pool selector.
    PoolHost,
    /// Pool `local` selector (executor local build).
    PoolLocal,
    /// Target's own advertised `exec.build`.
    TargetSelf,
    /// Executor local fallback.
    LocalFallback,
}

impl GitOpsBuildCandidateKind {
    /// Canonical string label.
    pub fn as_str(&self) -> &'static str {
        match self {
            GitOpsBuildCandidateKind::ExplicitCli => "explicit_cli",
            GitOpsBuildCandidateKind::ConfiguredBuildHost => "configured_build_host",
            GitOpsBuildCandidateKind::PoolHost => "pool_host",
            GitOpsBuildCandidateKind::PoolLocal => "pool_local",
            GitOpsBuildCandidateKind::TargetSelf => "target_self",
            GitOpsBuildCandidateKind::LocalFallback => "local_fallback",
        }
    }
}

/// One ordered builder candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsBuildCandidate {
    /// Candidate kind.
    pub kind: GitOpsBuildCandidateKind,
    /// Builder host name when remote/target-self.
    #[serde(default)]
    pub host: Option<String>,
    /// Builder pinned node id when known.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Peer endpoint/ticket when known (execution only; not serialized in plans).
    #[serde(default, skip_serializing)]
    pub peer_endpoint: Option<String>,
    /// Whether the build runs in the executor's local store.
    #[serde(default)]
    pub local: bool,
    /// Pool/CLI selector that produced this candidate, when any.
    #[serde(default)]
    pub selector: Option<String>,
}

impl GitOpsBuildCandidate {
    /// Stable canonical key used for grouping and deterministic sorting.
    pub fn key(&self) -> String {
        match (&self.host, self.local) {
            (Some(host), _) => format!("{}:{host}", self.kind.as_str()),
            (None, true) => format!("{}:local", self.kind.as_str()),
            (None, false) => self.kind.as_str().to_string(),
        }
    }
}

/// Planned state for one selected target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsTargetPlan {
    /// Target host name.
    pub host: String,
    /// Flake closure attribute.
    #[serde(default)]
    pub closure_attr: Option<String>,
    /// Declared closure when evaluated.
    #[serde(default)]
    pub declared: Option<GitOpsDeclaredClosure>,
    /// Current closure when observed.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Target closure when declared.
    #[serde(default)]
    pub target_closure: Option<String>,
    /// Whether the target drifted from its declared closure.
    #[serde(default)]
    pub drifted: bool,
    /// Target status in this plan.
    pub status: GitOpsTargetStatus,
    /// Reachability/skip detail, when any.
    #[serde(default)]
    pub detail: Option<String>,
    /// Execution modality.
    pub execution: GitOpsExecutionKind,
    /// Rollout wave index when planned.
    #[serde(default)]
    pub wave: Option<usize>,
    /// Declared host dependencies.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Ordered build candidates for this target.
    #[serde(default)]
    pub candidates: Vec<GitOpsBuildCandidate>,
}

/// Rollout phase of one integration node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsIntegrationPhase {
    /// Run before host deployment.
    BeforeHosts,
    /// Run after host deployment succeeds.
    AfterHosts,
}

/// One rollout-coupled integration node in a GitOps plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsIntegrationNode {
    /// Integration declaration name.
    pub name: String,
    /// Rollout phase.
    pub phase: GitOpsIntegrationPhase,
    /// Other integration nodes that must complete first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
    /// Failure policy for this node.
    #[serde(default)]
    pub failure_policy: IntegrationFailurePolicy,
    /// Pinned revision of the declaration snapshot.
    pub revision: String,
    /// Canonical digest of the declaration.
    pub declaration_digest: String,
}

/// One deterministic builder group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsBuildGroup {
    /// Primary builder candidate.
    pub primary: GitOpsBuildCandidate,
    /// Ordered fallback candidates (including primary first).
    pub candidates: Vec<GitOpsBuildCandidate>,
    /// Targets assigned to this group.
    pub targets: Vec<String>,
}

/// Source kind in the ordered distribution plan for a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsDistributionSourceKind {
    /// Already present on the target.
    TargetExisting,
    /// Already present on the executor/local store.
    LocalExisting,
    /// Executor serves its local store to the target (`store.serve` -> `store.pull`).
    ExecutorServe,
    /// Target pulls directly from the builder's published store closure (`store.pull`).
    BuilderStore,
    /// Executor pulls the builder store closure into its own store (`store.pull`).
    ExecutorPullFromBuilder,
    /// Optional fallback source served by an earlier-wave peer's store.
    EarlierWaveStore,
}

/// One ordered distribution step/source in a target plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsDistributionSource {
    /// Source kind.
    pub kind: GitOpsDistributionSourceKind,
    /// Node providing the artifact (builder or executor).
    #[serde(default)]
    pub node_id: Option<String>,
    /// Nodes that must trust the source (trust requirements).
    #[serde(default)]
    pub requires_trust: Vec<String>,
    /// Optional human-readable detail.
    #[serde(default)]
    pub detail: Option<String>,
}

/// Planned distribution order for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsDistribution {
    /// Target host.
    pub host: String,
    /// Target closure path.
    pub target_closure: String,
    /// Primary builder host when remote/self, `None` for local executor.
    #[serde(default)]
    pub builder: Option<String>,
    /// Primary builder node id, when known.
    #[serde(default)]
    pub builder_node_id: Option<String>,
    /// Ordered source kinds and trust requirements.
    pub sources: Vec<GitOpsDistributionSource>,
}

/// Rollout wave and gate plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsWaves {
    /// Rollout strategy.
    pub strategy: String,
    /// Batch size.
    pub batch_size: usize,
    /// Maximum in-flight hosts.
    pub concurrency: usize,
    /// Abort on first failure.
    pub fail_fast: bool,
    /// Auto rollback on activation failure.
    pub auto_rollback: bool,
    /// Canary host, when the strategy has one.
    #[serde(default)]
    pub canary_host: Option<String>,
    /// Effective canary hold seconds.
    #[serde(default)]
    pub canary_hold_secs: u64,
    /// Effective require-canary-healthy flag.
    #[serde(default)]
    pub require_canary_healthy: bool,
    /// Hosts deployed last.
    #[serde(default)]
    pub last_hosts: Vec<String>,
    /// Ordered waves of host names.
    #[serde(default)]
    pub waves: Vec<Vec<String>>,
}

/// Distributed build status for one GitOps target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsDistributedBuildStatus {
    /// A deterministic distributed graph plan is ready for this target.
    Distributed,
    /// `auto` mode selected the deterministic single-builder fallback before
    /// any build started.
    Fallback,
}

/// Distributed build plan summary for one GitOps target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsDistributedBuildTarget {
    /// Target host name.
    pub host: String,
    /// Flake closure attribute used as the build target selector.
    #[serde(default)]
    pub closure_attr: String,
    /// Distributed/fallback status.
    pub status: GitOpsDistributedBuildStatus,
    /// Full deterministic build plan (includes graph digest, plan hash,
    /// verification mode, pool selectors, ordered candidates, trust policy and
    /// limits). Present when status is `distributed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Box<crate::build::plan::BuildPlan>>,
    /// Bounded deterministic fallback reason when status is `fallback`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// Distributed build policy and per-target plans attached to a GitOps plan
/// when `gitops.build.distributed` is enabled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsDistributedBuild {
    /// Configured distributed build mode.
    pub mode: crate::build::plan::DistributedBuildMode,
    /// Configured verification policy.
    pub verification: crate::build::descriptor::VerificationMode,
    /// Per-target distributed build plans/fallback decisions, sorted by host.
    #[serde(default)]
    pub targets: Vec<GitOpsDistributedBuildTarget>,
}

/// Rollout authority identity recorded in the plan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsAuthority {
    /// Authority kind (`platform`, `coordinator`, `local_gitops`), when configured.
    #[serde(default)]
    pub kind: Option<String>,
    /// Rollout authority epoch, when known.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Coordinator node id, when configured.
    #[serde(default)]
    pub coordinator_node_id: Option<String>,
    /// Tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
}

/// Plan binding to a `config_gate` record (CFG-4c E15).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsPlanConfigGate {
    /// Gate record digest (`sha256` hex).
    pub gate_digest: String,
    /// Base commit the gate proved from.
    pub base_revision: String,
    /// Revision commit the gate proved.
    pub revision: String,
    /// True when no rollout baseline existed to verify the base against;
    /// reported as `base_unverified`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub base_unverified: bool,
}

/// Complete deterministic GitOps plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsPlan {
    /// Schema version.
    pub schema_version: u32,
    /// Deployment action name (`switch`, `test`, `boot`, ...).
    pub action: String,
    /// Revision the plan reconciles.
    pub revision: String,
    /// Source identity.
    pub source: GitOpsSource,
    /// Normalized selection scope.
    pub scope: ScopeSummary,
    /// Selected targets, sorted by host.
    #[serde(default)]
    pub targets: Vec<GitOpsTargetPlan>,
    /// Ordered builder groups.
    #[serde(default)]
    pub build_groups: Vec<GitOpsBuildGroup>,
    /// Ordered distribution plan per target.
    #[serde(default)]
    pub distribution: Vec<GitOpsDistribution>,
    /// Rollout waves and gate options.
    pub waves: GitOpsWaves,
    /// Rollout authority identity.
    pub authority: GitOpsAuthority,
    /// Distributed build policy and deterministic per-target build plans,
    /// present only when `gitops.build.distributed` is `auto` or `required`.
    /// Omitted from serialization when disabled so `off` plans/hashes stay
    /// unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub distributed_build: Option<GitOpsDistributedBuild>,
    /// Rollout-coupled integration nodes, sorted by name. Omitted when empty
    /// so existing plans with no integrations keep identical plan hashes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub integrations: Vec<GitOpsIntegrationNode>,
    /// Optional binding to a config gate record when
    /// `[config_layer] apply_gate = "required"` (CFG-4c E15). Omitted when the
    /// gate is off so plans and hashes stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_gate: Option<GitOpsPlanConfigGate>,
    /// Canonical deterministic plan hash (`sha256:<hex>`).
    #[serde(default)]
    pub plan_hash: String,
}

impl GitOpsPlan {
    /// Sorts all unordered/deterministic collections into canonical order.
    pub fn normalize(&mut self) {
        self.scope.targets.sort();
        self.scope.targets.dedup();
        if self.scope.all {
            self.scope.targets.clear();
        }
        self.targets
            .sort_by(|left, right| left.host.cmp(&right.host));
        for target in &mut self.targets {
            target.depends_on.sort();
            target.depends_on.dedup();
        }
        for group in &mut self.build_groups {
            group.targets.sort();
            group.targets.dedup();
        }
        self.build_groups.sort_by(|left, right| {
            left.primary
                .key()
                .cmp(&right.primary.key())
                .then_with(|| left.targets.cmp(&right.targets))
        });
        self.distribution
            .sort_by(|left, right| left.host.cmp(&right.host));
        self.integrations
            .sort_by(|left, right| left.name.cmp(&right.name));
        for integration in &mut self.integrations {
            integration.depends_on.sort();
            integration.depends_on.dedup();
        }
        if let Some(distributed) = &mut self.distributed_build {
            distributed.targets.sort_by(|left, right| {
                left.host
                    .cmp(&right.host)
                    .then_with(|| left.closure_attr.cmp(&right.closure_attr))
            });
            for target in &mut distributed.targets {
                if let Some(plan) = &mut target.plan {
                    plan.normalize();
                }
            }
        }
        self.waves.last_hosts.sort();
        self.waves.last_hosts.dedup();
        for wave in &mut self.waves.waves {
            // Wave host order is rollout order (canary first); deduplicate
            // without reordering.
            let mut seen = std::collections::BTreeSet::new();
            wave.retain(|host| seen.insert(host.clone()));
        }
    }

    /// Computes the canonical deterministic hash over all plan fields except
    /// the hash itself.
    pub fn compute_hash(&self) -> String {
        let mut normalized = self.clone();
        normalized.normalize();
        normalized.plan_hash.clear();
        plan_hash(&normalized)
    }

    /// Normalizes the plan and stamps the canonical plan hash.
    pub fn with_hash(mut self) -> Self {
        self.normalize();
        self.plan_hash = self.compute_hash();
        self
    }

    /// Rejects a plan whose stored hash no longer matches its content.
    pub fn verify_hash(&self) -> Result<(), String> {
        let expected = self.compute_hash();
        if self.plan_hash == expected {
            Ok(())
        } else {
            Err(format!(
                "plan hash mismatch: stored {} recomputed {expected}",
                self.plan_hash
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> GitOpsPlan {
        GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: "abc".into(),
            source: GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: "abc".into(),
                source_path: "/nix/store/source".into(),
                digest: Some("sha256:source".into()),
                pinned: true,
            },
            scope: ScopeSummary {
                targets: vec!["b".into(), "a".into()],
                all: false,
                tag: None,
                role: None,
            },
            targets: vec![
                GitOpsTargetPlan {
                    host: "b".into(),
                    closure_attr: None,
                    declared: None,
                    current_closure: None,
                    target_closure: Some("/nix/store/b".into()),
                    drifted: true,
                    status: GitOpsTargetStatus::Planned,
                    detail: None,
                    execution: GitOpsExecutionKind::Capability,
                    wave: Some(0),
                    depends_on: vec!["a".into()],
                    candidates: vec![GitOpsBuildCandidate {
                        kind: GitOpsBuildCandidateKind::PoolHost,
                        host: Some("builder-b".into()),
                        node_id: Some("22".into()),
                        peer_endpoint: None,
                        local: false,
                        selector: Some("tag:builder".into()),
                    }],
                },
                GitOpsTargetPlan {
                    host: "a".into(),
                    closure_attr: None,
                    declared: None,
                    current_closure: None,
                    target_closure: Some("/nix/store/a".into()),
                    drifted: true,
                    status: GitOpsTargetStatus::Planned,
                    detail: None,
                    execution: GitOpsExecutionKind::Capability,
                    wave: Some(0),
                    depends_on: Vec::new(),
                    candidates: Vec::new(),
                },
            ],
            build_groups: vec![GitOpsBuildGroup {
                primary: GitOpsBuildCandidate {
                    kind: GitOpsBuildCandidateKind::PoolHost,
                    host: Some("builder-b".into()),
                    node_id: Some("22".into()),
                    peer_endpoint: None,
                    local: false,
                    selector: Some("tag:builder".into()),
                },
                candidates: Vec::new(),
                targets: vec!["b".into()],
            }],
            distribution: vec![GitOpsDistribution {
                host: "b".into(),
                target_closure: "/nix/store/b".into(),
                builder: Some("builder-b".into()),
                builder_node_id: Some("22".into()),
                sources: vec![GitOpsDistributionSource {
                    kind: GitOpsDistributionSourceKind::BuilderStore,
                    node_id: Some("22".into()),
                    requires_trust: vec!["22".into()],
                    detail: None,
                }],
            }],
            waves: GitOpsWaves {
                strategy: "batch".into(),
                batch_size: 1,
                concurrency: 4,
                fail_fast: false,
                auto_rollback: true,
                canary_host: None,
                canary_hold_secs: 0,
                require_canary_healthy: false,
                last_hosts: Vec::new(),
                waves: vec![vec!["b".into(), "a".into()]],
            },
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            authority: GitOpsAuthority {
                kind: Some("local_gitops".into()),
                authority_epoch: Some(1),
                coordinator_node_id: None,
                tenant: None,
            },
            plan_hash: String::new(),
        }
    }

    #[test]
    fn plan_hash_is_deterministic_and_sensitive_to_plan_fields() {
        let first = plan().with_hash();
        assert!(first.plan_hash.starts_with("sha256:"));
        assert_eq!(first.compute_hash(), first.plan_hash);
        first.verify_hash().unwrap();

        let mut reordered = plan();
        reordered.scope.targets.reverse();
        reordered.targets.reverse();
        assert_eq!(reordered.with_hash().plan_hash, first.plan_hash);

        let mut reordered_wave = plan();
        reordered_wave.waves.waves[0].reverse();
        assert_ne!(reordered_wave.with_hash().plan_hash, first.plan_hash);

        let mut changed_source = plan();
        changed_source.source.digest = Some("sha256:other".into());
        assert_ne!(changed_source.with_hash().plan_hash, first.plan_hash);

        let mut changed_candidate = plan();
        changed_candidate.targets[0].candidates[0].host = Some("builder-c".into());
        assert_ne!(changed_candidate.with_hash().plan_hash, first.plan_hash);

        let mut changed_distribution = plan();
        changed_distribution.distribution[0].sources[0].kind =
            GitOpsDistributionSourceKind::ExecutorServe;
        assert_ne!(changed_distribution.with_hash().plan_hash, first.plan_hash);

        let mut changed_waves = plan();
        changed_waves.waves.strategy = "canary".into();
        assert_ne!(changed_waves.with_hash().plan_hash, first.plan_hash);

        let mut changed_scope = plan();
        changed_scope.scope.targets = vec!["a".into(), "c".into()];
        assert_ne!(changed_scope.with_hash().plan_hash, first.plan_hash);

        let mut tampered = first.clone();
        tampered.revision = "def".into();
        assert!(tampered.verify_hash().is_err());
    }

    #[test]
    fn all_scope_clears_target_list_during_normalization() {
        let mut plan = plan();
        plan.scope.all = true;
        plan.normalize();
        assert!(plan.scope.targets.is_empty());
    }

    fn integration_node(name: &str, depends_on: &[&str]) -> GitOpsIntegrationNode {
        GitOpsIntegrationNode {
            name: name.to_string(),
            phase: GitOpsIntegrationPhase::BeforeHosts,
            depends_on: depends_on.iter().map(|value| value.to_string()).collect(),
            failure_policy: IntegrationFailurePolicy::Abort,
            revision: "rev-1".into(),
            declaration_digest: format!("sha256:{name}"),
        }
    }

    #[test]
    fn integration_nodes_are_optional_sorted_and_hash_affecting() {
        let base = plan();
        let serialized = serde_json::to_value(&base).unwrap();
        assert!(
            serialized.get("integrations").is_none(),
            "empty integrations stay omitted for existing plan hashes"
        );
        let decoded: GitOpsPlan = serde_json::from_value(serialized).unwrap();
        assert!(decoded.integrations.is_empty());
        assert_eq!(decoded.plan_hash, base.plan_hash);

        let mut with_nodes = base.clone();
        with_nodes.integrations = vec![
            integration_node("zeta", &["alpha"]),
            integration_node("alpha", &[]),
        ];
        let with_nodes = with_nodes.with_hash();
        assert_eq!(
            with_nodes
                .integrations
                .iter()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
        assert!(with_nodes.verify_hash().is_ok());
        assert_ne!(with_nodes.plan_hash, base.plan_hash);

        let mut changed = with_nodes.clone();
        changed.integrations[1].declaration_digest = "sha256:different".into();
        assert_ne!(changed.with_hash().plan_hash, with_nodes.plan_hash);
        let mut changed_policy = with_nodes.clone();
        changed_policy.integrations[0].failure_policy = IntegrationFailurePolicy::Continue;
        assert_ne!(changed_policy.with_hash().plan_hash, with_nodes.plan_hash);
    }
}

#[cfg(test)]
mod config_gate_hash_tests {
    use super::*;

    #[test]
    fn optional_config_gate_is_omitted_and_changes_hash_when_present() {
        let mut none = GitOpsPlan {
            schema_version: GITOPS_PLAN_SCHEMA_VERSION,
            action: "switch".into(),
            revision: "rev".into(),
            source: GitOpsSource {
                remote: "origin".into(),
                branch: "main".into(),
                revision: "rev".into(),
                source_path: "/nix/store/source".into(),
                digest: None,
                pinned: true,
            },
            scope: ScopeSummary {
                targets: vec!["a".into()],
                all: false,
                tag: None,
                role: None,
            },
            targets: Vec::new(),
            build_groups: Vec::new(),
            distribution: Vec::new(),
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
                waves: Vec::new(),
            },
            authority: GitOpsAuthority::default(),
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            plan_hash: String::new(),
        }
        .with_hash();
        let value = serde_json::to_value(&none).unwrap();
        assert!(!value.as_object().unwrap().contains_key("config_gate"));
        let gated_plan = {
            let mut gated = none.clone();
            gated.config_gate = Some(GitOpsPlanConfigGate {
                gate_digest: "a".repeat(64),
                base_revision: "base".into(),
                revision: "rev".into(),
                base_unverified: true,
            });
            gated.plan_hash.clear();
            gated.with_hash()
        };
        assert_ne!(none.plan_hash, gated_plan.plan_hash);
        let gated_value = serde_json::to_value(&gated_plan).unwrap();
        assert_eq!(
            gated_value["config_gate"]["gate_digest"],
            serde_json::json!("a".repeat(64))
        );
        assert_eq!(
            gated_value["config_gate"]["base_unverified"],
            serde_json::json!(true)
        );
        // Re-normalizing off keeps the original hash.
        none.config_gate = None;
        none.plan_hash.clear();
        let first_hash = none.clone().with_hash().plan_hash;
        assert_eq!(none.with_hash().plan_hash, first_hash);

        // Every config_gate field is covered by the plan hash.
        let base = gated_plan.clone();
        for mutate in [
            (|gate: &mut GitOpsPlanConfigGate| gate.gate_digest = "b".repeat(64)),
            (|gate: &mut GitOpsPlanConfigGate| gate.base_revision = "base-2".into()),
            (|gate: &mut GitOpsPlanConfigGate| gate.revision = "rev-2".into()),
            (|gate: &mut GitOpsPlanConfigGate| gate.base_unverified = false),
        ] {
            let mut changed = base.clone();
            mutate(changed.config_gate.as_mut().unwrap());
            changed.plan_hash.clear();
            let changed = changed.with_hash();
            assert_ne!(changed.plan_hash, base.plan_hash);
        }
    }
}
