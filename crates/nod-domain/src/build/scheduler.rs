//! Pure scheduler primitives: deterministic ordering, dependency readiness,
//! cache-skip decisions, batching, retry/attempt selection, cancellation and
//! lease-expiry primitives. No I/O or live-load facts enter these functions.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::build::descriptor::{BuildSystemId, CampaignId, OutputName, StepId, VerificationMode};
use crate::build::error::BuildError;
use crate::build::lease::{check_result_fencing, BuildLeaseIdentity};
use crate::build::model::{
    BuildContentRef, BuildGraph, BuildStep, BuildUsage, CanonicalDigest, VerificationRecord,
};
use crate::build::plan::{BuildBatchingPolicy, BuildCandidate, BuildPlanLimits, BuildTrustPolicy};
use crate::build::state::{
    BuildCampaignState, BuildEventOutcome, BuildLeaseRecord, BuildStateEvent, BuildStepStatus,
};
use crate::time::Timestamp;

/// Dependency readiness classification for one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DependencyState {
    /// All upstream outputs are available/verified.
    Ready,
    /// At least one upstream step has not produced verified outputs yet.
    Waiting(Vec<StepId>),
    /// At least one upstream step failed/cancelled terminally.
    Blocked(Vec<StepId>),
}

/// Dependency readiness of `step` against campaign state.
pub fn dependency_state(step: &BuildStep, state: &BuildCampaignState) -> DependencyState {
    let mut waiting = Vec::new();
    let mut blocked = Vec::new();
    for dependency in &step.depends_on {
        match state.steps.get(dependency) {
            Some(upstream) if upstream.status.outputs_ready() => {}
            Some(upstream)
                if matches!(
                    upstream.status,
                    BuildStepStatus::Failed | BuildStepStatus::Cancelled
                ) =>
            {
                blocked.push(dependency.clone());
            }
            _ => waiting.push(dependency.clone()),
        }
    }
    // Transitive block: a step whose dependency is blocked is also blocked.
    if !blocked.is_empty() {
        return DependencyState::Blocked(blocked);
    }
    if !waiting.is_empty() {
        return DependencyState::Waiting(waiting);
    }
    DependencyState::Ready
}

/// Deterministically ordered steps ready for dispatch (all dependencies have
/// available/verified outputs and step is pending/ready/retrying).
pub fn ready_steps(
    graph: &BuildGraph,
    state: &BuildCampaignState,
) -> Result<Vec<StepId>, BuildError> {
    let order = graph.deterministic_step_order()?;
    let mut ready = Vec::new();
    for id in order {
        let Some(step) = graph.step(&id) else {
            continue;
        };
        let Some(status) = state.steps.get(&id) else {
            continue;
        };
        if !matches!(
            status.status,
            BuildStepStatus::Pending | BuildStepStatus::Ready | BuildStepStatus::Retrying
        ) {
            continue;
        }
        if dependency_state(step, state) == DependencyState::Ready {
            ready.push(id);
        }
    }
    Ok(ready)
}

/// Deterministically ordered non-terminal steps blocked by a failed/cancelled
/// upstream dependency.
pub fn blocked_steps(
    graph: &BuildGraph,
    state: &BuildCampaignState,
) -> Result<Vec<StepId>, BuildError> {
    let order = graph.deterministic_step_order()?;
    let mut blocked = Vec::new();
    for id in order {
        let Some(step) = graph.step(&id) else {
            continue;
        };
        let Some(status) = state.steps.get(&id) else {
            continue;
        };
        if status.status.is_terminal() || status.status == BuildStepStatus::Blocked {
            continue;
        }
        if matches!(dependency_state(step, state), DependencyState::Blocked(_)) {
            blocked.push(id);
        }
    }
    Ok(blocked)
}

/// Pure presence description for one cached output (runtime supplies facts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CachedOutputPresence {
    /// Output name.
    pub output: OutputName,
    /// Whether content is present locally / in cache.
    pub present: bool,
    /// Canonical content/NAR digest, when known.
    #[serde(default)]
    pub canonical_digest: Option<CanonicalDigest>,
    /// Content reference, when known.
    #[serde(default)]
    pub reference: Option<BuildContentRef>,
    /// Whether provenance/signature is trusted by policy.
    #[serde(default)]
    pub trusted: bool,
    /// Prior verification result, when available.
    #[serde(default)]
    pub verification: Option<VerificationRecord>,
}

/// Cache-skip decision for one step under the required verification mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CacheDecision {
    /// All outputs are present and verify under the required mode; skip with
    /// cached provenance.
    UseCached(Vec<CachedOutputPresence>),
    /// Outputs must be fetched/rebuilt; carries a deterministic reason.
    Rebuild(String),
}

/// Evaluates whether cached outputs satisfy the step's required verification
/// mode. Untrusted/unverifiable content never satisfies the mode; content
/// mismatches are typed errors.
pub fn evaluate_cached_outputs(
    step: &BuildStep,
    presence: &[CachedOutputPresence],
    mode: VerificationMode,
) -> Result<CacheDecision, BuildError> {
    let by_output: BTreeMap<&str, &CachedOutputPresence> = presence
        .iter()
        .map(|entry| (entry.output.as_str(), entry))
        .collect();
    let mut selected: Vec<CachedOutputPresence> = Vec::with_capacity(step.outputs.len());
    for spec in &step.outputs {
        let Some(entry) = by_output.get(spec.name.as_str()) else {
            return Ok(CacheDecision::Rebuild(format!(
                "output `{}` is not present",
                spec.name
            )));
        };
        if !entry.present || entry.reference.is_none() {
            return Ok(CacheDecision::Rebuild(format!(
                "output `{}` is not present",
                spec.name
            )));
        }
        if let Some(expected) = &spec.expected_identity {
            let Some(digest) = &entry.canonical_digest else {
                return Ok(CacheDecision::Rebuild(format!(
                    "output `{}` has no canonical digest",
                    spec.name
                )));
            };
            if digest != expected {
                return Err(BuildError::OutputMismatch(format!(
                    "cached output `{}` digest {} does not match expected identity {expected}",
                    spec.name, digest
                )));
            }
        }
        match mode {
            VerificationMode::TrustedBuilder => {
                let verified = entry.verification.as_ref().is_some_and(|verification| {
                    verification.verified && verification.mode.satisfies(mode)
                });
                if !entry.trusted || !verified {
                    return Ok(CacheDecision::Rebuild(format!(
                        "cached output `{}` is untrusted or unverifiable for trusted-builder mode",
                        spec.name
                    )));
                }
            }
            VerificationMode::ContentAddressed => {
                if spec.expected_identity.is_none() {
                    return Err(BuildError::VerificationUnsupported(format!(
                        "step output `{}` has no expected content identity for content-addressed mode",
                        spec.name
                    )));
                }
                if entry.canonical_digest.is_none() {
                    return Ok(CacheDecision::Rebuild(format!(
                        "cached output `{}` has no canonical digest",
                        spec.name
                    )));
                }
            }
            VerificationMode::RebuildVerify => {
                if !matches!(
                    step.requirements.rebuild_verifiability,
                    crate::build::descriptor::RebuildVerifiability::Comparable
                        | crate::build::descriptor::RebuildVerifiability::ContentAddressed
                ) {
                    return Err(BuildError::VerificationUnsupported(
                        "step is not explicitly declared rebuild-comparable/content-addressed"
                            .into(),
                    ));
                }
                let verified = entry.verification.as_ref().is_some_and(|verification| {
                    verification.verified && verification.mode.satisfies(mode)
                });
                if !entry.trusted || !verified || entry.canonical_digest.is_none() {
                    return Ok(CacheDecision::Rebuild(format!(
                        "cached output `{}` lacks trusted rebuild-verified provenance",
                        spec.name
                    )));
                }
            }
        }
        selected.push((*entry).clone());
    }
    selected.sort_by(|left, right| left.output.cmp(&right.output));
    Ok(CacheDecision::UseCached(selected))
}

/// One deterministic batch of ready steps bound to one lease/builder run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBatch {
    /// Deterministic grouping key supplied by the grouping hook.
    pub group: String,
    /// Ordered step ids in this batch.
    pub steps: Vec<StepId>,
    /// Total builder slots consumed by the batch.
    pub total_slots: u32,
}

/// Deterministic default grouping key: platform/features/network/isolation
/// requirements plus adapter identity.
pub fn requirement_group_key(adapter_id: &BuildSystemId, step: &BuildStep) -> String {
    let systems: Vec<&str> = step
        .requirements
        .systems
        .iter()
        .map(|label| label.as_str())
        .collect();
    let features: Vec<&str> = step
        .requirements
        .features
        .iter()
        .map(|label| label.as_str())
        .collect();
    format!(
        "{}|{}|{}|{}|{}",
        adapter_id,
        systems.join(","),
        features.join(","),
        step.requirements.network.as_str(),
        step.requirements.isolation.as_str()
    )
}

/// Groups ordered ready steps into deterministic batches using `group_hook`.
///
/// Disabled batching produces one batch per step. Enabled batching fills a
/// batch in ready-step order up to the step and slot limits, starting a new
/// batch when the group changes or the limits would be exceeded. A single
/// step larger than `max_total_slots` is still emitted alone (never split).
pub fn batch_ready_steps<F>(
    graph: &BuildGraph,
    ready: &[StepId],
    policy: &BuildBatchingPolicy,
    group_hook: F,
) -> Result<Vec<BuildBatch>, BuildError>
where
    F: Fn(&BuildStep) -> String,
{
    policy.validate()?;
    let mut batches: Vec<BuildBatch> = Vec::new();
    if !policy.enabled {
        for id in ready {
            let step = graph.step(id).ok_or_else(|| {
                BuildError::GraphInvalid(format!("ready step `{id}` is missing from graph"))
            })?;
            batches.push(BuildBatch {
                group: group_hook(step),
                steps: vec![id.clone()],
                total_slots: step.requirements.slots,
            });
        }
        return Ok(batches);
    }
    let mut current: Option<BuildBatch> = None;
    for id in ready {
        let step = graph.step(id).ok_or_else(|| {
            BuildError::GraphInvalid(format!("ready step `{id}` is missing from graph"))
        })?;
        let group = group_hook(step);
        let slots = step.requirements.slots;
        let can_join = current.as_ref().is_some_and(|batch| {
            batch.group == group
                && (batch.steps.len() as u32) < policy.max_steps_per_batch
                && batch.total_slots.saturating_add(slots) <= policy.max_total_slots
        });
        if can_join {
            if let Some(batch) = &mut current {
                batch.steps.push(id.clone());
                batch.total_slots = batch.total_slots.saturating_add(slots);
            }
        } else {
            if let Some(batch) = current.take() {
                batches.push(batch);
            }
            current = Some(BuildBatch {
                group,
                steps: vec![id.clone()],
                total_slots: slots,
            });
        }
    }
    if let Some(batch) = current {
        batches.push(batch);
    }
    Ok(batches)
}

/// Computes a stable 64-bit balancing seed from length-prefixed parts.
pub fn stable_seed(parts: &[&str]) -> u64 {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(bytes)
}

/// Deterministic attempt candidate selection.
///
/// Filters to eligible/trusted candidates that were not already tried for
/// this step, preserves declared candidate priority order and uses a stable
/// hash of campaign/step/attempt ids for deterministic balancing/spread.
#[allow(clippy::too_many_arguments)]
pub fn select_attempt_candidate<'a>(
    campaign_id: &CampaignId,
    step_id: &StepId,
    attempt: u32,
    candidates: &'a [BuildCandidate],
    adapter_id: &BuildSystemId,
    step: &BuildStep,
    verification: VerificationMode,
    trust: &BuildTrustPolicy,
    excluded_candidate_ids: &BTreeSet<String>,
) -> Result<&'a BuildCandidate, BuildError> {
    let mut eligible: Vec<&BuildCandidate> = candidates
        .iter()
        .filter(|candidate| {
            candidate.supports_step(adapter_id, step, verification)
                && trust.authorize_builder(candidate, verification).is_ok()
                && !excluded_candidate_ids.contains(candidate.candidate_id.as_str())
        })
        .collect();
    if eligible.is_empty() {
        return Err(BuildError::NoEligibleBuilder(format!(
            "no eligible builder candidate for step `{step_id}` attempt {attempt}"
        )));
    }
    let count = eligible.len();
    let attempt_text = attempt.to_string();
    let offset = (stable_seed(&[
        campaign_id.as_str(),
        step_id.as_str(),
        attempt_text.as_str(),
    ]) % count as u64) as usize;
    eligible.rotate_left(offset);
    Ok(eligible[0])
}

/// Whether another retry attempt is allowed after `attempts_used` attempts.
///
/// `max_retries` is the number of retries after the initial attempt, so the
/// total allowed attempts are `1 + max_retries`.
pub fn retry_allowed(attempts_used: u32, max_retries: u32) -> bool {
    attempts_used <= max_retries
}

/// Returns the next retry attempt number for a step, or `None` when the retry
/// budget is exhausted or the step is not retrying.
pub fn next_retry_attempt(
    state: &BuildCampaignState,
    step_id: &StepId,
    limits: &BuildPlanLimits,
) -> Result<Option<u32>, BuildError> {
    limits.validate()?;
    let step = state.steps.get(step_id).ok_or_else(|| {
        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
    })?;
    if step.status != BuildStepStatus::Retrying {
        return Ok(None);
    }
    let failed_executions = step
        .attempts
        .iter()
        .filter(|attempt| {
            matches!(
                attempt.status,
                crate::build::state::BuildAttemptStatus::Failed
                    | crate::build::state::BuildAttemptStatus::TimedOut
            )
        })
        .count() as u32;
    if retry_allowed(failed_executions, limits.max_retries) {
        Ok(Some(step.attempt.saturating_add(1)))
    } else {
        Ok(None)
    }
}

/// Active lease ledger records in ledger order.
pub fn active_leases(state: &BuildCampaignState) -> Vec<&BuildLeaseRecord> {
    state
        .leases
        .iter()
        .filter(|record| record.status.is_active())
        .collect()
}

/// Returns active lease ids whose expiry (plus bounded skew) has passed.
pub fn lease_expiry_candidates(
    state: &BuildCampaignState,
    now: Timestamp,
    skew_secs: i64,
) -> Vec<crate::build::descriptor::LeaseId> {
    let skew = chrono::Duration::seconds(skew_secs.max(0));
    state
        .leases
        .iter()
        .filter(|record| record.status.is_active() && now > record.expires_at + skew)
        .map(|record| record.lease_id.clone())
        .collect()
}

/// Expires timed-out leases in state, moving affected steps to Retrying.
pub fn expire_active_leases(
    state: &mut BuildCampaignState,
    now: Timestamp,
    skew_secs: i64,
) -> Result<Vec<crate::build::descriptor::LeaseId>, BuildError> {
    state.expire_leases(now, skew_secs)
}

/// Cancels the campaign and returns the previously non-terminal steps that
/// were cancelled.
pub fn cancel_campaign_state(
    state: &mut BuildCampaignState,
    detail: Option<String>,
    at: Timestamp,
) -> Result<(BuildEventOutcome, Vec<StepId>), BuildError> {
    let affected: Vec<StepId> = state
        .steps
        .values()
        .filter(|step| !step.status.is_terminal())
        .map(|step| step.step_id.clone())
        .collect();
    let outcome = state.apply_event(BuildStateEvent::CampaignCancelled { detail, at })?;
    Ok((outcome, affected))
}

/// Pure check that a result's authority/fencing tuple matches the active
/// lease identity for a step.
pub fn validate_result_against_active_lease(
    state: &BuildCampaignState,
    step_id: &StepId,
    authority_id: &crate::build::descriptor::AuthorityId,
    authority_epoch: u64,
    authority_sequence: u64,
    fencing_token: u64,
) -> Result<(), BuildError> {
    let step = state.steps.get(step_id).ok_or_else(|| {
        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
    })?;
    let active = step.active_lease.as_ref().ok_or_else(|| {
        BuildError::LeaseConflict(format!("step `{step_id}` has no active lease"))
    })?;
    check_result_fencing(
        authority_id,
        authority_epoch,
        authority_sequence,
        fencing_token,
        active,
    )
}

/// Generates deterministic usage delta for a cached step skip.
pub fn cache_skip_usage(output_count: u32) -> BuildUsage {
    BuildUsage {
        outputs_count: output_count,
        cache_hits: 1,
        ..BuildUsage::default()
    }
}

/// Returns the identity tuple of a step's active lease, when any.
pub fn active_lease_identity<'a>(
    state: &'a BuildCampaignState,
    step_id: &StepId,
) -> Option<&'a BuildLeaseIdentity> {
    state
        .steps
        .get(step_id)
        .and_then(|step| step.active_lease.as_ref())
}

/// Builds a canonical cache-provenance digest map keyed by output name for
/// deterministic tests/status views.
pub fn cached_digest_map(
    presence: &[CachedOutputPresence],
) -> BTreeMap<&str, Option<&CanonicalDigest>> {
    presence
        .iter()
        .map(|entry| (entry.output.as_str(), entry.canonical_digest.as_ref()))
        .collect()
}

/// Helper returning the content hash of an artifact ref (test/status).
pub fn artifact_content_hash(
    artifact: &crate::build::model::ArtifactRef,
) -> &crate::artifact::ArtifactHash {
    &artifact.content_hash
}

#[cfg(test)]
mod tests {
    fn test_node_id(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    use super::*;
    use crate::build::descriptor::{
        ActionKind, AuthorityId, BuildRequirements, CandidateId, FeatureLabel, IsolationPolicy,
        LeaseId, NetworkPolicy, PlatformLabel, RebuildVerifiability,
    };
    use crate::build::model::{
        ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef, BuildOutputSpec,
        OutputRef, SourcePin,
    };
    use crate::build::plan::{BuildBatchingPolicy, BuildPlan, BuildPlanLimits, BuildTrustPolicy};
    use crate::identity::NodeId;
    use crate::time::from_unix_secs;

    fn adapter() -> BuildSystemId {
        BuildSystemId::parse("test").unwrap()
    }

    fn step(id: &str, deps: &[&str]) -> BuildStep {
        let inputs = deps
            .iter()
            .map(|dep| crate::build::model::BuildInput::StepOutput {
                step_id: StepId::parse(dep).unwrap(),
                output: OutputName::parse("out").unwrap(),
            })
            .collect();
        BuildStep {
            id: StepId::parse(id).unwrap(),
            action: ActionEnvelope::new(
                adapter(),
                ActionKind::parse("test.action").unwrap(),
                1,
                id.as_bytes().to_vec(),
            )
            .unwrap(),
            inputs,
            depends_on: deps.iter().map(|dep| StepId::parse(dep).unwrap()).collect(),
            outputs: vec![BuildOutputSpec {
                name: OutputName::parse("out").unwrap(),
                expected_identity: None,
                verification_hints: BTreeMap::new(),
            }],
            requirements: BuildRequirements::default(),
            metadata: BTreeMap::new(),
        }
    }

    fn graph() -> BuildGraph {
        let leaf_a = step("leaf-a", &[]);
        let leaf_b = step("leaf-b", &[]);
        let parent = step("parent", &["leaf-a", "leaf-b"]);
        BuildGraph::new(
            SourcePin::pinned("rev", None, None).unwrap(),
            adapter(),
            "1",
            1,
            vec![parent, leaf_b, leaf_a],
            vec![OutputRef {
                step_id: StepId::parse("parent").unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            BTreeMap::new(),
            None,
        )
        .unwrap()
    }

    fn plan_for(graph: &BuildGraph) -> BuildPlan {
        BuildPlan::new(
            graph.source.clone(),
            adapter(),
            "1",
            1,
            graph.digest.clone(),
            graph.targets.clone(),
            VerificationMode::TrustedBuilder,
            Vec::new(),
            Vec::new(),
            BuildTrustPolicy::default(),
            BuildAuthorityPolicy {
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                scope: Vec::new(),
                tenant: None,
                trust_domain: None,
            },
            BuildPlanLimits::default(),
            BTreeMap::new(),
        )
        .unwrap()
    }

    fn campaign() -> BuildCampaignState {
        let graph = graph();
        let plan = plan_for(&graph);
        let mut state = BuildCampaignState::from_plan(
            CampaignId::parse("campaign-1").unwrap(),
            &plan,
            &graph,
            1,
            from_unix_secs(1_700_000_000),
        )
        .unwrap();
        state
            .apply_event(BuildStateEvent::CampaignStarted {
                at: from_unix_secs(1_700_000_001),
            })
            .unwrap();
        state
    }

    fn mark_done(state: &mut BuildCampaignState, id: &str) {
        let id = StepId::parse(id).unwrap();
        let at = from_unix_secs(1_700_000_002);
        state
            .apply_event(BuildStateEvent::StepReady {
                step_id: id.clone(),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::StepSkippedCached {
                step_id: id,
                outputs: Vec::new(),
                verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
                detail: None,
                at,
            })
            .unwrap();
    }

    #[test]
    fn ready_blocked_and_deterministic_order_come_from_the_dag() {
        let graph = graph();
        let mut state = campaign();
        // Deterministic topological order sorts ready nodes lexicographically.
        let ready = ready_steps(&graph, &state).unwrap();
        let ids: Vec<&str> = ready.iter().map(StepId::as_str).collect();
        assert_eq!(ids, vec!["leaf-a", "leaf-b"]);
        assert!(blocked_steps(&graph, &state).unwrap().is_empty());

        mark_done(&mut state, "leaf-a");
        let ready = ready_steps(&graph, &state).unwrap();
        assert_eq!(
            ready.iter().map(StepId::as_str).collect::<Vec<_>>(),
            vec!["leaf-b"]
        );
        mark_done(&mut state, "leaf-b");
        let ready = ready_steps(&graph, &state).unwrap();
        assert_eq!(
            ready.iter().map(StepId::as_str).collect::<Vec<_>>(),
            vec!["parent"]
        );

        // Failure blocks the dependent; blocked_steps finds it.
        let mut failed_state = campaign();
        mark_done(&mut failed_state, "leaf-a");
        let at = from_unix_secs(1_700_000_003);
        failed_state
            .apply_event(BuildStateEvent::StepFailed {
                step_id: StepId::parse("leaf-b").unwrap(),
                failure: crate::build::error::BuildFailure::from_error(
                    &BuildError::VerificationFailed("bad".into()),
                ),
                at,
            })
            .unwrap();
        assert_eq!(
            blocked_steps(&graph, &failed_state).unwrap(),
            vec![StepId::parse("parent").unwrap()]
        );
        assert!(ready_steps(&graph, &failed_state).unwrap().is_empty());
        let parent = graph.step(&StepId::parse("parent").unwrap()).unwrap();
        assert!(matches!(
            dependency_state(parent, &failed_state),
            DependencyState::Blocked(_)
        ));
    }

    #[test]
    fn batching_hook_groups_ready_steps_deterministically_and_honors_limits() {
        let graph = graph();
        let ready = vec![
            StepId::parse("leaf-a").unwrap(),
            StepId::parse("leaf-b").unwrap(),
        ];
        let disabled = BuildBatchingPolicy::default();
        let batches = batch_ready_steps(&graph, &ready, &disabled, |step| {
            requirement_group_key(&adapter(), step)
        })
        .unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].steps.len(), 1);

        let enabled = BuildBatchingPolicy {
            enabled: true,
            max_steps_per_batch: 4,
            max_total_slots: 8,
        };
        let batches = batch_ready_steps(&graph, &ready, &enabled, |step| {
            requirement_group_key(&adapter(), step)
        })
        .unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].steps, ready);
        assert_eq!(batches[0].total_slots, 2);

        let custom =
            batch_ready_steps(&graph, &ready, &enabled, |step| step.id.to_string()).unwrap();
        assert_eq!(custom.len(), 2, "custom grouping hook splits by step id");

        let one_slot = BuildBatchingPolicy {
            enabled: true,
            max_steps_per_batch: 4,
            max_total_slots: 1,
        };
        let batches = batch_ready_steps(&graph, &ready, &one_slot, |_| "g".into()).unwrap();
        assert_eq!(batches.len(), 2);
        let mut two_slots = graph.clone();
        for step in &mut two_slots.steps {
            step.requirements.slots = 2;
            if step.id.as_str() == "parent" {
                step.requirements.slots = 1;
            }
        }
        // Single-step batches can exceed max_total_slots without splitting.
        let batches =
            batch_ready_steps(&two_slots, &ready[..1], &one_slot, |_| "g".into()).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].total_slots, 2);
    }

    fn candidate(id: &str, node: u8, local: bool) -> BuildCandidate {
        BuildCandidate {
            candidate_id: CandidateId::parse(id).unwrap(),
            node_id: Some(test_node_id(node)),
            local,
            kind: Some("pool_host".into()),
            selector: None,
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

    #[test]
    fn attempt_selection_is_deterministic_trusted_and_skips_excluded_candidates() {
        let step = step("leaf-a", &[]);
        let candidates = vec![
            candidate("builder-a", 1, false),
            candidate("builder-b", 2, false),
            candidate("local", 0, true),
        ];
        let campaign_id = CampaignId::parse("campaign-1").unwrap();
        let step_id = StepId::parse("leaf-a").unwrap();
        let empty = BTreeSet::new();
        // Remote candidates untrusted for trusted-builder; local default trusted.
        let trust = BuildTrustPolicy::default();
        let selected = select_attempt_candidate(
            &campaign_id,
            &step_id,
            1,
            &candidates,
            &adapter(),
            &step,
            VerificationMode::TrustedBuilder,
            &trust,
            &empty,
        )
        .unwrap();
        assert_eq!(selected.candidate_id.as_str(), "local");

        let mut trust = trust;
        trust.trusted_builder_node_ids = vec![test_node_id(1), test_node_id(2)];
        let first = select_attempt_candidate(
            &campaign_id,
            &step_id,
            1,
            &candidates,
            &adapter(),
            &step,
            VerificationMode::TrustedBuilder,
            &trust,
            &empty,
        )
        .unwrap();
        let first_id = first.candidate_id.clone();
        let repeat = select_attempt_candidate(
            &campaign_id,
            &step_id,
            1,
            &candidates,
            &adapter(),
            &step,
            VerificationMode::TrustedBuilder,
            &trust,
            &empty,
        )
        .unwrap();
        assert_eq!(repeat.candidate_id, first_id);

        let mut excluded = BTreeSet::new();
        excluded.insert(first_id.to_string());
        let second = select_attempt_candidate(
            &campaign_id,
            &step_id,
            2,
            &candidates,
            &adapter(),
            &step,
            VerificationMode::TrustedBuilder,
            &trust,
            &excluded,
        )
        .unwrap();
        assert_ne!(second.candidate_id, first_id);
        // Unsupported feature yields no eligible builder typed error.
        let mut kvm = step.clone();
        kvm.requirements.features = vec![FeatureLabel::parse("gpu").unwrap()];
        assert!(matches!(
            select_attempt_candidate(
                &campaign_id,
                &step_id,
                1,
                &candidates,
                &adapter(),
                &kvm,
                VerificationMode::TrustedBuilder,
                &trust,
                &empty,
            ),
            Err(BuildError::NoEligibleBuilder(_))
        ));
        // Stable seed changes with inputs.
        assert_ne!(stable_seed(&["a", "b"]), stable_seed(&["b", "a"]));
    }

    #[test]
    fn retry_budget_and_expiry_cancellation_primitives() {
        let mut state = campaign();
        let step_id = StepId::parse("leaf-a").unwrap();
        let limits = BuildPlanLimits {
            max_retries: 1,
            ..BuildPlanLimits::default()
        };
        assert!(retry_allowed(0, 0));
        assert!(!retry_allowed(1, 0));
        assert!(retry_allowed(1, 1));
        assert!(!retry_allowed(2, 1));
        let at = from_unix_secs(1_700_000_010);
        state
            .apply_event(BuildStateEvent::StepReady {
                step_id: step_id.clone(),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: step_id.clone(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                expires_at: at + chrono::Duration::seconds(30),
                at,
            })
            .unwrap();
        let active = active_leases(&state);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].lease_id.as_str(), "lease-1");
        assert!(lease_expiry_candidates(&state, at + chrono::Duration::seconds(90), 60).is_empty());
        assert_eq!(
            lease_expiry_candidates(&state, at + chrono::Duration::seconds(91), 60).len(),
            1
        );
        let expired =
            expire_active_leases(&mut state, at + chrono::Duration::seconds(95), 60).unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(state.steps[&step_id].status, BuildStepStatus::Retrying);
        assert_eq!(
            next_retry_attempt(&state, &step_id, &limits).unwrap(),
            Some(2)
        );
        let none_limits = BuildPlanLimits {
            max_retries: 0,
            ..BuildPlanLimits::default()
        };
        assert_eq!(
            next_retry_attempt(&state, &step_id, &none_limits).unwrap(),
            None
        );

        // Result fencing check against active lease.
        state
            .apply_event(BuildStateEvent::StepReady {
                step_id: step_id.clone(),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: step_id.clone(),
                lease_id: LeaseId::parse("lease-2").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 2,
                fencing_token: 2,
                expires_at: at + chrono::Duration::seconds(30),
                at,
            })
            .unwrap();
        let authority = AuthorityId::parse("authority-1").unwrap();
        validate_result_against_active_lease(&state, &step_id, &authority, 1, 2, 2).unwrap();
        assert!(matches!(
            validate_result_against_active_lease(&state, &step_id, &authority, 1, 2, 1),
            Err(BuildError::StaleFencing(_))
        ));
        let identity = active_lease_identity(&state, &step_id).unwrap().clone();
        assert_eq!(identity.fencing_token, 2);
        let (outcome, affected) =
            cancel_campaign_state(&mut state, Some("operator".into()), at).unwrap();
        assert_eq!(outcome, BuildEventOutcome::Applied);
        assert!(!affected.is_empty());
        assert_eq!(
            state.phase,
            crate::build::state::BuildCampaignPhase::Cancelled
        );
        assert!(active_leases(&state).is_empty());
    }

    #[test]
    fn cache_decisions_enforce_modes_and_identities() {
        let mut step = step("leaf", &[]);
        let digest = CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
        let artifact = ArtifactRef {
            content_hash: crate::artifact::ArtifactHash::of_bytes(b"out"),
            size_bytes: 3,
            artifact_id: Some("a".into()),
            native_locator: None,
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        };
        let trusted = CachedOutputPresence {
            output: OutputName::parse("out").unwrap(),
            present: true,
            canonical_digest: Some(digest.clone()),
            reference: Some(BuildContentRef::Artifact(artifact.clone())),
            trusted: true,
            verification: Some(VerificationRecord::verified(
                VerificationMode::TrustedBuilder,
            )),
        };
        let trusted_presence = vec![trusted.clone()];
        assert!(matches!(
            evaluate_cached_outputs(&step, &trusted_presence, VerificationMode::TrustedBuilder)
                .unwrap(),
            CacheDecision::UseCached(_)
        ));
        // Untrusted cache is rebuilt, never trusted.
        let mut untrusted = trusted.clone();
        untrusted.trusted = false;
        assert!(matches!(
            evaluate_cached_outputs(
                &step,
                &[untrusted.clone()],
                VerificationMode::TrustedBuilder
            )
            .unwrap(),
            CacheDecision::Rebuild(_)
        ));
        // Missing output rebuilds.
        let mut missing = trusted.clone();
        missing.present = false;
        assert!(matches!(
            evaluate_cached_outputs(&step, &[missing], VerificationMode::TrustedBuilder).unwrap(),
            CacheDecision::Rebuild(_)
        ));
        // ContentAddressed requires expected identity on the step.
        assert!(matches!(
            evaluate_cached_outputs(
                &step,
                &[untrusted.clone()],
                VerificationMode::ContentAddressed
            ),
            Err(BuildError::VerificationUnsupported(_))
        ));
        step.outputs[0].expected_identity = Some(digest.clone());
        step.requirements.rebuild_verifiability = RebuildVerifiability::ContentAddressed;
        assert!(matches!(
            evaluate_cached_outputs(
                &step,
                &[untrusted.clone()],
                VerificationMode::ContentAddressed
            )
            .unwrap(),
            CacheDecision::UseCached(_)
        ));
        let mut wrong = untrusted.clone();
        wrong.canonical_digest = Some(CanonicalDigest::sha256_hex(&"b".repeat(64)).unwrap());
        assert!(matches!(
            evaluate_cached_outputs(&step, &[wrong], VerificationMode::ContentAddressed),
            Err(BuildError::OutputMismatch(_))
        ));
        // RebuildVerify requires explicit marker and cached verification.
        step.requirements.rebuild_verifiability = RebuildVerifiability::NotSupported;
        assert!(matches!(
            evaluate_cached_outputs(
                &step,
                std::slice::from_ref(&trusted),
                VerificationMode::RebuildVerify
            ),
            Err(BuildError::VerificationUnsupported(_))
        ));
        step.requirements.rebuild_verifiability = RebuildVerifiability::Comparable;
        assert!(
            matches!(
                evaluate_cached_outputs(
                    &step,
                    std::slice::from_ref(&trusted),
                    VerificationMode::RebuildVerify
                )
                .unwrap(),
                CacheDecision::Rebuild(_)
            ),
            "trusted-builder cache lacks rebuild-verify provenance"
        );
        let mut verified = trusted;
        verified.verification = Some(VerificationRecord::verified(
            VerificationMode::RebuildVerify,
        ));
        assert!(matches!(
            evaluate_cached_outputs(&step, &[verified], VerificationMode::RebuildVerify).unwrap(),
            CacheDecision::UseCached(_)
        ));
        assert_eq!(cached_digest_map(&trusted_presence).len(), 1);
        let _ = cache_skip_usage(1);
        let _ = artifact_content_hash(&artifact);
    }
}
