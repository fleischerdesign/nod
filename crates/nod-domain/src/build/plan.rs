//! Deterministic build plan, candidate/pool policy, trust and plan hash.
//!
//! `plan_hash` is a canonical SHA-256 over deterministic plan fields only:
//! source pin, adapter/descriptor version, graph digest, targets, verification
//! policy, normalized pool selectors and ordered candidate policy, trust and
//! distribution requirements, authority identity/scope and deterministic
//! limits. Timestamps, live availability, leases, assignments and cache-hit
//! state are excluded.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::{
    validate_open_metadata, BuildSystemDescriptor, BuildSystemId, CandidateId, FeatureLabel,
    IsolationPolicy, NetworkPolicy, PlatformLabel, VerificationMode,
};
use crate::build::error::BuildError;
use crate::build::model::{
    validate_text, BuildAuthorityPolicy, BuildGraph, BuildOutputSpec, BuildPlanHash, BuildStep,
    CanonicalDigest, GraphDigest, OutputRef, SourcePin,
};
use crate::identity::NodeId;

/// Supported build plan schema version.
pub const BUILD_PLAN_SCHEMA_VERSION: u32 = 1;
/// Maximum number of candidate builders in one plan.
pub const MAX_PLAN_CANDIDATES: usize = 1024;
/// Maximum pool selectors in one plan.
pub const MAX_POOL_SELECTORS: usize = 256;

/// Distributed build execution mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DistributedBuildMode {
    /// Distributed build disabled; keep the existing single-builder path.
    #[default]
    Off,
    /// Try distributed graph build; deterministically fall back before build
    /// when the graph/policy/candidates cannot be distributed.
    Auto,
    /// Require distributed graph build; fail typed instead of falling back.
    Required,
}

impl DistributedBuildMode {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            DistributedBuildMode::Off => "off",
            DistributedBuildMode::Auto => "auto",
            DistributedBuildMode::Required => "required",
        }
    }

    /// Parses `off|auto|required`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(DistributedBuildMode::Off),
            "auto" => Some(DistributedBuildMode::Auto),
            "required" => Some(DistributedBuildMode::Required),
            _ => None,
        }
    }
}

/// Normalizes and validates unordered builder pool selectors.
///
/// Supported selector forms: exact host/candidate name, `tag:<tag>`,
/// `role:<role>`, `local`, `target`. The result is sorted/deduplicated.
pub fn normalize_pool_selectors(selectors: &[String]) -> Result<Vec<String>, BuildError> {
    if selectors.len() > MAX_POOL_SELECTORS {
        return Err(BuildError::GraphInvalid(format!(
            "build pool exceeds {MAX_POOL_SELECTORS} selectors"
        )));
    }
    let mut normalized = Vec::with_capacity(selectors.len());
    let mut seen = BTreeSet::new();
    for selector in selectors {
        validate_text("build pool selector", selector, 128)?;
        if selector.contains(['*', '?']) {
            return Err(BuildError::GraphInvalid(format!(
                "build pool selector `{selector}` must be an exact candidate, tag:<tag>, role:<role>, local or target"
            )));
        }
        if selector == "local" || selector == "target" {
            // accepted
        } else if let Some(tag) = selector.strip_prefix("tag:") {
            validate_selector_value("tag", tag)?;
        } else if let Some(role) = selector.strip_prefix("role:") {
            validate_selector_value("role", role)?;
        } else if selector.starts_with("tag:")
            || selector.starts_with("role:")
            || selector.contains(char::is_whitespace)
        {
            return Err(BuildError::GraphInvalid(format!(
                "build pool selector `{selector}` is malformed"
            )));
        }
        if seen.insert(selector.clone()) {
            normalized.push(selector.clone());
        }
    }
    normalized.sort();
    Ok(normalized)
}

fn validate_selector_value(kind: &str, value: &str) -> Result<(), BuildError> {
    if value.is_empty()
        || value.len() > 128
        || value.trim() != value
        || value
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == ':' || c == '*')
    {
        return Err(BuildError::GraphInvalid(format!(
            "build pool {kind} selector value `{value}` is invalid"
        )));
    }
    Ok(())
}

/// One declared builder candidate and its capability profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCandidate {
    /// Stable candidate id (host/candidate name).
    pub candidate_id: CandidateId,
    /// Pinned builder node identity, when known.
    #[serde(default)]
    pub node_id: Option<NodeId>,
    /// Whether the candidate runs in the coordinator's local store.
    #[serde(default)]
    pub local: bool,
    /// Open candidate origin label (for example `pool_host`, `configured`,
    /// `local`, `target`).
    #[serde(default)]
    pub kind: Option<String>,
    /// Open selector that produced this candidate, when any.
    #[serde(default)]
    pub selector: Option<String>,
    /// Adapter ids the candidate can execute.
    pub adapters: Vec<BuildSystemId>,
    /// Open platform labels the candidate supports.
    pub platforms: Vec<PlatformLabel>,
    /// Open feature labels the candidate advertises.
    #[serde(default)]
    pub features: Vec<FeatureLabel>,
    /// Verification modes the candidate/builder supports.
    pub verification_modes: Vec<VerificationMode>,
    /// Isolation policies the candidate supports.
    pub isolation: Vec<IsolationPolicy>,
    /// Network policies the candidate supports.
    pub network_policies: Vec<NetworkPolicy>,
    /// Maximum concurrent slots advertised by the builder.
    pub max_slots: u32,
    /// Open bounded candidate metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildCandidate {
    /// Normalizes unordered capability sets without changing candidate order.
    pub fn normalize(&mut self) {
        self.adapters.sort();
        self.adapters.dedup();
        self.platforms.sort();
        self.platforms.dedup();
        self.features.sort();
        self.features.dedup();
        self.verification_modes.sort_by_key(|mode| mode.as_str());
        self.verification_modes.dedup();
        self.isolation.sort_by_key(|policy| policy.as_str());
        self.isolation.dedup();
        self.network_policies.sort_by_key(|policy| policy.as_str());
        self.network_policies.dedup();
    }

    /// Validates candidate capability fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.max_slots == 0 || self.max_slots > 1024 {
            return Err(BuildError::GraphInvalid(format!(
                "candidate `{}` max_slots must be 1..=1024",
                self.candidate_id
            )));
        }
        if self.adapters.is_empty() {
            return Err(BuildError::GraphInvalid(format!(
                "candidate `{}` must declare at least one adapter",
                self.candidate_id
            )));
        }
        if self.platforms.is_empty() {
            return Err(BuildError::GraphInvalid(format!(
                "candidate `{}` must declare at least one platform",
                self.candidate_id
            )));
        }
        if self.verification_modes.is_empty() {
            return Err(BuildError::GraphInvalid(format!(
                "candidate `{}` must declare verification modes",
                self.candidate_id
            )));
        }
        if self.isolation.is_empty() {
            return Err(BuildError::GraphInvalid(format!(
                "candidate `{}` must declare isolation support",
                self.candidate_id
            )));
        }
        if let Some(kind) = &self.kind {
            validate_text("candidate kind", kind, 128)?;
        }
        if let Some(selector) = &self.selector {
            validate_text("candidate selector", selector, 128)?;
        }
        validate_open_metadata(&self.metadata)
    }

    /// Whether this candidate's capability profile satisfies one step.
    pub fn supports_step(
        &self,
        adapter_id: &BuildSystemId,
        step: &BuildStep,
        verification: VerificationMode,
    ) -> bool {
        self.adapters.contains(adapter_id)
            && self.max_slots >= step.requirements.slots
            && self
                .platforms
                .iter()
                .any(|platform| step.requirements.systems.contains(platform))
            && step
                .requirements
                .features
                .iter()
                .all(|feature| self.features.contains(feature))
            && self.verification_modes.contains(&verification)
            && self.isolation.contains(&step.requirements.isolation)
            && self.network_policies.contains(&step.requirements.network)
    }
}

/// Declared trust policy for builders and final output distribution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildTrustPolicy {
    /// Explicitly trusted builder node ids (unordered set).
    #[serde(default)]
    pub trusted_builder_node_ids: Vec<NodeId>,
    /// Explicitly trusted distribution target node ids (unordered set).
    #[serde(default)]
    pub distribution_trusted_nodes: Vec<NodeId>,
    /// Trust the local executor/candidate by default.
    #[serde(default = "default_true")]
    pub trust_local: bool,
    /// Allow untrusted builders for content-addressed/rebuild verification
    /// modes; trusted-builder mode always requires explicit trust.
    #[serde(default)]
    pub allow_untrusted_verified_builders: bool,
    /// Require signed output evidence/artifacts.
    #[serde(default)]
    pub require_signed_outputs: bool,
}

fn default_true() -> bool {
    true
}

impl Default for BuildTrustPolicy {
    fn default() -> Self {
        Self {
            trusted_builder_node_ids: Vec::new(),
            distribution_trusted_nodes: Vec::new(),
            trust_local: true,
            allow_untrusted_verified_builders: false,
            require_signed_outputs: false,
        }
    }
}

impl BuildTrustPolicy {
    /// Normalizes unordered node sets.
    pub fn normalize(&mut self) {
        self.trusted_builder_node_ids.sort();
        self.trusted_builder_node_ids.dedup();
        self.distribution_trusted_nodes.sort();
        self.distribution_trusted_nodes.dedup();
    }

    /// Validates bounded trust sets.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.trusted_builder_node_ids.len() > 4096
            || self.distribution_trusted_nodes.len() > 4096
        {
            return Err(BuildError::GraphInvalid(
                "trust policy exceeds node set bounds".into(),
            ));
        }
        Ok(())
    }

    /// Whether a candidate is explicitly trusted as a builder.
    pub fn trusts_builder(&self, candidate: &BuildCandidate) -> bool {
        if candidate.local && self.trust_local {
            return true;
        }
        candidate
            .node_id
            .as_ref()
            .is_some_and(|node_id| self.trusted_builder_node_ids.contains(node_id))
    }

    /// Enforces builder trust for the active verification mode.
    pub fn authorize_builder(
        &self,
        candidate: &BuildCandidate,
        mode: VerificationMode,
    ) -> Result<(), BuildError> {
        if self.trusts_builder(candidate) {
            return Ok(());
        }
        if mode == VerificationMode::TrustedBuilder || !self.allow_untrusted_verified_builders {
            return Err(BuildError::BuilderUntrusted(format!(
                "builder candidate `{}` is not trusted for verification mode `{}`",
                candidate.candidate_id,
                mode.as_str()
            )));
        }
        Ok(())
    }
}

/// Batching policy for grouping small ready steps into one lease/builder run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBatchingPolicy {
    /// Whether batching is enabled.
    #[serde(default)]
    pub enabled: bool,
    /// Maximum steps in one batch.
    #[serde(default = "default_batch_steps")]
    pub max_steps_per_batch: u32,
    /// Maximum total slots consumed by one batch.
    #[serde(default = "default_batch_slots")]
    pub max_total_slots: u32,
}

fn default_batch_steps() -> u32 {
    16
}

fn default_batch_slots() -> u32 {
    8
}

impl Default for BuildBatchingPolicy {
    fn default() -> Self {
        Self {
            enabled: false,
            max_steps_per_batch: default_batch_steps(),
            max_total_slots: default_batch_slots(),
        }
    }
}

impl BuildBatchingPolicy {
    /// Validates batching bounds.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.max_steps_per_batch == 0 || self.max_steps_per_batch > 1024 {
            return Err(BuildError::GraphInvalid(
                "batching max_steps_per_batch must be 1..=1024".into(),
            ));
        }
        if self.max_total_slots == 0 || self.max_total_slots > 1024 {
            return Err(BuildError::GraphInvalid(
                "batching max_total_slots must be 1..=1024".into(),
            ));
        }
        Ok(())
    }
}

/// Deterministic plan limits/policies (never measured durations or live load).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlanLimits {
    /// Maximum parallel steps in a campaign.
    pub max_parallel: u32,
    /// Retry budget per step.
    pub max_retries: u32,
    /// Default per-step timeout in milliseconds.
    #[serde(default)]
    pub step_timeout_ms: Option<u64>,
    /// Build lease TTL in seconds.
    pub lease_ttl_secs: u64,
    /// Batching policy.
    #[serde(default)]
    pub batching: BuildBatchingPolicy,
}

impl Default for BuildPlanLimits {
    fn default() -> Self {
        Self {
            max_parallel: 4,
            max_retries: 2,
            step_timeout_ms: None,
            lease_ttl_secs: 60,
            batching: BuildBatchingPolicy::default(),
        }
    }
}

impl BuildPlanLimits {
    /// Validates limit bounds.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.max_parallel == 0 || self.max_parallel > 1024 {
            return Err(BuildError::GraphInvalid(
                "plan max_parallel must be 1..=1024".into(),
            ));
        }
        if self.max_retries > 64 {
            return Err(BuildError::GraphInvalid(
                "plan max_retries must be at most 64".into(),
            ));
        }
        if let Some(timeout) = self.step_timeout_ms {
            if timeout == 0 {
                return Err(BuildError::GraphInvalid(
                    "plan step_timeout_ms must be greater than zero".into(),
                ));
            }
        }
        if self.lease_ttl_secs == 0 || self.lease_ttl_secs > 86_400 {
            return Err(BuildError::GraphInvalid(
                "plan lease_ttl_secs must be 1..=86400".into(),
            ));
        }
        self.batching.validate()
    }
}

/// Complete deterministic distributed build plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlan {
    /// Plan schema version (must be [`BUILD_PLAN_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Derived stable plan id (excluded from the hash).
    #[serde(default)]
    pub plan_id: String,
    /// Canonical deterministic plan hash (`sha256:<hex>`).
    pub plan_hash: BuildPlanHash,
    /// Pinned source identity.
    pub source: SourcePin,
    /// Adapter id.
    pub adapter_id: BuildSystemId,
    /// Adapter version label.
    pub adapter_version: String,
    /// Descriptor schema version.
    pub descriptor_schema_version: u32,
    /// Content digest of the planned graph.
    pub graph_digest: GraphDigest,
    /// Top-level target outputs (unordered set, sorted/deduplicated).
    pub targets: Vec<OutputRef>,
    /// Effective verification policy (required mode).
    pub verification: VerificationMode,
    /// Normalized builder pool selectors (unordered set, sorted).
    #[serde(default)]
    pub pool_selectors: Vec<String>,
    /// Deterministically ordered builder candidate/eligibility policy.
    #[serde(default)]
    pub candidates: Vec<BuildCandidate>,
    /// Trust and distribution requirements for builders/final outputs.
    pub trust: BuildTrustPolicy,
    /// Authority identity and scope policy.
    pub authority: BuildAuthorityPolicy,
    /// Deterministic limits/policies.
    pub limits: BuildPlanLimits,
    /// Open bounded plan metadata.
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

impl BuildPlan {
    /// Builds, normalizes, validates and stamps a plan hash/plan id.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        source: SourcePin,
        adapter_id: BuildSystemId,
        adapter_version: impl Into<String>,
        descriptor_schema_version: u32,
        graph_digest: GraphDigest,
        targets: Vec<OutputRef>,
        verification: VerificationMode,
        pool_selectors: Vec<String>,
        candidates: Vec<BuildCandidate>,
        trust: BuildTrustPolicy,
        authority: BuildAuthorityPolicy,
        limits: BuildPlanLimits,
        metadata: BTreeMap<String, String>,
    ) -> Result<Self, BuildError> {
        let normalized_selectors = normalize_pool_selectors(&pool_selectors)?;
        let mut plan = Self {
            schema_version: BUILD_PLAN_SCHEMA_VERSION,
            plan_id: String::new(),
            plan_hash: BuildPlanHash::parse(&format!("sha256:{}", "0".repeat(64)))
                .expect("zero hash is valid"),
            source,
            adapter_id,
            adapter_version: adapter_version.into(),
            descriptor_schema_version,
            graph_digest,
            targets,
            verification,
            pool_selectors: normalized_selectors,
            candidates,
            trust,
            authority,
            limits,
            metadata,
        };
        plan.normalize();
        plan.validate_fields()?;
        let new_hash = plan.compute_hash()?;
        plan.plan_hash = new_hash;
        plan.plan_id = plan_id_for_hash(&plan.plan_hash);
        Ok(plan)
    }

    /// Sorts/deduplicates unordered collections; preserves candidate order.
    pub fn normalize(&mut self) {
        self.targets.sort();
        self.targets.dedup();
        self.pool_selectors.sort();
        self.pool_selectors.dedup();
        self.candidates
            .iter_mut()
            .for_each(BuildCandidate::normalize);
        self.trust.normalize();
        self.authority.normalize();
    }

    fn normalized(&self) -> Self {
        let mut normalized = self.clone();
        normalized.normalize();
        normalized
    }

    /// Computes the canonical plan hash over deterministic fields only.
    pub fn compute_hash(&self) -> Result<BuildPlanHash, BuildError> {
        let mut normalized = self.normalized();
        normalized.plan_hash = BuildPlanHash::parse(&format!("sha256:{}", "0".repeat(64)))
            .expect("zero hash is valid");
        normalized.plan_id.clear();
        let bytes =
            crate::canonical::canonical_json_without_fields(&normalized, &["plan_hash", "plan_id"])
                .map_err(|error| {
                    BuildError::GraphInvalid(format!("cannot canonicalize plan: {error}"))
                })?;
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let digest = hasher.finalize();
        use std::fmt::Write as _;
        let mut hex = String::with_capacity(64);
        for byte in digest {
            let _ = write!(&mut hex, "{byte:02x}");
        }
        BuildPlanHash::from_hex(&hex)
    }

    /// Validates schema, fields and candidate/trust metadata without hash.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_PLAN_SCHEMA_VERSION {
            return Err(BuildError::GraphInvalid(format!(
                "unsupported build plan schema version {}",
                self.schema_version
            )));
        }
        if self.adapter_version.trim().is_empty()
            || self.adapter_version.len() > 128
            || self.adapter_version.chars().any(char::is_control)
        {
            return Err(BuildError::GraphInvalid(
                "plan adapter_version is invalid".into(),
            ));
        }
        if self.descriptor_schema_version == 0 {
            return Err(BuildError::GraphInvalid(
                "plan descriptor_schema_version must be greater than zero".into(),
            ));
        }
        self.source.validate()?;
        if self.targets.is_empty() {
            return Err(BuildError::GraphInvalid(
                "build plan requires at least one target output".into(),
            ));
        }
        normalize_pool_selectors(&self.pool_selectors)?;
        if self.candidates.len() > MAX_PLAN_CANDIDATES {
            return Err(BuildError::GraphInvalid(format!(
                "build plan exceeds {MAX_PLAN_CANDIDATES} candidates"
            )));
        }
        let mut candidate_ids = BTreeSet::new();
        for candidate in &self.candidates {
            candidate.validate()?;
            if !candidate_ids.insert(candidate.candidate_id.as_str()) {
                return Err(BuildError::GraphInvalid(format!(
                    "duplicate builder candidate id `{}`",
                    candidate.candidate_id
                )));
            }
        }
        self.trust.validate()?;
        self.authority.validate()?;
        self.limits.validate()?;
        validate_open_metadata(&self.metadata)?;
        Ok(())
    }

    /// Validates structure and verifies the stored plan hash.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.verify_hash()
    }

    /// Verifies the stored plan hash matches the canonical plan content.
    pub fn verify_hash(&self) -> Result<(), BuildError> {
        let expected = self.compute_hash()?;
        if expected != self.plan_hash {
            return Err(BuildError::PlanMismatch(format!(
                "plan hash mismatch: stored {}, recomputed {}",
                self.plan_hash, expected
            )));
        }
        Ok(())
    }

    /// Verifies that an externally presented plan hash matches this plan
    /// (approval/policy binding check before any build or lease).
    pub fn verify_plan_hash(&self, expected: &str) -> Result<(), BuildError> {
        self.verify_hash()?;
        if self.plan_hash.as_str() != expected {
            return Err(BuildError::PlanMismatch(format!(
                "presented plan hash `{expected}` does not match plan {}",
                self.plan_hash
            )));
        }
        Ok(())
    }

    /// Validates that plan fields agree with a materialized graph digest and
    /// structure.
    pub fn verify_against_graph(&self, graph: &BuildGraph) -> Result<(), BuildError> {
        self.validate()?;
        graph.validate()?;
        if graph.digest != self.graph_digest
            || graph.adapter_id != self.adapter_id
            || graph.adapter_version != self.adapter_version
            || graph.descriptor_schema_version != self.descriptor_schema_version
            || graph.source != self.source
        {
            return Err(BuildError::PlanMismatch(
                "build plan does not match the supplied graph identity".into(),
            ));
        }
        let mut graph_targets = graph.targets.clone();
        graph_targets.sort();
        graph_targets.dedup();
        if graph_targets != self.targets {
            return Err(BuildError::PlanMismatch(
                "build plan targets do not match the graph targets".into(),
            ));
        }
        Ok(())
    }

    /// Returns eligible candidates for one step, preserving candidate order
    /// and enforcing trust policy.
    pub fn eligible_candidates_for_step<'a>(&'a self, step: &BuildStep) -> Vec<&'a BuildCandidate> {
        self.candidates
            .iter()
            .filter(|candidate| {
                candidate.supports_step(&self.adapter_id, step, self.verification)
                    && self
                        .trust
                        .authorize_builder(candidate, self.verification)
                        .is_ok()
            })
            .collect()
    }

    /// Validates that every step has at least one eligible trusted candidate.
    pub fn validate_eligible_candidates(&self, graph: &BuildGraph) -> Result<(), BuildError> {
        for step in &graph.steps {
            if self.eligible_candidates_for_step(step).is_empty() {
                return Err(BuildError::NoEligibleBuilder(format!(
                    "no eligible trusted builder candidate for step `{}`",
                    step.id
                )));
            }
        }
        Ok(())
    }

    /// Verifies descriptor compatibility and candidate/step eligibility.
    pub fn validate_against_descriptor(
        &self,
        descriptor: &BuildSystemDescriptor,
        graph: &BuildGraph,
    ) -> Result<(), BuildError> {
        if descriptor.adapter_id != self.adapter_id {
            return Err(BuildError::AdapterUnsupported(format!(
                "descriptor adapter `{}` does not match plan adapter `{}`",
                descriptor.adapter_id, self.adapter_id
            )));
        }
        if descriptor.adapter_version != self.adapter_version
            || descriptor.descriptor_schema_version != self.descriptor_schema_version
        {
            return Err(BuildError::PlanMismatch(
                "descriptor version does not match plan adapter version".into(),
            ));
        }
        let requirements: Vec<_> = graph
            .steps
            .iter()
            .map(|step| step.requirements.clone())
            .collect();
        descriptor.require_verification(self.verification, &requirements)?;
        for step in &graph.steps {
            if !descriptor.supports_action(&step.action.action_kind, step.action.schema_version) {
                return Err(BuildError::AdapterUnsupported(format!(
                    "adapter `{}` does not support action `{}` schema version {}",
                    descriptor.adapter_id, step.action.action_kind, step.action.schema_version
                )));
            }
        }
        self.validate_eligible_candidates(graph)
    }

    /// Checks whether every step's declared outputs have content identities
    /// (for content-addressed mode validation).
    pub fn step_outputs_have_identities(step: &BuildStep) -> bool {
        !step.outputs.is_empty()
            && step
                .outputs
                .iter()
                .all(|output: &BuildOutputSpec| output.expected_identity.is_some())
    }

    /// Lists distinct expected output identities in deterministic order.
    pub fn output_identities(&self, graph: &BuildGraph) -> Vec<CanonicalDigest> {
        let _ = self;
        let mut identities: Vec<CanonicalDigest> = graph
            .steps
            .iter()
            .flat_map(|step| step.outputs.iter())
            .filter_map(|output| output.expected_identity.clone())
            .collect();
        identities.sort();
        identities.dedup();
        identities
    }
}

fn plan_id_for_hash(hash: &BuildPlanHash) -> String {
    let hex = hash
        .as_str()
        .strip_prefix("sha256:")
        .unwrap_or(hash.as_str());
    let prefix: String = hex.chars().take(32).collect();
    format!("plan-{prefix}")
}

#[cfg(test)]
mod tests {
    fn test_node_id(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    use super::*;
    use crate::build::descriptor::{
        ActionKind, BuildRequirements, BuildSystemDescriptor, FeatureLabel, OutputName, StepId,
    };
    use crate::build::model::{ActionEnvelope, BuildFallback, BuildGraph as Graph, BuildStep};

    use std::collections::BTreeMap;

    fn adapter() -> BuildSystemId {
        BuildSystemId::parse("test").unwrap()
    }

    fn sample_graph() -> Graph {
        let step = BuildStep {
            id: StepId::parse("leaf").unwrap(),
            action: ActionEnvelope::new(
                adapter(),
                ActionKind::parse("test.action").unwrap(),
                1,
                b"leaf".to_vec(),
            )
            .unwrap(),
            inputs: Vec::new(),
            depends_on: Vec::new(),
            outputs: vec![BuildOutputSpec {
                name: OutputName::parse("out").unwrap(),
                expected_identity: None,
                verification_hints: BTreeMap::new(),
            }],
            requirements: BuildRequirements::default(),
            metadata: BTreeMap::new(),
        };
        Graph::new(
            SourcePin::pinned("rev-1", None, Some("/src".into())).unwrap(),
            adapter(),
            "1",
            crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
            vec![step],
            vec![OutputRef {
                step_id: StepId::parse("leaf").unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            BTreeMap::new(),
            None,
        )
        .unwrap()
    }

    fn candidate(id: &str, node: u8, local: bool) -> BuildCandidate {
        BuildCandidate {
            candidate_id: CandidateId::parse(id).unwrap(),
            node_id: Some(test_node_id(node)),
            local,
            kind: Some("pool_host".into()),
            selector: Some("tag:builder".into()),
            adapters: vec![adapter()],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None],
            max_slots: 4,
            metadata: BTreeMap::new(),
        }
    }

    fn plan(candidates: Vec<BuildCandidate>) -> BuildPlan {
        let graph = sample_graph();
        BuildPlan::new(
            graph.source.clone(),
            adapter(),
            "1",
            crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
            graph.digest.clone(),
            graph.targets.clone(),
            VerificationMode::TrustedBuilder,
            vec!["tag:builder".into(), "local".into(), "tag:builder".into()],
            candidates,
            BuildTrustPolicy::default(),
            BuildAuthorityPolicy {
                authority_id: crate::build::descriptor::AuthorityId::parse("node-a").unwrap(),
                scope: vec!["scope-b".into(), "scope-a".into(), "scope-a".into()],
                tenant: None,
                trust_domain: None,
            },
            BuildPlanLimits::default(),
            BTreeMap::new(),
        )
        .unwrap()
    }

    #[test]
    fn plan_hash_is_deterministic_order_independent_and_sensitive() {
        let first = plan(vec![
            candidate("builder-a", 1, false),
            candidate("builder-b", 2, false),
        ]);
        first.validate().unwrap();
        assert!(first.plan_hash.as_str().starts_with("sha256:"));
        assert!(first.plan_id.starts_with("plan-"));
        assert_eq!(
            first.pool_selectors,
            vec!["local".to_string(), "tag:builder".into()]
        );
        assert_eq!(
            first.authority.scope,
            vec!["scope-a".to_string(), "scope-b".into()]
        );

        // Reordering unordered sets (pool selectors, scope, targets, candidate capabilities)
        // preserves the hash; candidate priority order is semantic and changes it.
        let mut reordered = first.clone();
        reordered.pool_selectors.reverse();
        reordered.authority.scope.reverse();
        reordered.targets.reverse();
        reordered.plan_hash = BuildPlanHash::parse(&format!("sha256:{}", "0".repeat(64))).unwrap();
        reordered.plan_id.clear();
        assert_eq!(reordered.compute_hash().unwrap(), first.plan_hash);

        let mut swapped_candidates = first.clone();
        swapped_candidates.candidates.reverse();
        let new_hash = swapped_candidates.compute_hash().unwrap();
        assert_ne!(new_hash, first.plan_hash);

        // Each deterministic field changes the hash.
        let mut changed = first.clone();
        changed.verification = VerificationMode::ContentAddressed;
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.graph_digest = GraphDigest::parse(&format!("sha256:{}", "c".repeat(64))).unwrap();
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.source.revision = "rev-2".into();
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.limits.max_retries += 1;
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.candidates[0]
            .features
            .push(FeatureLabel::parse("gpu").unwrap());
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.trust.require_signed_outputs = true;
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
        let mut changed = first.clone();
        changed.authority.tenant = Some("tenant-a".into());
        assert_ne!(changed.compute_hash().unwrap(), first.plan_hash);
    }

    #[test]
    fn plan_hash_ignores_volatile_lease_assignment_fields_and_verifies_tamper() {
        let first = plan(vec![candidate("builder-a", 1, false)]);
        // Plan has no timestamp/lease fields; verify stored hash catches tamper.
        let mut tampered = first.clone();
        tampered.limits.max_parallel += 1;
        assert!(matches!(
            tampered.verify_hash(),
            Err(BuildError::PlanMismatch(_))
        ));
        assert!(matches!(
            first.verify_plan_hash(&format!("sha256:{}", "0".repeat(64))),
            Err(BuildError::PlanMismatch(_))
        ));
        first.verify_plan_hash(first.plan_hash.as_str()).unwrap();
        // Plan ids are derived, not trusted.
        let mut changed_id = first.clone();
        changed_id.plan_id = "other".into();
        assert_eq!(changed_id.compute_hash().unwrap(), first.plan_hash);
    }

    #[test]
    fn plan_validates_against_graph_and_descriptor_and_candidate_eligibility() {
        let graph = sample_graph();
        let plan = plan(vec![candidate("builder-a", 1, false)]);
        plan.verify_against_graph(&graph).unwrap();
        let mut descriptor = BuildSystemDescriptor {
            adapter_id: adapter(),
            adapter_version: "1".into(),
            descriptor_schema_version: crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
            action_schemas: vec![crate::build::descriptor::ActionSchema {
                action_kind: ActionKind::parse("test.action").unwrap(),
                schema_version: 1,
            }],
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None],
            supports_distributed_graph: true,
            rebuild_support: crate::build::descriptor::BuildRebuildSupport {
                comparable: true,
                content_addressed: true,
                requires_explicit_opt_in: true,
            },
            metadata: BTreeMap::new(),
        };
        descriptor = descriptor.normalized_validated().unwrap();
        let mut trusted = plan.clone();
        trusted.trust.trusted_builder_node_ids = vec![test_node_id(1)];
        trusted.plan_hash = trusted.compute_hash().unwrap();
        trusted
            .validate_against_descriptor(&descriptor, &graph)
            .unwrap();

        // Untrusted default plan with remote candidate is ineligible for trusted-builder.
        assert!(matches!(
            plan.validate_eligible_candidates(&graph),
            Err(BuildError::NoEligibleBuilder(_))
        ));
        assert!(matches!(
            plan.verify_against_graph(
                &Graph::new(
                    SourcePin::pinned("rev-2", None, None).unwrap(),
                    adapter(),
                    "1",
                    crate::build::descriptor::BUILD_DESCRIPTOR_SCHEMA_VERSION,
                    graph.steps.clone(),
                    graph.targets.clone(),
                    BTreeMap::new(),
                    Some(BuildFallback::single_builder_closure("x")),
                )
                .unwrap()
            ),
            Err(BuildError::PlanMismatch(_))
        ));

        // Unsupported descriptor action schema fails typed.
        let mut bad_descriptor = descriptor.clone();
        bad_descriptor.action_schemas[0].schema_version = 2;
        let bad_descriptor = bad_descriptor.normalized_validated().unwrap();
        assert!(matches!(
            trusted.validate_against_descriptor(&bad_descriptor, &graph),
            Err(BuildError::AdapterUnsupported(_))
        ));

        // Remote candidate must be trusted for trusted-builder; untrusted allowed only
        // with explicit verified-mode policy.
        let remote = candidate("builder-b", 2, false);
        assert!(matches!(
            BuildTrustPolicy::default()
                .authorize_builder(&remote, VerificationMode::TrustedBuilder),
            Err(BuildError::BuilderUntrusted(_))
        ));
        let mut trust = BuildTrustPolicy {
            allow_untrusted_verified_builders: true,
            ..BuildTrustPolicy::default()
        };
        assert!(trust
            .authorize_builder(&remote, VerificationMode::ContentAddressed)
            .is_ok());
        assert!(matches!(
            trust.authorize_builder(&remote, VerificationMode::TrustedBuilder),
            Err(BuildError::BuilderUntrusted(_))
        ));
        trust.trusted_builder_node_ids = vec![remote.node_id.unwrap()];
        assert!(trust
            .authorize_builder(&remote, VerificationMode::TrustedBuilder)
            .is_ok());
        assert!(trust
            .authorize_builder(
                &candidate("local", 0, true),
                VerificationMode::TrustedBuilder
            )
            .is_ok());
    }

    #[test]
    fn pool_selectors_candidate_support_and_limits_validate() {
        assert_eq!(
            normalize_pool_selectors(&[
                "tag:builder".into(),
                "local".into(),
                "role:build".into(),
                "host-1".into(),
                "local".into()
            ])
            .unwrap(),
            vec![
                "host-1".to_string(),
                "local".to_string(),
                "role:build".into(),
                "tag:builder".into()
            ]
        );
        for bad in ["", "tag:", "role:", "bad*", "tag:a b"] {
            assert!(
                normalize_pool_selectors(&[bad.to_string()]).is_err(),
                "selector {bad:?} should be rejected"
            );
        }
        let step = BuildStep {
            id: StepId::parse("s").unwrap(),
            action: ActionEnvelope::new(
                adapter(),
                ActionKind::parse("test.action").unwrap(),
                1,
                b"s".to_vec(),
            )
            .unwrap(),
            inputs: Vec::new(),
            depends_on: Vec::new(),
            outputs: vec![BuildOutputSpec {
                name: OutputName::parse("out").unwrap(),
                expected_identity: None,
                verification_hints: BTreeMap::new(),
            }],
            requirements: BuildRequirements {
                systems: vec![PlatformLabel::parse("linux").unwrap()],
                features: vec![FeatureLabel::parse("kvm").unwrap()],
                slots: 2,
                ..BuildRequirements::default()
            },
            metadata: BTreeMap::new(),
        };
        let cand = candidate("builder-a", 1, false);
        assert!(cand.supports_step(&adapter(), &step, VerificationMode::TrustedBuilder));
        let mut too_small = cand.clone();
        too_small.max_slots = 1;
        assert!(!too_small.supports_step(&adapter(), &step, VerificationMode::TrustedBuilder));
        let mut no_kvm = cand.clone();
        no_kvm.features.clear();
        assert!(!no_kvm.supports_step(&adapter(), &step, VerificationMode::TrustedBuilder));
        let mut other_system = cand.clone();
        other_system.platforms = vec![PlatformLabel::parse("riscv").unwrap()];
        assert!(!other_system.supports_step(&adapter(), &step, VerificationMode::TrustedBuilder));
        let mut no_network = cand.clone();
        no_network.network_policies.clear();
        let mut fodo = step.clone();
        fodo.requirements.network = NetworkPolicy::FixedOutput;
        assert!(!no_network.supports_step(&adapter(), &fodo, VerificationMode::TrustedBuilder));

        let mut limits = BuildPlanLimits::default();
        limits.validate().unwrap();
        limits.max_parallel = 0;
        assert!(limits.validate().is_err());
        let mut batching = BuildBatchingPolicy::default();
        batching.validate().unwrap();
        batching.max_steps_per_batch = 0;
        assert!(batching.validate().is_err());
    }

    #[test]
    fn plan_metadata_and_candidate_validation_reject_secrets_and_bad_shapes() {
        let mut bad = BuildCandidate {
            candidate_id: CandidateId::parse("b").unwrap(),
            node_id: None,
            local: true,
            kind: None,
            selector: None,
            adapters: vec![adapter()],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: Vec::new(),
            verification_modes: vec![VerificationMode::TrustedBuilder],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![],
            max_slots: 1,
            metadata: BTreeMap::new(),
        };
        bad.validate().unwrap();
        bad.max_slots = 0;
        assert!(bad.validate().is_err());
        bad.max_slots = 1;
        bad.adapters.clear();
        assert!(bad.validate().is_err());
        let mut metadata = BTreeMap::new();
        metadata.insert("password".into(), "x".into());
        let cand = BuildCandidate {
            adapters: vec![adapter()],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            verification_modes: vec![VerificationMode::TrustedBuilder],
            isolation: vec![IsolationPolicy::Sandboxed],
            metadata,
            ..bad
        };
        assert!(cand.validate().is_err());
    }
}
