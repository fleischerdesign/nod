//! Persistent GitOps rollout state and pure resume-validation helpers.
//!
//! The document records one rollout across daemon restarts. A rollout is
//! resumable only while it is incomplete and its recomputed plan matches the
//! persisted revision, plan hash and scope; mixing revisions is refused.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::control::ScopeSummary;
use crate::errors::NodError;
use crate::gitops::{GitOpsBuildGroup, GitOpsIntegrationPhase, GitOpsPlan, GitOpsTargetStatus};
use crate::health::HealthVerdict;
use crate::permit::{GitOpsPermit, GitOpsPermitAck, StoreClosureSource};
use crate::provider::IntegrationFailurePolicy;
use crate::store_path::StoreClosureRef;
use crate::time::Timestamp;

/// Schema version of the shared rollout state document.
pub const GITOPS_ROLLOUT_SCHEMA_VERSION: u32 = 3;
/// Oldest rollout state schema accepted on load (migrated on save to the
/// current schema).
pub const GITOPS_ROLLOUT_MIN_LOAD_SCHEMA_VERSION: u32 = 2;

/// Lifecycle phase of one persisted rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsRolloutPhase {
    /// Rollout planned, no build started yet.
    Planned,
    /// Build groups are being realized.
    Building,
    /// Builds/distribution completed; activation waves are running.
    Activating,
    /// Automatic rollback is in progress.
    RollingBack,
    /// Rollout completed.
    Completed,
    /// Rollout failed and reached a terminal state.
    Failed,
    /// An interrupted rollout was aborted/reset rather than mixed with a new plan.
    Aborted,
}

impl GitOpsRolloutPhase {
    /// Whether this phase can be resumed after a restart.
    pub fn is_incomplete(&self) -> bool {
        matches!(
            self,
            Self::Planned | Self::Building | Self::Activating | Self::RollingBack
        )
    }

    /// Stable phase label.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Building => "building",
            Self::Activating => "activating",
            Self::RollingBack => "rolling_back",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
        }
    }
}

/// Per-target build result persisted inside a rollout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsBuildResultState {
    /// Not built yet.
    Pending,
    /// Closure realized on the recorded builder/executor.
    Succeeded,
    /// Build failed terminally for this target.
    Failed,
    /// Target needed no build.
    Skipped,
}

/// Provenance of a realized closure recorded in rollout state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsBuildProvenance {
    /// Builder host name.
    pub builder: String,
    /// Builder node id, when known.
    #[serde(default)]
    pub builder_node_id: Option<String>,
    /// Pinned store closure reference, when transferable.
    #[serde(default)]
    pub store_closure: Option<StoreClosureRef>,
}

/// Persisted build result for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsBuildResult {
    /// Target host name.
    pub target: String,
    /// Build outcome.
    pub state: GitOpsBuildResultState,
    /// Realized closure path, when built.
    #[serde(default)]
    pub closure_path: Option<String>,
    /// Builder/artifact provenance, when known.
    #[serde(default)]
    pub provenance: Option<GitOpsBuildProvenance>,
    /// Failure detail, when failed.
    #[serde(default)]
    pub failure: Option<String>,
}

impl GitOpsBuildResult {
    /// Creates a pending result for `target`.
    pub fn pending(target: impl Into<String>) -> Self {
        Self {
            target: target.into(),
            state: GitOpsBuildResultState::Pending,
            closure_path: None,
            provenance: None,
            failure: None,
        }
    }
}

/// Persisted rollout state of one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsHostRolloutState {
    /// Not started yet.
    Pending,
    /// Build phase.
    Building,
    /// Closure prepared for activation.
    Prepared,
    /// Activation in progress.
    Activating,
    /// Pull permit queued/awaiting target execution.
    PermitPending,
    /// Activated successfully.
    Deployed,
    /// Already matched the target closure.
    Unchanged,
    /// Activation failed and target rolled back.
    RolledBack,
    /// Failed.
    Failed,
    /// Skipped (abort, fail-fast, dry run).
    Skipped,
    /// Unreachable/offline.
    Unreachable,
}

/// Per-host rollout state, closures and last pull sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsHostRollout {
    /// Host name.
    pub host: String,
    /// Current host rollout state.
    pub state: GitOpsHostRolloutState,
    /// Live closure when observed, when known.
    #[serde(default)]
    pub current_closure: Option<String>,
    /// Verified closure digest of the live closure, when known from a prior
    /// successful deployment.
    #[serde(default)]
    pub current_closure_digest: Option<String>,
    /// Ordered store sources that served the live closure, when known.
    #[serde(default)]
    pub current_store_sources: Vec<StoreClosureSource>,
    /// Target closure, when declared.
    #[serde(default)]
    pub target_closure: Option<String>,
    /// Operator-facing detail.
    #[serde(default)]
    pub detail: Option<String>,
    /// Last health verdict observed for this rollout.
    #[serde(default)]
    pub health: Option<HealthVerdict>,
    /// Highest pull permit sequence issued for this target.
    #[serde(default)]
    pub last_permit_sequence: u64,
}

impl GitOpsHostRollout {
    /// Creates a pending host state.
    pub fn pending(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            state: GitOpsHostRolloutState::Pending,
            current_closure: None,
            current_closure_digest: None,
            current_store_sources: Vec::new(),
            target_closure: None,
            detail: None,
            health: None,
            last_permit_sequence: 0,
        }
    }
}

/// Persisted pending pull permit for one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsPendingPermit {
    /// Target host.
    pub host: String,
    /// Signed permit issued to (or being retried against) the target.
    pub permit: GitOpsPermit,
    /// Target acknowledgement, when received.
    #[serde(default)]
    pub ack: Option<GitOpsPermitAck>,
}

/// State of one rollout-coupled integration node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GitOpsIntegrationRolloutState {
    /// Not started yet.
    Pending,
    /// Reconcile run in progress.
    Running,
    /// Reconciled successfully.
    Succeeded,
    /// Failed visibly (abort failed the rollout, continue kept it visible).
    Failed,
    /// Skipped (preview, abort, or host rollout failure).
    Skipped,
    /// Rolled back by a later rollback.
    RolledBack,
}

/// Persisted rollout state of one integration node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct GitOpsIntegrationRollout {
    /// Integration name.
    pub name: String,
    /// Rollout phase.
    pub phase: GitOpsIntegrationPhase,
    /// Current node state.
    pub state: GitOpsIntegrationRolloutState,
    /// Pinned revision the node ran against.
    pub revision: String,
    /// Integration plan hash produced by the last run, when any.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Failure policy for this node.
    #[serde(default)]
    pub failure_policy: IntegrationFailurePolicy,
    /// Operator-facing detail.
    #[serde(default)]
    pub detail: Option<String>,
    /// When the node started running.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// When the node reached a terminal state.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Last transition time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
    /// Changes applied by the last run.
    #[serde(default)]
    pub applied: usize,
    /// Changes planned by the last run.
    #[serde(default)]
    pub planned: usize,
}

impl GitOpsIntegrationRollout {
    /// Creates a pending node from a plan node.
    pub fn pending(node: &crate::gitops::GitOpsIntegrationNode) -> Self {
        Self {
            name: node.name.clone(),
            phase: node.phase,
            state: GitOpsIntegrationRolloutState::Pending,
            revision: node.revision.clone(),
            plan_hash: None,
            failure_policy: node.failure_policy,
            detail: None,
            started_at: None,
            finished_at: None,
            updated_at: None,
            applied: 0,
            planned: 0,
        }
    }
}

/// Shared rollout state document (`<state-dir>/shared/gitops-rollout.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsRolloutState {
    /// Schema version.
    pub schema_version: u32,
    /// Git revision being rolled out.
    pub revision: String,
    /// Deterministic plan hash of the rollout.
    pub plan_hash: String,
    /// Normalized selection scope.
    pub scope: ScopeSummary,
    /// Rollout authority epoch.
    pub authority_epoch: u64,
    /// Current rollout phase.
    pub phase: GitOpsRolloutPhase,
    /// Current/next wave index.
    #[serde(default)]
    pub wave_index: usize,
    /// Build groups from the plan.
    #[serde(default)]
    pub build_groups: Vec<GitOpsBuildGroup>,
    /// Per-target build results keyed by host.
    #[serde(default)]
    pub build_results: BTreeMap<String, GitOpsBuildResult>,
    /// Per-host rollout state keyed by host.
    #[serde(default)]
    pub hosts: BTreeMap<String, GitOpsHostRollout>,
    /// Rollout-coupled integration node states keyed by integration name.
    #[serde(default)]
    pub integrations: BTreeMap<String, GitOpsIntegrationRollout>,
    /// Pending pull permits keyed by target host.
    #[serde(default)]
    pub pending_permits: BTreeMap<String, GitOpsPendingPermit>,
    /// Rollout wave host lists from the plan.
    #[serde(default)]
    pub waves: Vec<Vec<String>>,
    /// Full deterministic plan snapshot for semantic resume matching.
    #[serde(default)]
    pub plan: Option<Box<GitOpsPlan>>,
    /// Last error/refusal detail.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Rollout start time.
    pub started_at: Timestamp,
    /// Last state update time.
    pub updated_at: Timestamp,
}

impl GitOpsRolloutState {
    /// Builds a fresh state from a deterministic plan.
    pub fn from_plan(plan: &GitOpsPlan, now: Timestamp) -> Self {
        Self::from_plan_after(plan, None, now)
    }

    /// Builds a fresh rollout state while carrying forward per-target permit
    /// sequence watermarks from a previous rollout of the same target hosts.
    ///
    /// Permit sequence numbers are monotonic per target across authority
    /// epochs and plan changes; a new rollout must never reuse a sequence a
    /// target already accepted or executed. Pending permits and build results
    /// from the previous rollout are never reused.
    pub fn from_plan_after(
        plan: &GitOpsPlan,
        previous: Option<&GitOpsRolloutState>,
        now: Timestamp,
    ) -> Self {
        let mut hosts = BTreeMap::new();
        let mut build_results = BTreeMap::new();
        for target in &plan.targets {
            let mut host = GitOpsHostRollout::pending(target.host.clone());
            host.current_closure = target.current_closure.clone();
            host.target_closure = target.target_closure.clone();
            host.state = match target.status {
                GitOpsTargetStatus::Planned => GitOpsHostRolloutState::Pending,
                GitOpsTargetStatus::Unchanged => GitOpsHostRolloutState::Unchanged,
                GitOpsTargetStatus::Unreachable => GitOpsHostRolloutState::Unreachable,
                GitOpsTargetStatus::Failed => GitOpsHostRolloutState::Failed,
                GitOpsTargetStatus::Skipped => GitOpsHostRolloutState::Skipped,
            };
            if target.drifted && target.status == GitOpsTargetStatus::Planned {
                build_results.insert(
                    target.host.clone(),
                    GitOpsBuildResult::pending(&target.host),
                );
            }
            hosts.insert(target.host.clone(), host);
        }
        let mut state = Self {
            schema_version: GITOPS_ROLLOUT_SCHEMA_VERSION,
            revision: plan.revision.clone(),
            plan_hash: plan.plan_hash.clone(),
            scope: plan.scope.clone(),
            authority_epoch: plan.authority.authority_epoch.unwrap_or(1).max(1),
            phase: GitOpsRolloutPhase::Planned,
            wave_index: 0,
            build_groups: plan.build_groups.clone(),
            build_results,
            hosts,
            integrations: plan
                .integrations
                .iter()
                .map(|node| (node.name.clone(), GitOpsIntegrationRollout::pending(node)))
                .collect(),
            pending_permits: BTreeMap::new(),
            waves: plan.waves.waves.clone(),
            plan: Some(Box::new(plan.clone())),
            last_error: None,
            started_at: now,
            updated_at: now,
        };
        if let Some(previous) = previous {
            for (host, old_host) in &previous.hosts {
                if let Some(current) = state.hosts.get_mut(host) {
                    current.last_permit_sequence = old_host.last_permit_sequence;
                    if current.current_closure.is_some()
                        && current.current_closure == old_host.current_closure
                    {
                        current.current_closure_digest = old_host.current_closure_digest.clone();
                        current.current_store_sources = old_host.current_store_sources.clone();
                    }
                }
            }
            for (host, pending) in &previous.pending_permits {
                if let Some(current) = state.hosts.get_mut(host) {
                    current.last_permit_sequence =
                        current.last_permit_sequence.max(pending.permit.sequence);
                }
            }
        }
        state
    }

    /// Whether this rollout may still be resumed.
    pub fn is_incomplete(&self) -> bool {
        self.phase.is_incomplete()
    }

    /// Normalizes collection ordering before persistence.
    pub fn normalize(&mut self) {
        self.scope.targets.sort();
        self.scope.targets.dedup();
        if self.scope.all {
            self.scope.targets.clear();
        }
    }

    /// Validates structural consistency; corrupt/inconsistent state fails closed.
    pub fn validate(&self) -> Result<(), NodError> {
        if !(GITOPS_ROLLOUT_MIN_LOAD_SCHEMA_VERSION..=GITOPS_ROLLOUT_SCHEMA_VERSION)
            .contains(&self.schema_version)
        {
            return Err(NodError::gitops(
                "gitops.rollout_state_invalid",
                format!(
                    "unsupported GitOps rollout state schema version {}",
                    self.schema_version
                ),
            ));
        }
        if self.plan_hash.trim().is_empty() || self.revision.trim().is_empty() {
            return Err(NodError::gitops(
                "gitops.rollout_state_invalid",
                "rollout state requires non-empty revision and plan_hash",
            ));
        }
        if self.authority_epoch == 0 {
            return Err(NodError::gitops(
                "gitops.rollout_state_invalid",
                "rollout state authority_epoch must be greater than zero",
            ));
        }
        if let Some(plan) = &self.plan {
            plan.verify_hash()
                .map_err(|error| NodError::gitops("gitops.rollout_state_invalid", error))?;
            if plan.plan_hash != self.plan_hash || plan.revision != self.revision {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    "persisted plan snapshot does not match rollout revision/plan hash",
                ));
            }
        }
        if !self.waves.is_empty() && self.wave_index > self.waves.len() {
            return Err(NodError::gitops(
                "gitops.rollout_state_invalid",
                format!(
                    "rollout state wave_index {} exceeds {} persisted waves",
                    self.wave_index,
                    self.waves.len()
                ),
            ));
        }
        for (host, entry) in &self.hosts {
            if host != &entry.host {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!("host rollout key `{host}` does not match `{}`", entry.host),
                ));
            }
            if let Some(digest) = &entry.current_closure_digest {
                crate::artifact::ArtifactHash::parse_hex(digest).map_err(|error| {
                    NodError::gitops(
                        "gitops.rollout_state_invalid",
                        format!("host `{host}` current closure digest is invalid: {error}"),
                    )
                })?;
            }
            if entry.current_store_sources.len() > crate::permit::MAX_PERMIT_STORE_SOURCES {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!("host `{host}` current store sources exceed the permit bound"),
                ));
            }
            for source in &entry.current_store_sources {
                source.validate_fields()?;
            }
        }
        for (host, result) in &self.build_results {
            if host != &result.target {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!(
                        "build result key `{host}` does not match target `{}`",
                        result.target
                    ),
                ));
            }
        }
        for (name, entry) in &self.integrations {
            if name != &entry.name {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!(
                        "integration rollout key `{name}` does not match `{}`",
                        entry.name
                    ),
                ));
            }
            if entry.revision != self.revision {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!(
                        "integration `{name}` revision `{}` does not match rollout revision `{}`",
                        entry.revision, self.revision
                    ),
                ));
            }
        }
        if let Some(plan) = &self.plan {
            let plan_names: BTreeMap<&str, &crate::gitops::GitOpsIntegrationNode> = plan
                .integrations
                .iter()
                .map(|node| (node.name.as_str(), node))
                .collect();
            if plan_names.len() != self.integrations.len() {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    "rollout integration entries do not match the persisted plan",
                ));
            }
            for (name, node) in &plan_names {
                let Some(entry) = self.integrations.get(*name) else {
                    return Err(NodError::gitops(
                        "gitops.rollout_state_invalid",
                        format!("rollout state is missing integration `{name}`"),
                    ));
                };
                if entry.phase != node.phase {
                    return Err(NodError::gitops(
                        "gitops.rollout_state_invalid",
                        format!("integration `{name}` phase does not match the persisted plan"),
                    ));
                }
            }
        }
        for (host, pending) in &self.pending_permits {
            if host != &pending.host || pending.host != pending.permit.target_host {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!("pending permit host binding mismatch for `{host}`"),
                ));
            }
            pending.permit.validate_fields()?;
            if let Some(ack) = &pending.ack {
                ack.validate()?;
            }
            let recorded = self
                .hosts
                .get(host)
                .map(|state| state.last_permit_sequence)
                .unwrap_or(0);
            if recorded != 0 && pending.permit.sequence > recorded {
                return Err(NodError::gitops(
                    "gitops.rollout_state_invalid",
                    format!(
                        "pending permit sequence {} exceeds host `{host}` last sequence {recorded}",
                        pending.permit.sequence
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Whether this state matches the recomputed plan's revision, hash and scope.
    pub fn matches_plan(&self, plan: &GitOpsPlan) -> bool {
        if self.revision != plan.revision || self.plan_hash != plan.plan_hash {
            return false;
        }
        let mut left = self.scope.clone();
        left.targets.sort();
        left.targets.dedup();
        if left.all {
            left.targets.clear();
        }
        let mut right = plan.scope.clone();
        right.targets.sort();
        right.targets.dedup();
        if right.all {
            right.targets.clear();
        }
        left == right
    }

    /// Semantic resume check against a freshly recomputed plan.
    ///
    /// Live progress fields (current closure, drift/status, per-wave
    /// execution) naturally differ after a partial rollout, while the desired
    /// source, scope, targets, execution kind, candidate policy and rollout
    /// options must match exactly. When the saved plan snapshot is absent the
    /// full deterministic hash is compared.
    pub fn resumes_plan(&self, recomputed: &GitOpsPlan) -> bool {
        if !self.matches_plan(recomputed) {
            // The recomputed hash can differ only because progress markers
            // moved; revision and scope must still match exactly.
            let mut saved_scope = self.scope.clone();
            saved_scope.targets.sort();
            saved_scope.targets.dedup();
            if saved_scope.all {
                saved_scope.targets.clear();
            }
            let mut plan_scope = recomputed.scope.clone();
            plan_scope.targets.sort();
            plan_scope.targets.dedup();
            if plan_scope.all {
                plan_scope.targets.clear();
            }
            if self.revision != recomputed.revision || saved_scope != plan_scope {
                return false;
            }
        }
        let Some(saved) = &self.plan else {
            return self.plan_hash == recomputed.plan_hash;
        };
        if saved.action != recomputed.action
            || saved.revision != recomputed.revision
            || saved.source != recomputed.source
            || saved.authority != recomputed.authority
        {
            return false;
        }
        if saved.waves.strategy != recomputed.waves.strategy
            || saved.waves.batch_size != recomputed.waves.batch_size
            || saved.waves.concurrency != recomputed.waves.concurrency
            || saved.waves.fail_fast != recomputed.waves.fail_fast
            || saved.waves.auto_rollback != recomputed.waves.auto_rollback
            || saved.waves.canary_hold_secs != recomputed.waves.canary_hold_secs
            || saved.waves.require_canary_healthy != recomputed.waves.require_canary_healthy
            || saved.waves.last_hosts != recomputed.waves.last_hosts
        {
            return false;
        }
        let mut saved_integrations = saved.integrations.clone();
        saved_integrations.sort_by(|left, right| left.name.cmp(&right.name));
        for integration in &mut saved_integrations {
            integration.depends_on.sort();
            integration.depends_on.dedup();
        }
        let mut recomputed_integrations = recomputed.integrations.clone();
        recomputed_integrations.sort_by(|left, right| left.name.cmp(&right.name));
        for integration in &mut recomputed_integrations {
            integration.depends_on.sort();
            integration.depends_on.dedup();
        }
        if saved_integrations != recomputed_integrations {
            return false;
        }
        let recomputed_by_host: BTreeMap<&str, &crate::gitops::GitOpsTargetPlan> = recomputed
            .targets
            .iter()
            .map(|target| (target.host.as_str(), target))
            .collect();
        if saved.targets.len() != recomputed.targets.len() {
            return false;
        }
        let mut saved_build_targets = BTreeMap::new();
        for target in &saved.targets {
            let Some(current) = recomputed_by_host.get(target.host.as_str()) else {
                return false;
            };
            if target.closure_attr != current.closure_attr
                || target.declared != current.declared
                || target.target_closure != current.target_closure
                || target.execution != current.execution
                || target.depends_on != current.depends_on
            {
                return false;
            }
            if current.status == crate::gitops::GitOpsTargetStatus::Planned || current.drifted {
                if !candidates_resume_match(&target.candidates, &current.candidates) {
                    return false;
                }
                saved_build_targets.insert(target.host.clone(), target.candidates.clone());
            }
        }
        // Compare build groups/distribution for targets that still need work.
        let recomputed_groups: BTreeMap<Vec<String>, &crate::gitops::GitOpsBuildGroup> = recomputed
            .build_groups
            .iter()
            .map(|group| (group.targets.clone(), group))
            .collect();
        for group in &saved.build_groups {
            let active: Vec<String> = group
                .targets
                .iter()
                .filter(|host| saved_build_targets.contains_key(*host))
                .cloned()
                .collect();
            if active.is_empty() {
                continue;
            }
            match recomputed_groups.get(&active) {
                Some(current) if candidate_resume_match(&current.primary, &group.primary) => {}
                _ => return false,
            }
        }
        let recomputed_distribution: BTreeMap<&str, &crate::gitops::GitOpsDistribution> =
            recomputed
                .distribution
                .iter()
                .map(|entry| (entry.host.as_str(), entry))
                .collect();
        for entry in &saved.distribution {
            if !saved_build_targets.contains_key(&entry.host) {
                continue;
            }
            match recomputed_distribution.get(entry.host.as_str()) {
                Some(current)
                    if current.builder == entry.builder
                        && current.builder_node_id == entry.builder_node_id
                        && current.sources == entry.sources => {}
                _ => return false,
            }
        }
        true
    }

    /// Sets the rollout phase.
    pub fn set_phase(&mut self, phase: GitOpsRolloutPhase, now: Timestamp) {
        self.phase = phase;
        self.updated_at = now;
    }

    /// Records a build result for one target.
    pub fn set_build_result(&mut self, result: GitOpsBuildResult, now: Timestamp) {
        self.build_results.insert(result.target.clone(), result);
        self.updated_at = now;
    }

    /// Records host state and closures.
    #[allow(clippy::too_many_arguments)]
    pub fn set_host_state(
        &mut self,
        host: &str,
        state: GitOpsHostRolloutState,
        current_closure: Option<String>,
        target_closure: Option<String>,
        detail: Option<String>,
        health: Option<HealthVerdict>,
        now: Timestamp,
    ) {
        let entry = self
            .hosts
            .entry(host.to_string())
            .or_insert_with(|| GitOpsHostRollout::pending(host));
        entry.state = state;
        if current_closure.is_some() {
            entry.current_closure = current_closure;
        }
        if target_closure.is_some() {
            entry.target_closure = target_closure;
        }
        entry.detail = detail;
        if health.is_some() {
            entry.health = health;
        }
        self.updated_at = now;
    }

    /// Records verified digest and serving sources for the host's current
    /// closure so a later automatic rollback can preflight/pre-fetch it.
    pub fn set_host_closure_provenance(
        &mut self,
        host: &str,
        closure_digest: Option<String>,
        store_sources: Vec<StoreClosureSource>,
        now: Timestamp,
    ) {
        let entry = self
            .hosts
            .entry(host.to_string())
            .or_insert_with(|| GitOpsHostRollout::pending(host));
        entry.current_closure_digest = closure_digest;
        entry.current_store_sources = store_sources;
        self.updated_at = now;
    }

    /// Stores a pending permit and advances the host's monotonic sequence.
    pub fn set_pending_permit(
        &mut self,
        pending: GitOpsPendingPermit,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let sequence = pending.permit.sequence;
        let host = pending.host.clone();
        let entry = self
            .hosts
            .entry(host.clone())
            .or_insert_with(|| GitOpsHostRollout::pending(host.clone()));
        entry.last_permit_sequence = entry.last_permit_sequence.max(sequence);
        entry.state = GitOpsHostRolloutState::PermitPending;
        self.pending_permits.insert(host, pending);
        self.updated_at = now;
        Ok(())
    }

    /// Clears a pending permit after completion/failure.
    pub fn clear_pending_permit(&mut self, host: &str, now: Timestamp) {
        self.pending_permits.remove(host);
        self.updated_at = now;
    }

    /// Marks an integration node as running.
    pub fn start_integration(&mut self, name: &str, now: Timestamp) {
        let entry = self
            .integrations
            .entry(name.to_string())
            .or_insert_with(|| GitOpsIntegrationRollout {
                name: name.to_string(),
                phase: GitOpsIntegrationPhase::BeforeHosts,
                state: GitOpsIntegrationRolloutState::Pending,
                revision: self.revision.clone(),
                plan_hash: None,
                failure_policy: IntegrationFailurePolicy::default(),
                detail: None,
                started_at: None,
                finished_at: None,
                updated_at: None,
                applied: 0,
                planned: 0,
            });
        entry.state = GitOpsIntegrationRolloutState::Running;
        entry.started_at = Some(now);
        entry.finished_at = None;
        entry.detail = None;
        entry.updated_at = Some(now);
        entry.revision = self.revision.clone();
        self.updated_at = now;
    }

    /// Records an integration node result and terminal state.
    #[allow(clippy::too_many_arguments)]
    pub fn finish_integration(
        &mut self,
        name: &str,
        state: GitOpsIntegrationRolloutState,
        plan_hash: Option<String>,
        detail: Option<String>,
        applied: usize,
        planned: usize,
        now: Timestamp,
    ) {
        let entry = self
            .integrations
            .entry(name.to_string())
            .or_insert_with(|| GitOpsIntegrationRollout {
                name: name.to_string(),
                phase: GitOpsIntegrationPhase::BeforeHosts,
                state: GitOpsIntegrationRolloutState::Pending,
                revision: self.revision.clone(),
                plan_hash: None,
                failure_policy: IntegrationFailurePolicy::default(),
                detail: None,
                started_at: None,
                finished_at: None,
                updated_at: None,
                applied: 0,
                planned: 0,
            });
        entry.state = state;
        if plan_hash.is_some() {
            entry.plan_hash = plan_hash;
        }
        entry.detail = detail;
        entry.applied = applied;
        entry.planned = planned;
        entry.finished_at = Some(now);
        entry.updated_at = Some(now);
        entry.revision = self.revision.clone();
        self.updated_at = now;
    }

    /// Marks all non-terminal integration nodes skipped with `detail`.
    pub fn skip_pending_integrations(&mut self, detail: impl Into<String>, now: Timestamp) {
        let detail = detail.into();
        for entry in self.integrations.values_mut() {
            if matches!(
                entry.state,
                GitOpsIntegrationRolloutState::Pending | GitOpsIntegrationRolloutState::Running
            ) {
                entry.state = GitOpsIntegrationRolloutState::Skipped;
                entry.detail = Some(detail.clone());
                entry.finished_at = Some(now);
                entry.updated_at = Some(now);
            }
        }
        self.updated_at = now;
    }

    /// Marks the rollout completed.
    pub fn mark_completed(&mut self, now: Timestamp) {
        self.phase = GitOpsRolloutPhase::Completed;
        self.last_error = None;
        self.updated_at = now;
    }

    /// Marks the rollout failed with a detail.
    pub fn mark_failed(&mut self, detail: impl Into<String>, now: Timestamp) {
        self.phase = GitOpsRolloutPhase::Failed;
        self.last_error = Some(detail.into());
        self.updated_at = now;
    }

    /// Aborts/resets an interrupted rollout because its plan changed or state
    /// is inconsistent, making it terminal so revisions are never mixed.
    pub fn mark_aborted(&mut self, code: &str, detail: impl Into<String>, now: Timestamp) {
        self.phase = GitOpsRolloutPhase::Aborted;
        self.last_error = Some(format!("{code}: {}", detail.into()));
        self.pending_permits.clear();
        self.updated_at = now;
    }

    /// Next authority epoch for a rollout following this state.
    pub fn next_authority_epoch(&self) -> u64 {
        self.authority_epoch.saturating_add(1).max(1)
    }
}

/// Compares two build candidates for resume matching while ignoring
/// execution-only fields that are intentionally absent from serialized plans
/// (peer tickets), so a plan reloaded from state matches its recomputation.
fn candidate_resume_match(
    saved: &crate::gitops::GitOpsBuildCandidate,
    recomputed: &crate::gitops::GitOpsBuildCandidate,
) -> bool {
    saved.kind == recomputed.kind
        && saved.host == recomputed.host
        && saved.node_id == recomputed.node_id
        && saved.local == recomputed.local
        && saved.selector == recomputed.selector
}

fn candidates_resume_match(
    saved: &[crate::gitops::GitOpsBuildCandidate],
    recomputed: &[crate::gitops::GitOpsBuildCandidate],
) -> bool {
    saved.len() == recomputed.len()
        && saved
            .iter()
            .zip(recomputed.iter())
            .all(|(saved, recomputed)| candidate_resume_match(saved, recomputed))
}

/// Chooses the authority epoch for a recomputed plan from saved rollout state.
///
/// An incomplete rollout with the same revision and scope keeps its epoch so a
/// matching plan hash can be recomputed; every other case advances the epoch so
/// stale permits/plans cannot be replayed.
pub fn plan_authority_epoch(
    saved: Option<&GitOpsRolloutState>,
    revision: &str,
    scope: &ScopeSummary,
) -> u64 {
    let Some(saved) = saved else {
        return 1;
    };
    let same_revision = saved.revision == revision;
    let mut left = saved.scope.clone();
    left.targets.sort();
    left.targets.dedup();
    if left.all {
        left.targets.clear();
    }
    let mut right = scope.clone();
    right.targets.sort();
    right.targets.dedup();
    if right.all {
        right.targets.clear();
    }
    if saved.is_incomplete() && same_revision && left == right {
        saved.authority_epoch.max(1)
    } else {
        saved.next_authority_epoch()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gitops::{
        GitOpsAuthority, GitOpsSource, GitOpsTargetPlan, GitOpsWaves, GITOPS_PLAN_SCHEMA_VERSION,
    };
    use crate::time::from_unix_secs;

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
                digest: None,
                pinned: true,
            },
            scope: ScopeSummary {
                targets: vec!["a".into()],
                all: false,
                tag: None,
                role: None,
            },
            targets: vec![GitOpsTargetPlan {
                host: "a".into(),
                closure_attr: None,
                declared: None,
                current_closure: Some("/nix/store/old".into()),
                target_closure: Some("/nix/store/new".into()),
                drifted: true,
                status: GitOpsTargetStatus::Planned,
                detail: None,
                execution: crate::gitops::GitOpsExecutionKind::Capability,
                wave: Some(0),
                depends_on: Vec::new(),
                candidates: Vec::new(),
            }],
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
                waves: vec![vec!["a".into()]],
            },
            distributed_build: None,
            integrations: Vec::new(),
            config_gate: None,
            authority: GitOpsAuthority {
                kind: Some("local_gitops".into()),
                authority_epoch: Some(2),
                coordinator_node_id: None,
                tenant: None,
            },
            plan_hash: String::new(),
        }
        .with_hash()
    }

    #[test]
    fn rollout_state_v2_rejects_old_schema_and_stale_plan_hash() {
        let mut state =
            GitOpsRolloutState::from_plan_after(&plan(), None, from_unix_secs(1_700_000_000));
        state.validate().unwrap();
        let mut old = state.clone();
        old.schema_version = 1;
        assert!(matches!(
            old.validate(),
            Err(NodError::GitOps { ref code, .. }) if code == "gitops.rollout_state_invalid"
        ));
        assert!(plan().verify_hash().is_ok());
        let mut stale = plan();
        stale.plan_hash = format!("sha256:{}", "0".repeat(64));
        assert!(stale.verify_hash().is_err());
        let _ = &mut state;
    }

    #[test]
    fn rollout_state_from_plan_validates_and_matches_plan() {
        let now = from_unix_secs(1_700_000_000);
        let plan = plan();
        let state = GitOpsRolloutState::from_plan(&plan, now);
        state.validate().unwrap();
        assert_eq!(state.authority_epoch, 2);
        assert!(state.matches_plan(&plan));
        assert!(state.is_incomplete());
        assert_eq!(state.hosts["a"].state, GitOpsHostRolloutState::Pending);
    }

    #[test]
    fn plan_epoch_reuses_only_matching_incomplete_rollout() {
        let now = from_unix_secs(1_700_000_000);
        let plan = plan();
        let state = GitOpsRolloutState::from_plan(&plan, now);
        assert_eq!(plan_authority_epoch(Some(&state), "abc", &plan.scope), 2);
        assert_eq!(plan_authority_epoch(Some(&state), "def", &plan.scope), 3);
        let mut completed = state.clone();
        completed.mark_completed(now);
        assert_eq!(
            plan_authority_epoch(Some(&completed), "abc", &plan.scope),
            3
        );
    }

    #[test]
    fn new_plan_state_carries_per_target_permit_sequence_watermarks() {
        let now = from_unix_secs(1_700_000_000);
        let old_plan = plan();
        let mut previous = GitOpsRolloutState::from_plan(&old_plan, now);
        previous.hosts.get_mut("a").unwrap().last_permit_sequence = 7;
        let mut new_plan = plan();
        new_plan.authority.authority_epoch = Some(3);
        new_plan.plan_hash = String::new();
        let mut new_plan = new_plan.with_hash();
        // Include a second host so a host absent from the previous rollout
        // keeps its fresh sequence baseline.
        new_plan_second_host(&mut new_plan);
        let fresh = GitOpsRolloutState::from_plan_after(&new_plan, Some(&previous), now);
        assert_eq!(fresh.hosts["a"].last_permit_sequence, 7);
        assert_eq!(fresh.hosts["b"].last_permit_sequence, 0);
        assert!(fresh.pending_permits.is_empty());
        assert!(fresh
            .build_results
            .values()
            .all(|result| { result.state == GitOpsBuildResultState::Pending }));
    }

    fn new_plan_second_host(plan: &mut GitOpsPlan) {
        let mut second = plan.targets[0].clone();
        second.host = "b".into();
        plan.targets.push(second);
    }

    #[test]
    fn aborted_state_is_terminal_and_rejects_bad_wave_index() {
        let now = from_unix_secs(1_700_000_000);
        let mut state = GitOpsRolloutState::from_plan(&plan(), now);
        state.mark_aborted("gitops.plan_changed", "changed", now);
        assert!(!state.is_incomplete());
        assert!(state
            .last_error
            .as_ref()
            .unwrap()
            .starts_with("gitops.plan_changed"));
        let mut invalid = state.clone();
        invalid.wave_index = 9;
        assert!(invalid
            .validate()
            .unwrap_err()
            .to_string()
            .contains("wave_index"));
    }

    #[test]
    fn serialized_plan_ignores_execution_only_peer_endpoint_when_resuming() {
        let now = from_unix_secs(1_700_000_000);
        let candidate = crate::gitops::GitOpsBuildCandidate {
            kind: crate::gitops::GitOpsBuildCandidateKind::PoolHost,
            host: Some("builder".into()),
            node_id: Some("a".repeat(64)),
            peer_endpoint: Some("nod-iroh:v1:ticket".into()),
            local: false,
            selector: Some("tag:builder".into()),
        };
        let mut plan = plan();
        plan.targets[0].candidates = vec![candidate];
        plan.build_groups = vec![crate::gitops::GitOpsBuildGroup {
            primary: plan.targets[0].candidates[0].clone(),
            candidates: plan.targets[0].candidates.clone(),
            targets: vec!["a".into()],
        }];
        let plan = plan.with_hash();
        let state = GitOpsRolloutState::from_plan(&plan, now);
        let serialized = serde_json::to_vec(&state).unwrap();
        let restored: GitOpsRolloutState = serde_json::from_slice(&serialized).unwrap();
        assert!(restored.plan.as_ref().unwrap().targets[0].candidates[0]
            .peer_endpoint
            .is_none());
        assert!(restored.resumes_plan(&plan));
    }

    fn plan_with_integration(digest: &str) -> GitOpsPlan {
        let mut plan = plan();
        plan.integrations = vec![crate::gitops::GitOpsIntegrationNode {
            name: "cloudflare".into(),
            phase: crate::gitops::GitOpsIntegrationPhase::BeforeHosts,
            depends_on: Vec::new(),
            failure_policy: crate::provider::IntegrationFailurePolicy::Abort,
            revision: "abc".into(),
            declaration_digest: digest.to_string(),
        }];
        plan.with_hash()
    }

    #[test]
    fn integration_nodes_initialize_pending_and_validate_transitions() {
        let now = from_unix_secs(1_700_000_000);
        let plan = plan_with_integration("sha256:one");
        let mut state = GitOpsRolloutState::from_plan(&plan, now);
        state.validate().unwrap();
        let node = state.integrations.get("cloudflare").unwrap();
        assert_eq!(node.state, GitOpsIntegrationRolloutState::Pending);
        assert_eq!(
            node.phase,
            crate::gitops::GitOpsIntegrationPhase::BeforeHosts
        );
        assert_eq!(node.revision, "abc");
        assert_eq!(node.plan_hash, None);
        state.start_integration("cloudflare", now);
        assert_eq!(
            state.integrations["cloudflare"].state,
            GitOpsIntegrationRolloutState::Running
        );
        assert!(state.integrations["cloudflare"].started_at.is_some());
        state.finish_integration(
            "cloudflare",
            GitOpsIntegrationRolloutState::Failed,
            Some("sha256:plan".into()),
            Some("failed visibly".into()),
            1,
            2,
            now,
        );
        assert_eq!(
            state.integrations["cloudflare"].state,
            GitOpsIntegrationRolloutState::Failed
        );
        assert_eq!(
            state.integrations["cloudflare"].plan_hash.as_deref(),
            Some("sha256:plan")
        );
        assert_eq!(state.integrations["cloudflare"].applied, 1);
        assert_eq!(state.integrations["cloudflare"].planned, 2);
        assert!(state.integrations["cloudflare"].finished_at.is_some());
        state.validate().unwrap();
    }

    #[test]
    fn integration_state_validation_and_resume_detect_changes() {
        let now = from_unix_secs(1_700_000_000);
        let plan = plan_with_integration("sha256:one");
        let state = GitOpsRolloutState::from_plan(&plan, now);
        // Schema 2 remains readable for the domain validator.
        let mut v2 = GitOpsRolloutState::from_plan(&plan_with_integration_empty(), now);
        v2.schema_version = 2;
        v2.validate().unwrap();

        let mut bad = state.clone();
        bad.integrations.get_mut("cloudflare").unwrap().phase =
            crate::gitops::GitOpsIntegrationPhase::AfterHosts;
        assert!(bad.validate().is_err());

        let mut changed = plan.clone();
        changed.integrations[0].declaration_digest = "sha256:two".into();
        let recomputed = changed.with_hash();
        assert!(!state.resumes_plan(&recomputed));
        assert!(state.resumes_plan(&plan));
    }

    fn plan_with_integration_empty() -> GitOpsPlan {
        plan()
    }
}
