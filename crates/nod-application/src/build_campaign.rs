//! Distributed build campaign coordinator: deterministic scheduling over D1
//! plan/state primitives, signed lease dispatch/fencing, retries/fallback,
//! cancellation, verification, artifacts/GC roots, crash resume and
//! pull-claim handling.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;

use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::build::descriptor::{
    AuthorityId, CampaignId, LeaseId, RebuildVerifiability, StepId, VerificationMode,
};
use nod_domain::build::error::{BuildError, BuildFailure};
use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildStepResultAck,
};
use nod_domain::build::model::{
    BuildContentRef, BuildInput, BuildOutputEvidence, BuildPlanHash, BuildProvenance,
    BuildStepResult, BuildStepResultStatus, BuildUsage, CanonicalDigest, GraphDigest,
    VerificationRecord,
};
use nod_domain::build::plan::{BuildCandidate, BuildPlan};
use nod_domain::build::scheduler::{
    batch_ready_steps, blocked_steps, evaluate_cached_outputs, next_retry_attempt, ready_steps,
    requirement_group_key, stable_seed, CacheDecision,
};
use nod_domain::build::state::{
    BuildCampaignPhase, BuildCampaignState, BuildEventOutcome, BuildLeaseRecordStatus,
    BuildStateEvent, BuildStepStatus, RebuildVerifyPhase,
};
use nod_domain::build::verify::{
    compare_rebuild_digests, digests_from_evidence, require_verified_record, CanonicalOutputDigest,
};
use nod_domain::build::BuildConfig;
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{
    build_action, BuildAdapterRegistryPort, BuildCampaignLockGuard, BuildCampaignLockPort,
    BuildCampaignStatePort, BuildContentTransferPort, BuildEventSinkPort, BuildLifecycleEvent,
    BuildPolicyContext, BuildPolicyDecision, BuildPolicyPort, BuildProtocolHandlerPort,
    BuildTransportPort, BuildUsagePort, BuildUsageRecord, BuildVerificationRequest,
};
use nod_domain::time::{now, Timestamp};
use nod_domain::trust::{ReplayGuard, DEFAULT_REPLAY_CAPACITY, MAX_CLOCK_SKEW_SECS};

use crate::build_worker::{deterministic_lease_id, deterministic_nonce, BuildNodeBinding};

/// Maximum scheduler ticks for the synchronous run loop.
pub const MAX_CAMPAIGN_TICKS: usize = 100_000;
const RESULT_ACK_TTL_SECS: i64 = 300;

/// Construction inputs for [`BuildCampaignCoordinator`].
pub struct BuildCampaignCoordinatorConfig {
    /// Coordinator node identity/signing key.
    pub keypair: Arc<NodeKeypair>,
    /// Coordinator node `[build]` defaults.
    pub config: BuildConfig,
    /// Expected tenant/trust-domain binding.
    pub binding: BuildNodeBinding,
    /// Shared campaign state store.
    pub state_store: Arc<dyn BuildCampaignStatePort>,
    /// Optional per-campaign lock adapter.
    pub lock: Option<Arc<dyn BuildCampaignLockPort>>,
    /// Artifact transfer/presence/GC-root adapter.
    pub artifacts: Arc<dyn BuildContentTransferPort>,
    /// Signed message transport adapter.
    pub transport: Arc<dyn BuildTransportPort>,
    /// Adapter registry (descriptor/verifier lookup).
    pub registry: Arc<dyn BuildAdapterRegistryPort>,
    /// Optional policy hook.
    pub policy: Option<Arc<dyn BuildPolicyPort>>,
    /// Optional lifecycle event sink.
    pub events: Option<Arc<dyn BuildEventSinkPort>>,
    /// Optional usage/metering sink.
    pub usage: Option<Arc<dyn BuildUsagePort>>,
    /// Optional audit store.
    pub audit: Option<Arc<dyn AuditStorePort>>,
}

/// One loaded campaign runtime (deterministic plan + graph).
#[derive(Clone)]
struct CampaignRuntime {
    plan: BuildPlan,
    graph: nod_domain::build::BuildGraph,
}

/// Result of applying one step result (ack + events already emitted).
pub struct AppliedBuildResult {
    /// Signed acknowledgement to send to the builder.
    pub ack: BuildStepResultAck,
    /// Whether the result was an idempotent duplicate.
    pub duplicate: bool,
}

/// Internal verification outcome for a succeeded step result.
enum StepVerification {
    /// Standard trusted-builder/content-addressed verification passed.
    Verified(VerificationRecord),
    /// First rebuild-verify result accepted provisionally.
    RebuildPending {
        outputs: Vec<BuildOutputEvidence>,
        digests: Vec<CanonicalOutputDigest>,
    },
    /// Independent second rebuild matched; final outputs are from the first
    /// attempt and verification is complete.
    RebuildMatched {
        outputs: Vec<BuildOutputEvidence>,
        verification: VerificationRecord,
    },
}

/// Campaign coordinator runtime.
pub struct BuildCampaignCoordinator {
    coordinator_node_id: NodeId,
    keypair: Arc<NodeKeypair>,
    config: BuildConfig,
    binding: BuildNodeBinding,
    state_store: Arc<dyn BuildCampaignStatePort>,
    lock: Option<Arc<dyn BuildCampaignLockPort>>,
    artifacts: Arc<dyn BuildContentTransferPort>,
    transport: Arc<dyn BuildTransportPort>,
    registry: Arc<dyn BuildAdapterRegistryPort>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    events: Option<Arc<dyn BuildEventSinkPort>>,
    usage: Option<Arc<dyn BuildUsagePort>>,
    audit: Option<Arc<dyn AuditStorePort>>,
    mutation: tokio::sync::Mutex<()>,
    runtimes: tokio::sync::Mutex<BTreeMap<CampaignId, CampaignRuntime>>,
    replay: std::sync::Mutex<ReplayGuard>,
}

impl BuildCampaignCoordinator {
    /// Creates a coordinator runtime.
    pub fn new(input: BuildCampaignCoordinatorConfig) -> Self {
        Self {
            coordinator_node_id: input.keypair.node_id(),
            keypair: input.keypair,
            config: input.config,
            binding: input.binding,
            state_store: input.state_store,
            lock: input.lock,
            artifacts: input.artifacts,
            transport: input.transport,
            registry: input.registry,
            policy: input.policy,
            events: input.events,
            usage: input.usage,
            audit: input.audit,
            mutation: tokio::sync::Mutex::new(()),
            runtimes: tokio::sync::Mutex::new(BTreeMap::new()),
            replay: std::sync::Mutex::new(ReplayGuard::new(DEFAULT_REPLAY_CAPACITY)),
        }
    }

    /// Coordinator node identity.
    pub fn coordinator_node_id(&self) -> NodeId {
        self.coordinator_node_id
    }

    async fn lock_campaign(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<Box<dyn BuildCampaignLockGuard>>, NodError> {
        match &self.lock {
            Some(lock) => Ok(Some(lock.lock_campaign(campaign_id).await?)),
            None => Ok(None),
        }
    }

    fn campaign_id_for(
        &self,
        campaign_id: Option<&CampaignId>,
        plan: &BuildPlan,
    ) -> Result<CampaignId, NodError> {
        let _ = self;
        campaign_id_for(plan, campaign_id)
    }

    /// Verifies, creates or resumes a campaign document under its lock.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_campaign(
        &self,
        campaign_id: Option<&CampaignId>,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        resume: bool,
        now: Timestamp,
    ) -> Result<BuildCampaignState, NodError> {
        let _mutation = self.mutation.lock().await;
        plan.verify_against_graph(graph)?;
        if plan.verification == VerificationMode::RebuildVerify {
            self.validate_independent_rebuild_candidates(plan, graph)?;
        }
        let descriptor = self.registry.descriptor(&plan.adapter_id)?;
        plan.validate_against_descriptor(&descriptor, graph)?;
        if self.binding.tenant != plan.authority.tenant
            || self.binding.trust_domain != plan.authority.trust_domain
        {
            return Err(NodError::build(BuildError::LeaseConflict(
                "plan authority tenant/trust-domain binding does not match coordinator node binding"
                    .into(),
            )));
        }
        let campaign_id = self.campaign_id_for(campaign_id, plan)?;
        self.authorize(
            build_action::PLAN,
            plan,
            Some(&campaign_id),
            None,
            Some(format!("node:{}", self.coordinator_node_id.to_hex())),
            now,
        )
        .await?;
        let _guard = self.lock_campaign(&campaign_id).await?;
        let graph_ref = self.artifacts.put_graph(graph).await?;
        let _ = graph_ref;
        let existing = self.state_store.load(&campaign_id).await?;
        let mut state = if let Some(mut state) = existing {
            state.verify_resume(plan, graph)?;
            if resume {
                if state.phase.is_terminal() {
                    return Err(NodError::build(BuildError::ResumeMismatch(
                        "cannot resume a terminal campaign".into(),
                    )));
                }
                state.resume(plan, graph, now)?;
                self.state_store.save(&state).await?;
                self.emit(BuildLifecycleEvent::CampaignResumed {
                    campaign_id: campaign_id.clone(),
                    plan_hash: plan.plan_hash.clone(),
                    resume_count: state.resume.resume_count,
                    at: now,
                });
                self.audit(
                    now,
                    "resumed",
                    plan,
                    Some(&state),
                    &format!(
                        "campaign={campaign_id} resume_count={}",
                        state.resume.resume_count
                    ),
                )
                .await;
                state
            } else {
                state
            }
        } else {
            if resume {
                return Err(NodError::build(BuildError::ResumeMismatch(format!(
                    "no persisted campaign state for `{campaign_id}` to resume"
                ))));
            }
            // Automatic retention cleanup runs only for newly created
            // campaigns; a cleanup failure never blocks campaign start.
            match self
                .prune_expired_campaigns_except(now, Some(&campaign_id))
                .await
            {
                Ok(0) => {}
                Ok(pruned) => {
                    tracing::info!(pruned, "pruned expired build campaign states");
                }
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "build campaign retention pruning failed; starting campaign anyway"
                    );
                }
            }
            let state = BuildCampaignState::from_plan(campaign_id.clone(), plan, graph, 1, now)?;
            self.state_store.save(&state).await?;
            self.emit(BuildLifecycleEvent::CampaignPlanned {
                campaign_id: campaign_id.clone(),
                plan_hash: plan.plan_hash.clone(),
                graph_digest: graph.digest.clone(),
                at: now,
            });
            self.audit(
                now,
                "planned",
                plan,
                Some(&state),
                &format!("campaign={campaign_id}"),
            )
            .await;
            state
        };
        self.runtimes.lock().await.insert(
            campaign_id,
            CampaignRuntime {
                plan: plan.clone(),
                graph: graph.clone(),
            },
        );
        state.updated_at = Some(now);
        self.state_store.save(&state).await?;
        Ok(state)
    }

    /// Rebuild-verify needs explicit rebuild-comparability metadata and at
    /// least two distinct eligible builders per step (first + independent
    /// second). Missing metadata/second builder is a typed verification
    /// failure and never falls back to an unverified single-builder build.
    fn validate_independent_rebuild_candidates(
        &self,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
    ) -> Result<(), NodError> {
        for step in &graph.steps {
            if !matches!(
                step.requirements.rebuild_verifiability,
                RebuildVerifiability::Comparable | RebuildVerifiability::ContentAddressed
            ) {
                return Err(NodError::build(BuildError::VerificationFailed(format!(
                    "rebuild-verify requires explicit rebuild-verifiability metadata for step `{}`",
                    step.id
                ))));
            }
            let mut builders = BTreeSet::new();
            for candidate in &plan.candidates {
                if !candidate.supports_step(&plan.adapter_id, step, plan.verification) {
                    continue;
                }
                if plan
                    .trust
                    .authorize_builder(candidate, plan.verification)
                    .is_err()
                {
                    continue;
                }
                if let Some(node_id) = candidate
                    .node_id
                    .or_else(|| candidate.local.then_some(self.coordinator_node_id))
                {
                    builders.insert(node_id);
                }
            }
            if builders.len() < 2 {
                return Err(NodError::build(BuildError::VerificationFailed(format!(
                    "rebuild-verify requires an independent second eligible builder for step `{}`; found {} distinct builder(s)",
                    step.id,
                    builders.len()
                ))));
            }
        }
        Ok(())
    }

    /// Authorizes one coordinator build action through the optional policy
    /// hook, binding plan hash and scope.
    async fn authorize(
        &self,
        action: &str,
        plan: &BuildPlan,
        campaign_id: Option<&CampaignId>,
        builder_node_id: Option<NodeId>,
        actor: Option<String>,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        let context = BuildPolicyContext {
            action: action.to_string(),
            campaign_id: campaign_id.cloned(),
            plan_hash: Some(plan.plan_hash.clone()),
            adapter_id: Some(plan.adapter_id.clone()),
            verification: Some(plan.verification),
            authority: Some(plan.authority.clone()),
            builder_node_id,
            actor,
        };
        context.validate()?;
        match policy.authorize(&context).await? {
            BuildPolicyDecision::Allow => Ok(()),
            BuildPolicyDecision::RequireApproval => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: action.to_string(),
                    detail: "approval required".into(),
                    at: now,
                });
                Err(NodError::build(BuildError::ApprovalRequired(format!(
                    "build policy requires an approval bound to plan hash {}",
                    plan.plan_hash
                ))))
            }
            BuildPolicyDecision::Deny { detail } => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: action.to_string(),
                    detail: detail.clone(),
                    at: now,
                });
                self.audit(
                    now,
                    "policy_denied",
                    plan,
                    None,
                    &format!("action={action} detail={detail}"),
                )
                .await;
                Err(NodError::build(BuildError::PolicyDenied(detail)))
            }
        }
    }

    /// Advances a campaign by one scheduling/result tick.
    pub async fn tick_campaign(
        &self,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        now: Timestamp,
    ) -> Result<BuildCampaignState, NodError> {
        let _mutation = self.mutation.lock().await;
        let _guard = self.lock_campaign(campaign_id).await?;
        self.runtimes.lock().await.insert(
            campaign_id.clone(),
            CampaignRuntime {
                plan: plan.clone(),
                graph: graph.clone(),
            },
        );
        let mut state = self.state_store.load(campaign_id).await?.ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(format!(
                "campaign `{campaign_id}` is not persisted"
            )))
        })?;
        state.verify_resume(plan, graph)?;
        if state.phase.is_terminal() {
            return Ok(state);
        }
        if state.phase == BuildCampaignPhase::Planned {
            state.apply_event(BuildStateEvent::CampaignStarted { at: now })?;
            self.emit(BuildLifecycleEvent::CampaignStarted {
                campaign_id: campaign_id.clone(),
                plan_hash: plan.plan_hash.clone(),
                at: now,
            });
            self.audit(now, "started", plan, Some(&state), "campaign started")
                .await;
        }
        if state.phase == BuildCampaignPhase::Paused {
            self.state_store.save(&state).await?;
            return Ok(state);
        }

        // Expire stale leases and emit events.
        let active_before: Vec<(LeaseId, Vec<StepId>, u64, Timestamp)> = state
            .leases
            .iter()
            .filter(|record| record.status.is_active())
            .map(|record| {
                (
                    record.lease_id.clone(),
                    record.step_ids.clone(),
                    record.fencing_token,
                    record.expires_at,
                )
            })
            .collect();
        let expired = state.expire_leases(now, MAX_CLOCK_SKEW_SECS)?;
        for lease_id in &expired {
            if let Some((_, steps, token, _)) =
                active_before.iter().find(|(id, _, _, _)| id == lease_id)
            {
                self.emit(BuildLifecycleEvent::LeaseExpired {
                    campaign_id: campaign_id.clone(),
                    lease_id: lease_id.clone(),
                    fencing_token: *token,
                    at: now,
                });
                self.audit(
                    now,
                    "lease_expired",
                    plan,
                    Some(&state),
                    &format!("lease={lease_id} steps={}", steps.len()),
                )
                .await;
            }
        }

        // Retry scheduling / exhaustion and blocked dependents.
        let retrying: Vec<StepId> = state
            .steps
            .iter()
            .filter(|(_, step)| step.status == BuildStepStatus::Retrying)
            .map(|(id, _)| id.clone())
            .collect();
        for step_id in retrying {
            match next_retry_attempt(&state, &step_id, &plan.limits)? {
                Some(_) => {
                    let failure = state.steps[&step_id].failure.clone().unwrap_or_else(|| {
                        BuildFailure::from_error(&BuildError::Timeout("retry".into()))
                    });
                    state.apply_event(BuildStateEvent::StepReady {
                        step_id: step_id.clone(),
                        at: now,
                    })?;
                    let next_attempt = state.steps[&step_id].attempt.saturating_add(1);
                    self.emit(BuildLifecycleEvent::StepRetried {
                        campaign_id: campaign_id.clone(),
                        step_id,
                        attempt: next_attempt,
                        failure,
                        at: now,
                    });
                }
                None => {
                    let failure = state.steps[&step_id].failure.clone().unwrap_or_else(|| {
                        BuildFailure::from_error(&BuildError::Timeout(
                            "retry budget exhausted".into(),
                        ))
                    });
                    state.apply_event(BuildStateEvent::StepFailed {
                        step_id: step_id.clone(),
                        failure: failure.clone(),
                        at: now,
                    })?;
                    self.emit(BuildLifecycleEvent::StepFailed {
                        campaign_id: campaign_id.clone(),
                        step_id: step_id.clone(),
                        failure,
                        at: now,
                    });
                }
            }
        }
        for step_id in blocked_steps(graph, &state)? {
            state.apply_event(BuildStateEvent::StepBlocked {
                step_id: step_id.clone(),
                detail: Some("upstream failed or cancelled".into()),
                at: now,
            })?;
        }

        // Cache/presence check and dispatch ready steps.
        let ready = ready_steps(graph, &state)?;
        let mut dispatch_ready = Vec::new();
        for step_id in ready {
            let Some(step) = graph.step(&step_id) else {
                continue;
            };
            match self
                .artifacts
                .cached_outputs_with_trust(
                    step,
                    plan.verification,
                    &plan.trust,
                    self.coordinator_node_id,
                )
                .await
            {
                Ok(presence) if !presence.is_empty() => {
                    match evaluate_cached_outputs(step, &presence, plan.verification) {
                        Ok(CacheDecision::UseCached(selected)) => {
                            let mut outputs = Vec::new();
                            let mut valid = true;
                            for entry in selected {
                                let Some(digest) = entry.canonical_digest.clone() else {
                                    valid = false;
                                    break;
                                };
                                let Some(reference) = entry.reference.clone() else {
                                    valid = false;
                                    break;
                                };
                                outputs.push(BuildOutputEvidence {
                                    output: entry.output,
                                    reference,
                                    canonical_digest: digest,
                                    provenance: BuildProvenance {
                                        step_id: step_id.clone(),
                                        graph_digest: graph.digest.clone(),
                                        builder_node_id: self.coordinator_node_id,
                                        adapter_id: plan.adapter_id.clone(),
                                        action_digest: step.action.action_digest()?,
                                        input_digests: Vec::new(),
                                        lease_id: None,
                                        fencing_token: None,
                                    },
                                    verification: entry.verification.unwrap_or_else(|| {
                                        VerificationRecord::verified(plan.verification)
                                    }),
                                    builder_signature: None,
                                });
                            }
                            if !valid {
                                let failure = BuildFailure::from_error(&BuildError::OutputCorrupt(
                                    "cached output is missing artifact/digest".into(),
                                ));
                                state.apply_event(BuildStateEvent::StepFailed {
                                    step_id: step_id.clone(),
                                    failure,
                                    at: now,
                                })?;
                                continue;
                            }
                            state.apply_event(BuildStateEvent::StepSkippedCached {
                                step_id: step_id.clone(),
                                outputs,
                                verification: VerificationRecord::verified(plan.verification),
                                detail: Some("verified cache/presence hit".into()),
                                at: now,
                            })?;
                            self.emit(BuildLifecycleEvent::StepCached {
                                campaign_id: campaign_id.clone(),
                                step_id: step_id.clone(),
                                at: now,
                            });
                            self.audit(
                                now,
                                "step_cached",
                                plan,
                                Some(&state),
                                &format!("step={step_id}"),
                            )
                            .await;
                        }
                        Ok(CacheDecision::Rebuild(_reason)) => dispatch_ready.push(step_id),
                        Err(error) => {
                            let failure = BuildFailure::from_error(&error);
                            state.apply_event(BuildStateEvent::StepFailed {
                                step_id: step_id.clone(),
                                failure,
                                at: now,
                            })?;
                        }
                    }
                }
                Ok(_) => dispatch_ready.push(step_id),
                Err(error) => {
                    tracing::debug!(%error, "build cache presence query failed; rebuilding");
                    dispatch_ready.push(step_id);
                }
            }
        }

        // Dispatch deterministic batches up to max_parallel. Rebuild-verify
        // second attempts are dispatched alone so candidate selection can
        // enforce independence from the first builder.
        let active_count = state
            .steps
            .values()
            .filter(|step| step.status.has_active_lease())
            .count();
        let mut capacity = (plan.limits.max_parallel as usize).saturating_sub(active_count);
        if capacity > 0 && !dispatch_ready.is_empty() {
            let (rebuild_ready, batch_ready): (Vec<StepId>, Vec<StepId>) =
                dispatch_ready.into_iter().partition(|step_id| {
                    state
                        .steps
                        .get(step_id)
                        .and_then(|step| step.rebuild_verify.as_ref())
                        .is_some()
                });
            for step_id in rebuild_ready {
                if capacity == 0 {
                    break;
                }
                capacity -= 1;
                self.dispatch_batch(
                    campaign_id,
                    plan,
                    graph,
                    &mut state,
                    std::slice::from_ref(&step_id),
                    now,
                )
                .await?;
            }
            if capacity > 0 && !batch_ready.is_empty() {
                let batches =
                    batch_ready_steps(graph, &batch_ready, &plan.limits.batching, |step| {
                        requirement_group_key(&plan.adapter_id, step)
                    })?;
                for batch in batches {
                    if capacity == 0 {
                        break;
                    }
                    let take = capacity.min(batch.steps.len());
                    let batch_steps: Vec<StepId> = batch.steps.iter().take(take).cloned().collect();
                    if batch_steps.is_empty() {
                        continue;
                    }
                    capacity -= batch_steps.len();
                    self.dispatch_batch(campaign_id, plan, graph, &mut state, &batch_steps, now)
                        .await?;
                }
            }
        }

        // Drain any in-process/test transport results and apply them.
        let results = self
            .transport
            .take_step_results(self.coordinator_node_id)
            .await?;
        for result in results {
            let builder = result.builder_node_id;
            match self
                .apply_result_with_state(
                    &mut state,
                    campaign_id,
                    plan,
                    graph,
                    &result,
                    Some(builder),
                    now,
                )
                .await
            {
                Ok(applied) => {
                    let _ = self
                        .transport
                        .deliver_result_ack(builder, &applied.ack)
                        .await;
                }
                Err(error) => {
                    tracing::warn!(%error, "in-process build result rejected");
                }
            }
        }

        // Terminal campaign evaluation.
        let has_failed = state
            .steps
            .values()
            .any(|step| step.status == BuildStepStatus::Failed);
        let all_done = state.steps.values().all(|step| step.status.is_terminal());
        if has_failed {
            if let Some(failed) = state
                .steps
                .values()
                .find(|step| step.status == BuildStepStatus::Failed)
            {
                let failure = failed.failure.clone().unwrap_or_else(|| {
                    BuildFailure::from_error(&BuildError::VerificationFailed("step failed".into()))
                });
                state.apply_event(BuildStateEvent::CampaignFailed {
                    failure: failure.clone(),
                    at: now,
                })?;
                self.cleanup_gc_roots(&mut state).await;
                self.state_store.save(&state).await?;
                self.emit(BuildLifecycleEvent::CampaignFailed {
                    campaign_id: campaign_id.clone(),
                    plan_hash: plan.plan_hash.clone(),
                    failure,
                    at: now,
                });
                self.audit(now, "failed", plan, Some(&state), "campaign failed")
                    .await;
                return Ok(state);
            }
        } else if all_done {
            state.apply_event(BuildStateEvent::CampaignCompleted { at: now })?;
            self.cleanup_gc_roots(&mut state).await;
            self.state_store.save(&state).await?;
            self.emit(BuildLifecycleEvent::CampaignCompleted {
                campaign_id: campaign_id.clone(),
                plan_hash: plan.plan_hash.clone(),
                at: now,
            });
            self.audit(now, "completed", plan, Some(&state), "campaign completed")
                .await;
            return Ok(state);
        }

        self.state_store.save(&state).await?;
        Ok(state)
    }

    /// Runs a campaign to completion across asynchronous network results.
    ///
    /// Starts a fresh campaign, resumes an incomplete persisted campaign under
    /// the same authority (emitting resume audit/events), or returns an already
    /// terminal campaign. Ticks are spaced by `poll_interval`; exceeding
    /// `deadline` cancels outstanding leases and returns a typed timeout.
    pub async fn drive_campaign(
        &self,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        deadline: Timestamp,
        poll_interval: std::time::Duration,
    ) -> Result<BuildCampaignState, NodError> {
        let started_now = now();
        match self.state_store.load(campaign_id).await? {
            None => {
                self.start_campaign(Some(campaign_id), plan, graph, false, started_now)
                    .await?;
            }
            Some(state) if state.phase.is_terminal() => {
                state.verify_resume(plan, graph)?;
                return Ok(state);
            }
            Some(_) => {
                self.start_campaign(Some(campaign_id), plan, graph, true, started_now)
                    .await?;
            }
        }
        loop {
            let state = self.tick_campaign(campaign_id, plan, graph, now()).await?;
            if state.phase.is_terminal() {
                return Ok(state);
            }
            if now() > deadline {
                let cancelled = self
                    .cancel_campaign(
                        campaign_id,
                        Some("distributed build campaign deadline exceeded".into()),
                        now(),
                    )
                    .await?;
                let _ = cancelled;
                return Err(NodError::build(BuildError::Timeout(format!(
                    "campaign `{campaign_id}` exceeded its deadline"
                ))));
            }
            tokio::time::sleep(poll_interval).await;
        }
    }

    /// Runs scheduler ticks until the campaign is terminal or stops making
    /// progress (for example awaiting async network results).
    pub async fn run_campaign(
        &self,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        now: Timestamp,
    ) -> Result<BuildCampaignState, NodError> {
        self.start_campaign(Some(campaign_id), plan, graph, false, now)
            .await?;
        let mut last = None;
        for _ in 0..MAX_CAMPAIGN_TICKS {
            let state = self.tick_campaign(campaign_id, plan, graph, now).await?;
            if state.phase.is_terminal() {
                return Ok(state);
            }
            let signature = state_progress_signature(&state);
            if last.as_ref() == Some(&signature) {
                return Ok(state);
            }
            last = Some(signature);
        }
        Err(NodError::build(BuildError::Timeout(
            "campaign did not converge within scheduler tick budget".into(),
        )))
    }

    /// Collects input digests and content references for one step.
    async fn collect_step_inputs(
        &self,
        step: &nod_domain::build::BuildStep,
        state: &BuildCampaignState,
    ) -> Result<(Vec<CanonicalDigest>, Vec<BuildContentRef>), NodError> {
        let mut input_digests = Vec::new();
        let mut input_refs: Vec<BuildContentRef> = Vec::new();
        for input in &step.inputs {
            match input {
                BuildInput::Artifact(artifact) => {
                    let reference = BuildContentRef::Artifact(artifact.clone());
                    input_digests.push(reference.input_digest());
                    input_refs.push(reference);
                }
                BuildInput::StepOutput {
                    step_id: upstream_id,
                    output,
                } => {
                    let evidence = state
                        .steps
                        .get(upstream_id)
                        .and_then(|upstream| {
                            upstream
                                .outputs
                                .iter()
                                .find(|evidence| &evidence.output == output)
                        })
                        .ok_or_else(|| {
                            NodError::build(BuildError::InputUnavailable(format!(
                                "upstream output `{upstream_id}:{output}` is unavailable"
                            )))
                        })?;
                    input_digests.push(evidence.canonical_digest.clone());
                    input_refs.push(evidence.reference.clone());
                }
                BuildInput::External {
                    locator,
                    digest: Some(digest),
                } => {
                    input_digests.push(digest.clone());
                    if let Some(reference) = self.artifacts.prepare_external_input(locator).await? {
                        input_refs.push(reference);
                    }
                }
                BuildInput::External {
                    locator,
                    digest: None,
                } => {
                    if let Some(reference) = self.artifacts.prepare_external_input(locator).await? {
                        input_refs.push(reference);
                    }
                }
            }
        }
        input_refs.iter_mut().for_each(BuildContentRef::normalize);
        input_refs.sort();
        input_refs.dedup();
        Ok((input_digests, input_refs))
    }

    async fn dispatch_batch(
        &self,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        state: &mut BuildCampaignState,
        step_ids: &[StepId],
        now: Timestamp,
    ) -> Result<(), NodError> {
        let Some(candidate) =
            select_candidate_for_batch(campaign_id, plan, graph, state, step_ids, now)?
        else {
            let rebuild_failure = step_ids.iter().any(|step_id| {
                state
                    .steps
                    .get(step_id)
                    .and_then(|step| step.rebuild_verify.as_ref())
                    .is_some()
            });
            let error = if rebuild_failure {
                BuildError::VerificationFailed(format!(
                    "rebuild-verify found no independent eligible second builder for step(s) {}",
                    step_ids
                        .iter()
                        .map(StepId::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                ))
            } else {
                BuildError::NoEligibleBuilder(format!(
                    "no eligible builder candidate for step(s) {}",
                    step_ids
                        .iter()
                        .map(StepId::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                ))
            };
            let failure = BuildFailure::from_error(&error);
            for step_id in step_ids {
                if let Some(step) = state.steps.get_mut(step_id) {
                    if let Some(record) = &mut step.rebuild_verify {
                        record.phase = RebuildVerifyPhase::Failed;
                        record.detail = Some(error.detail().to_string());
                    }
                }
                state.apply_event(BuildStateEvent::StepFailed {
                    step_id: step_id.clone(),
                    failure: failure.clone(),
                    at: now,
                })?;
            }
            return Ok(());
        };
        let builder_node_id = candidate.node_id.ok_or_else(|| {
            NodError::build(BuildError::NoEligibleBuilder(
                "selected builder candidate has no node identity".into(),
            ))
        })?;
        if !candidate.local && !self.artifacts.remote_transfer_available() {
            return Err(NodError::artifact(
                "artifact.unavailable",
                "distributed graph builds with remote builders require [artifacts] enabled",
            ));
        }
        self.authorize(
            build_action::LEASE,
            plan,
            Some(campaign_id),
            Some(builder_node_id),
            Some(format!("node:{}", self.coordinator_node_id.to_hex())),
            now,
        )
        .await?;

        let graph_ref = self.artifacts.put_graph(graph).await?;
        let fencing_token = state.resume.last_fencing_token.saturating_add(1);
        let authority_sequence = state.authority_sequence.saturating_add(1);
        let authority_epoch = state.authority_epoch;
        let lease_id =
            deterministic_lease_id(campaign_id, &state.authority_id, fencing_token, step_ids)?;
        let mut lease_steps = Vec::with_capacity(step_ids.len());
        let mut input_refs: Vec<BuildContentRef> = Vec::new();
        for step_id in step_ids {
            let step = graph.step(step_id).ok_or_else(|| {
                NodError::build(BuildError::GraphInvalid(format!(
                    "ready step `{step_id}` is missing from graph"
                )))
            })?;
            let attempt = state
                .steps
                .get(step_id)
                .map(|step| step.attempt.saturating_add(1))
                .unwrap_or(1);
            let action_digest = step.action.action_digest()?;
            let (input_digests, step_refs) = self.collect_step_inputs(step, state).await?;
            input_refs.extend(step_refs);
            let mut lease_step = BuildLeaseStep {
                step_id: step_id.clone(),
                attempt,
                action_digest,
                input_digests,
                requirements: step.requirements.clone(),
            };
            lease_step.normalize();
            lease_step.validate()?;
            lease_steps.push(lease_step);
        }
        input_refs.iter_mut().for_each(BuildContentRef::normalize);
        input_refs.sort();
        input_refs.dedup();
        let lease_ttl = i64::try_from(
            plan.limits
                .lease_ttl_secs
                .min(self.config.lease_ttl_secs.max(plan.limits.lease_ttl_secs)),
        )
        .unwrap_or(60)
        .max(1);
        let mut lease = BuildLease {
            schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
            lease_id: lease_id.clone(),
            campaign_id: campaign_id.clone(),
            plan_hash: plan.plan_hash.clone(),
            graph_digest: graph.digest.clone(),
            steps: lease_steps,
            input_refs: input_refs.clone(),
            verification: plan.verification,
            coordinator_node_id: self.coordinator_node_id,
            builder_node_id,
            authority_id: state.authority_id.clone(),
            authority_epoch,
            authority_sequence,
            fencing_token,
            nonce: deterministic_nonce(
                "build-lease",
                &format!("{lease_id}:{fencing_token}:{}", now.timestamp()),
            ),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(lease_ttl),
            policy_constraints: BTreeMap::new(),
            tenant: plan.authority.tenant.clone(),
            trust_domain: plan.authority.trust_domain.clone(),
            graph_ref: Some(graph_ref),
            signature: None,
        };
        lease.sign(&self.keypair)?;

        // Acquire input GC roots (native locators) for the campaign.
        let native_inputs: Vec<String> = input_refs
            .iter()
            .filter_map(BuildContentRef::native_locator)
            .map(str::to_string)
            .collect();
        if !native_inputs.is_empty() {
            let root_lease_id = format!("campaign-{campaign_id}-input-{lease_id}");
            let roots = self
                .artifacts
                .acquire_gc_roots(&root_lease_id, &native_inputs)
                .await?;
            state.record_gc_root_lease(roots)?;
        }
        state.issue_lease_batch(
            lease_id.clone(),
            step_ids.to_vec(),
            self.coordinator_node_id,
            builder_node_id,
            authority_epoch,
            authority_sequence,
            fencing_token,
            lease.expires_at,
            now,
        )?;
        self.state_store.save(state).await?;
        self.emit(BuildLifecycleEvent::LeaseIssued {
            campaign_id: campaign_id.clone(),
            lease_id: lease_id.clone(),
            step_ids: step_ids.to_vec(),
            builder_node_id,
            fencing_token,
            at: now,
        });
        for step_id in step_ids {
            self.emit(BuildLifecycleEvent::StepAssigned {
                campaign_id: campaign_id.clone(),
                step_id: step_id.clone(),
                lease_id: lease_id.clone(),
                builder_node_id,
                fencing_token,
                at: now,
            });
        }
        self.audit(
            now,
            "lease_issued",
            plan,
            Some(state),
            &format!("lease={lease_id} builder={builder_node_id} fence={fencing_token}"),
        )
        .await;

        match self.transport.send_lease(builder_node_id, &lease).await {
            Ok(ack) => {
                let ack_valid = ack.verify(now).is_ok()
                    && ack.lease_id == lease.lease_id
                    && ack.campaign_id == lease.campaign_id
                    && ack.fencing_token == lease.fencing_token
                    && ack.builder_node_id == builder_node_id
                    && ack.tenant == lease.tenant
                    && ack.trust_domain == lease.trust_domain;
                if !ack_valid {
                    self.reject_lease(
                        campaign_id,
                        plan,
                        state,
                        step_ids,
                        &lease,
                        &BuildError::LeaseConflict(
                            "builder lease acknowledgement failed validation".into(),
                        ),
                        now,
                    )
                    .await?;
                } else if ack.accepted {
                    for step_id in step_ids {
                        state.apply_event(BuildStateEvent::LeaseAccepted {
                            step_id: step_id.clone(),
                            lease_id: lease_id.clone(),
                            fencing_token,
                            at: now,
                        })?;
                    }
                    self.emit(BuildLifecycleEvent::LeaseAccepted {
                        campaign_id: campaign_id.clone(),
                        lease_id: lease_id.clone(),
                        fencing_token,
                        at: now,
                    });
                    self.audit(
                        now,
                        "lease_accepted",
                        plan,
                        Some(state),
                        &format!("lease={lease_id} builder={builder_node_id}"),
                    )
                    .await;
                } else {
                    let error = ack
                        .reason_code
                        .as_deref()
                        .and_then(|code| {
                            BuildError::from_code(code, ack.reason.clone().unwrap_or_default())
                        })
                        .unwrap_or_else(|| {
                            BuildError::LeaseConflict(
                                ack.reason
                                    .clone()
                                    .unwrap_or_else(|| "builder rejected lease".into()),
                            )
                        });
                    self.reject_lease(campaign_id, plan, state, step_ids, &lease, &error, now)
                        .await?;
                }
            }
            Err(error) => {
                let build_error = match error {
                    NodError::Build(error) => error,
                    other => BuildError::BuilderOffline(other.to_string()),
                };
                self.reject_lease(
                    campaign_id,
                    plan,
                    state,
                    step_ids,
                    &lease,
                    &build_error,
                    now,
                )
                .await?;
            }
        }
        self.state_store.save(state).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn reject_lease(
        &self,
        _campaign_id: &CampaignId,
        plan: &BuildPlan,
        state: &mut BuildCampaignState,
        step_ids: &[StepId],
        lease: &BuildLease,
        error: &BuildError,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let failure = BuildFailure::from_error(error);
        for step_id in step_ids {
            match state.apply_event(BuildStateEvent::LeaseRejected {
                step_id: step_id.clone(),
                lease_id: lease.lease_id.clone(),
                fencing_token: lease.fencing_token,
                failure: failure.clone(),
                at: now,
            }) {
                Ok(_) => {}
                Err(state_error) => {
                    tracing::warn!(%state_error, "cannot record lease rejection");
                    let _ = state.apply_event(BuildStateEvent::StepRetry {
                        step_id: step_id.clone(),
                        lease_id: Some(lease.lease_id.clone()),
                        fencing_token: Some(lease.fencing_token),
                        failure: failure.clone(),
                        at: now,
                    });
                }
            }
        }
        self.emit(BuildLifecycleEvent::LeaseRejected {
            campaign_id: lease.campaign_id.clone(),
            lease_id: lease.lease_id.clone(),
            detail: Some(error.detail().to_string()),
            at: now,
        });
        self.audit(
            now,
            "lease_rejected",
            plan,
            Some(state),
            &format!("lease={} code={}", lease.lease_id, error.code()),
        )
        .await;
        Ok(())
    }

    /// Applies one signed step result to campaign state, verifying signatures,
    /// fencing, trust mode, outputs/evidence and artifacts.
    #[allow(clippy::too_many_arguments)]
    pub async fn apply_result_with_state(
        &self,
        state: &mut BuildCampaignState,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        result: &BuildStepResult,
        peer_node_id: Option<NodeId>,
        now: Timestamp,
    ) -> Result<AppliedBuildResult, NodError> {
        if result.verify_signature().is_err() {
            return Err(NodError::build(BuildError::StateInconsistent(
                "step result builder signature does not verify".into(),
            )));
        }
        result.verify_expiry(now)?;
        if let Some(peer) = peer_node_id {
            if result.builder_node_id != peer {
                return Err(NodError::build(BuildError::LeaseConflict(
                    "step result builder does not match the authenticated peer".into(),
                )));
            }
        }
        if result.graph_digest != graph.digest {
            return Ok(self.rejected_result_ack(
                state,
                campaign_id,
                plan,
                result,
                &BuildError::PlanMismatch("result graph digest does not match campaign".into()),
                now,
            ));
        }
        if result.campaign_id.as_ref() != Some(campaign_id) {
            return Ok(self.rejected_result_ack(
                state,
                campaign_id,
                plan,
                result,
                &BuildError::StateInconsistent("result campaign does not match".into()),
                now,
            ));
        }
        if result.tenant != plan.authority.tenant
            || result.trust_domain != plan.authority.trust_domain
        {
            return Ok(self.rejected_result_ack(
                state,
                campaign_id,
                plan,
                result,
                &BuildError::StateInconsistent(
                    "result tenant/trust-domain does not match plan authority".into(),
                ),
                now,
            ));
        }
        let step = graph.step(&result.step_id).ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(format!(
                "result references unknown step `{}`",
                result.step_id
            )))
        })?;
        if result.status == BuildStepResultStatus::Succeeded {
            if let Err(error) = self
                .authorize(
                    build_action::VERIFY,
                    plan,
                    Some(campaign_id),
                    Some(result.builder_node_id),
                    Some(format!("node:{}", result.builder_node_id.to_hex())),
                    now,
                )
                .await
            {
                let failure =
                    BuildFailure::from_error(&BuildError::PolicyDenied(error.to_string()));
                let _ = state.apply_event(BuildStateEvent::StepFailed {
                    step_id: result.step_id.clone(),
                    failure: failure.clone(),
                    at: now,
                });
                return Ok(self.rejected_result_ack(
                    state,
                    campaign_id,
                    plan,
                    result,
                    &BuildError::PolicyDenied(error.to_string()),
                    now,
                ));
            }
        }
        // Idempotent duplicates of rebuild-verify results that are already
        // recorded/completed (first pending or final matched) are acknowledged
        // without mutating state or applying pending transitions again.
        if result.status == BuildStepResultStatus::Succeeded {
            if let Some(step_state) = state.steps.get(&result.step_id) {
                if let Some(record) = &step_state.rebuild_verify {
                    let same_first = record.phase == RebuildVerifyPhase::AwaitingSecond
                        && record.first_lease_id == result.lease_id
                        && record.first_fencing_token == result.fencing_token
                        && record.first_outputs == result.outputs;
                    let matched_first_duplicate = record.phase == RebuildVerifyPhase::Matched
                        && record.first_lease_id == result.lease_id
                        && record.first_fencing_token == result.fencing_token
                        && record.first_outputs == result.outputs;
                    let matched_duplicate = record.phase == RebuildVerifyPhase::Matched
                        && result
                            .lease_id
                            .as_ref()
                            .and_then(|lease_id| {
                                state
                                    .leases
                                    .iter()
                                    .find(|lease| &lease.lease_id == lease_id)
                            })
                            .is_some_and(|lease| {
                                lease.status == BuildLeaseRecordStatus::Completed
                                    && Some(lease.fencing_token) == result.fencing_token
                            })
                        && digests_from_evidence(&result.outputs).ok()
                            == digests_from_evidence(&record.first_outputs).ok();
                    if same_first || matched_first_duplicate || matched_duplicate {
                        let ack =
                            self.result_ack(result, true, true, same_first, None, None, now)?;
                        return Ok(AppliedBuildResult {
                            ack,
                            duplicate: true,
                        });
                    }
                }
            }
        }
        let outcome = match state.apply_step_result(result, now) {
            Ok(outcome) => outcome,
            Err(error) => {
                return Ok(self.rejected_result_ack(state, campaign_id, plan, result, &error, now));
            }
        };
        if outcome == BuildEventOutcome::Duplicate {
            let ack = self.result_ack(result, true, true, false, None, None, now)?;
            return Ok(AppliedBuildResult {
                ack,
                duplicate: true,
            });
        }
        state.usage.add(&result.usage);
        self.record_usage(campaign_id, result, now);
        match result.status {
            BuildStepResultStatus::Succeeded => {
                match self
                    .verify_step_result(plan, graph, state, step, result, now)
                    .await
                {
                    Ok(StepVerification::Verified(verification)) => {
                        state.apply_event(BuildStateEvent::StepVerified {
                            step_id: result.step_id.clone(),
                            verification: verification.clone(),
                            at: now,
                        })?;
                        state.apply_event(BuildStateEvent::StepConsumed {
                            step_id: result.step_id.clone(),
                            at: now,
                        })?;
                        state.apply_event(BuildStateEvent::StepDone {
                            step_id: result.step_id.clone(),
                            at: now,
                        })?;
                        // Acquire coordinator-side GC roots for Nix outputs.
                        let output_paths: Vec<String> = result
                            .outputs
                            .iter()
                            .filter_map(|evidence| reference_gc_root_path(&evidence.reference))
                            .collect();
                        if !output_paths.is_empty() {
                            let root_id = format!(
                                "campaign-{campaign_id}-output-{}-{}",
                                result.step_id, result.attempt
                            );
                            if let Ok(roots) = self
                                .artifacts
                                .acquire_gc_roots(&root_id, &output_paths)
                                .await
                            {
                                let _ = state.record_gc_root_lease(roots);
                            }
                        }
                        self.emit(BuildLifecycleEvent::StepVerified {
                            campaign_id: campaign_id.clone(),
                            step_id: result.step_id.clone(),
                            verification,
                            at: now,
                        });
                        self.audit(
                            now,
                            "verified",
                            plan,
                            Some(state),
                            &format!(
                                "campaign={campaign_id} step={} mode={}",
                                result.step_id,
                                plan.verification.as_str()
                            ),
                        )
                        .await;
                        let ack = self.result_ack(result, true, false, false, None, None, now)?;
                        Ok(AppliedBuildResult {
                            ack,
                            duplicate: false,
                        })
                    }
                    Ok(StepVerification::RebuildPending { outputs, digests }) => {
                        let output_paths: Vec<String> = outputs
                            .iter()
                            .filter_map(|evidence| {
                                pending_reference_gc_root_path(&evidence.reference)
                            })
                            .collect();
                        if !output_paths.is_empty() {
                            let root_id = format!(
                                "campaign-{campaign_id}-rebuild-first-{}-{}",
                                result.step_id, result.attempt
                            );
                            if let Ok(roots) = self
                                .artifacts
                                .acquire_gc_roots(&root_id, &output_paths)
                                .await
                            {
                                let _ = state.record_gc_root_lease(roots);
                            }
                        }
                        state.apply_event(BuildStateEvent::StepRebuildPending {
                            step_id: result.step_id.clone(),
                            first_builder_node_id: result.builder_node_id,
                            first_attempt: result.attempt,
                            first_lease_id: result.lease_id.clone(),
                            first_fencing_token: result.fencing_token,
                            outputs,
                            digests,
                            at: now,
                        })?;
                        self.audit(
                            now,
                            "rebuild_pending",
                            plan,
                            Some(state),
                            &format!(
                                "campaign={campaign_id} step={} builder={}",
                                result.step_id, result.builder_node_id
                            ),
                        )
                        .await;
                        let ack = self.result_ack(result, true, false, true, None, None, now)?;
                        Ok(AppliedBuildResult {
                            ack,
                            duplicate: false,
                        })
                    }
                    Ok(StepVerification::RebuildMatched {
                        outputs,
                        verification,
                    }) => {
                        state.apply_event(BuildStateEvent::StepRebuildVerified {
                            step_id: result.step_id.clone(),
                            outputs: outputs.clone(),
                            second_builder_node_id: result.builder_node_id,
                            verification: verification.clone(),
                            at: now,
                        })?;
                        state.apply_event(BuildStateEvent::StepConsumed {
                            step_id: result.step_id.clone(),
                            at: now,
                        })?;
                        state.apply_event(BuildStateEvent::StepDone {
                            step_id: result.step_id.clone(),
                            at: now,
                        })?;
                        let output_paths: Vec<String> = outputs
                            .iter()
                            .filter_map(|evidence| reference_gc_root_path(&evidence.reference))
                            .collect();
                        if !output_paths.is_empty() {
                            let root_id = format!(
                                "campaign-{campaign_id}-output-{}-{}",
                                result.step_id, result.attempt
                            );
                            if let Ok(roots) = self
                                .artifacts
                                .acquire_gc_roots(&root_id, &output_paths)
                                .await
                            {
                                let _ = state.record_gc_root_lease(roots);
                            }
                        }
                        self.emit(BuildLifecycleEvent::StepVerified {
                            campaign_id: campaign_id.clone(),
                            step_id: result.step_id.clone(),
                            verification,
                            at: now,
                        });
                        self.audit(
                            now,
                            "verified",
                            plan,
                            Some(state),
                            &format!(
                                "campaign={campaign_id} step={} mode=rebuild-verify independent-second-builder",
                                result.step_id
                            ),
                        )
                        .await;
                        let ack = self.result_ack(result, true, false, false, None, None, now)?;
                        Ok(AppliedBuildResult {
                            ack,
                            duplicate: false,
                        })
                    }
                    Err(error) => {
                        let failure = BuildFailure::from_error(&error);
                        if let Some(step) = state.steps.get_mut(&result.step_id) {
                            if let Some(record) = &mut step.rebuild_verify {
                                if failure.code == "build.verification_failed" {
                                    record.phase = RebuildVerifyPhase::Failed;
                                    record.detail = Some(failure.detail.clone());
                                }
                            }
                        }
                        let _ = state.apply_event(BuildStateEvent::StepFailed {
                            step_id: result.step_id.clone(),
                            failure: failure.clone(),
                            at: now,
                        });
                        self.emit(BuildLifecycleEvent::VerificationFailed {
                            campaign_id: campaign_id.clone(),
                            step_id: result.step_id.clone(),
                            detail: error.detail().to_string(),
                            at: now,
                        });
                        self.audit(
                            now,
                            "verification_failed",
                            plan,
                            Some(state),
                            &format!(
                                "campaign={campaign_id} step={} code={}",
                                result.step_id,
                                error.code()
                            ),
                        )
                        .await;
                        let ack = self.result_ack(
                            result,
                            false,
                            false,
                            false,
                            Some(error.code().to_string()),
                            Some(error.detail().to_string()),
                            now,
                        )?;
                        Ok(AppliedBuildResult {
                            ack,
                            duplicate: false,
                        })
                    }
                }
            }
            BuildStepResultStatus::Failed
            | BuildStepResultStatus::TimedOut
            | BuildStepResultStatus::Cancelled => {
                if let Some(failure) = &result.failure {
                    self.audit(
                        now,
                        "step_failed",
                        plan,
                        Some(state),
                        &format!(
                            "campaign={campaign_id} step={} code={}",
                            result.step_id, failure.code
                        ),
                    )
                    .await;
                }
                let ack = self.result_ack(result, true, false, false, None, None, now)?;
                Ok(AppliedBuildResult {
                    ack,
                    duplicate: false,
                })
            }
        }
    }

    async fn verify_step_result(
        &self,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        state: &BuildCampaignState,
        step: &nod_domain::build::BuildStep,
        result: &BuildStepResult,
        now: Timestamp,
    ) -> Result<StepVerification, BuildError> {
        let candidate = plan
            .candidates
            .iter()
            .find(|candidate| {
                candidate.node_id == Some(result.builder_node_id)
                    && candidate.supports_step(&plan.adapter_id, step, plan.verification)
            })
            .ok_or_else(|| {
                BuildError::BuilderUntrusted(format!(
                    "builder `{}` is not an eligible candidate for step `{}`",
                    result.builder_node_id, result.step_id
                ))
            })?;
        plan.trust.authorize_builder(candidate, plan.verification)?;
        if plan.verification == VerificationMode::RebuildVerify
            && !matches!(
                step.requirements.rebuild_verifiability,
                RebuildVerifiability::Comparable | RebuildVerifiability::ContentAddressed
            )
        {
            return Err(BuildError::VerificationFailed(format!(
                "step `{}` lacks explicit rebuild-verifiability metadata",
                result.step_id
            )));
        }
        let step_state = state
            .steps
            .get(&result.step_id)
            .ok_or_else(|| BuildError::StateInconsistent("campaign step is missing".into()))?;
        let active_lease = step_state
            .active_lease
            .as_ref()
            .ok_or_else(|| BuildError::StateInconsistent("step has no active lease".into()))?;
        if active_lease.lease_id.as_str()
            != result.lease_id.as_ref().map(LeaseId::as_str).unwrap_or("")
            || active_lease.fencing_token != result.fencing_token.unwrap_or(0)
        {
            return Err(BuildError::StaleFencing(
                "step result does not match the active lease fencing token".into(),
            ));
        }
        if result.outputs.len() != step.outputs.len() {
            return Err(BuildError::OutputMismatch(format!(
                "step `{}` returned {} outputs, expected {}",
                result.step_id,
                result.outputs.len(),
                step.outputs.len()
            )));
        }
        let action_digest = step.action.action_digest()?;
        let mut remote_digests: Vec<CanonicalOutputDigest> = Vec::new();
        for spec in &step.outputs {
            let evidence = result
                .outputs
                .iter()
                .find(|evidence| evidence.output == spec.name)
                .ok_or_else(|| {
                    BuildError::OutputMismatch(format!(
                        "step `{}` result is missing output `{}`",
                        result.step_id, spec.name
                    ))
                })?;
            evidence.validate()?;
            evidence.verify_signature().map_err(|error| {
                BuildError::VerificationFailed(format!(
                    "output `{}` evidence signature is invalid: {error}",
                    spec.name
                ))
            })?;
            if evidence.provenance.builder_node_id != result.builder_node_id
                || evidence.provenance.graph_digest != graph.digest
                || evidence.provenance.step_id != result.step_id
                || evidence.provenance.action_digest != action_digest
            {
                return Err(BuildError::VerificationFailed(format!(
                    "output `{}` provenance does not match the step/builder/graph",
                    spec.name
                )));
            }
            if evidence.provenance.lease_id.as_ref() != result.lease_id.as_ref()
                || evidence.provenance.fencing_token != result.fencing_token
            {
                return Err(BuildError::StaleFencing(format!(
                    "output `{}` provenance carries stale lease/fencing",
                    spec.name
                )));
            }
            if plan.verification == VerificationMode::RebuildVerify {
                if evidence.verification.mode != VerificationMode::RebuildVerify {
                    return Err(BuildError::VerificationFailed(format!(
                        "output `{}` verification record mode `{}` does not match rebuild-verify",
                        spec.name,
                        evidence.verification.mode.as_str()
                    )));
                }
            } else {
                require_verified_record(Some(&evidence.verification), plan.verification)?;
            }
            if let Some(expected) = &spec.expected_identity {
                if &evidence.canonical_digest != expected {
                    return Err(BuildError::OutputMismatch(format!(
                        "output `{}` canonical digest {} does not match expected identity {expected}",
                        spec.name, evidence.canonical_digest
                    )));
                }
            } else if plan.verification == VerificationMode::ContentAddressed {
                return Err(BuildError::VerificationUnsupported(format!(
                    "step `{}` output `{}` has no expected content identity",
                    result.step_id, spec.name
                )));
            }
            if plan.verification == VerificationMode::RebuildVerify {
                match self
                    .artifacts
                    .verify_reference_digest(&evidence.reference)
                    .await
                {
                    Ok(Some(digest)) => {
                        if digest != evidence.canonical_digest {
                            return Err(BuildError::VerificationFailed(format!(
                                "output `{}` reference digest {} does not match signed evidence {}",
                                spec.name, digest, evidence.canonical_digest
                            )));
                        }
                        remote_digests.push(CanonicalOutputDigest {
                            output: spec.name.clone(),
                            digest,
                        });
                    }
                    Ok(None) => {
                        if evidence.reference.as_store_closure().is_some() {
                            return Err(BuildError::VerificationFailed(format!(
                                "cannot remotely verify store closure output `{}` digest",
                                spec.name
                            )));
                        }
                    }
                    Err(error) => {
                        return Err(BuildError::VerificationFailed(format!(
                            "cannot verify output `{}` reference: {error}",
                            spec.name
                        )));
                    }
                }
            }
        }
        // Compare the independent rebuild's verified remote manifest digests
        // before importing/materializing it into the coordinator store. A
        // non-deterministic rebuild can share the same Nix store path with a
        // different NAR payload; compare first so a mismatch is reported as a
        // typed verification failure (and quarantined) instead of a store
        // import error.
        if plan.verification == VerificationMode::RebuildVerify
            && remote_digests.len() == step.outputs.len()
        {
            remote_digests.sort_by(|left, right| left.output.cmp(&right.output));
            if let Some(record) = &step_state.rebuild_verify {
                if record.phase == RebuildVerifyPhase::AwaitingSecond {
                    compare_rebuild_digests(&record.first_digests, &remote_digests)?;
                }
            }
        }
        for spec in &step.outputs {
            let evidence = result
                .outputs
                .iter()
                .find(|evidence| evidence.output == spec.name)
                .ok_or_else(|| {
                    BuildError::OutputMismatch(format!(
                        "step `{}` result is missing output `{}`",
                        result.step_id, spec.name
                    ))
                })?;
            match &evidence.reference {
                BuildContentRef::StoreClosure(reference) => {
                    if plan.verification == VerificationMode::RebuildVerify {
                        // First attempts verify the remote closure digest without
                        // importing; the chosen closure is materialized only after
                        // independent rebuild digests match.
                        continue;
                    }
                    match self
                        .artifacts
                        .verify_reference_digest(&evidence.reference)
                        .await
                    {
                        Ok(Some(digest)) => {
                            if digest != evidence.canonical_digest {
                                return Err(BuildError::VerificationFailed(format!(
                                    "output `{}` closure NAR digest {} does not match signed evidence {}",
                                    spec.name, digest, evidence.canonical_digest
                                )));
                            }
                        }
                        Ok(None) => {
                            return Err(BuildError::VerificationFailed(format!(
                                "cannot verify output `{}` store closure digest",
                                spec.name
                            )));
                        }
                        Err(error) => {
                            return Err(BuildError::VerificationFailed(format!(
                                "cannot verify output `{}` store closure {}: {error}",
                                spec.name, reference.root
                            )));
                        }
                    }
                    let mut present = self
                        .artifacts
                        .has_reference(&evidence.reference)
                        .await
                        .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    if !present {
                        self.artifacts
                            .materialize_reference(&evidence.reference)
                            .await
                            .map_err(|error| {
                                BuildError::OutputCorrupt(format!(
                                    "cannot materialize output `{}` closure {}: {error}",
                                    spec.name, reference.root
                                ))
                            })?;
                        present = self
                            .artifacts
                            .has_reference(&evidence.reference)
                            .await
                            .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    }
                    if !present {
                        return Err(BuildError::OutputCorrupt(format!(
                            "output `{}` store closure {} is not present/verifiable",
                            spec.name, reference.root
                        )));
                    }
                }
                BuildContentRef::Artifact(artifact) => {
                    let mut present = self
                        .artifacts
                        .has_reference(&evidence.reference)
                        .await
                        .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    if !present {
                        self.artifacts
                            .materialize_reference(&evidence.reference)
                            .await
                            .map_err(|error| {
                                BuildError::OutputCorrupt(format!(
                                    "cannot materialize output `{}` artifact {}: {error}",
                                    spec.name, artifact.content_hash
                                ))
                            })?;
                        present = self
                            .artifacts
                            .has_reference(&evidence.reference)
                            .await
                            .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    }
                    if !present {
                        return Err(BuildError::OutputCorrupt(format!(
                            "output `{}` artifact {} is not present/verifiable",
                            spec.name, artifact.content_hash
                        )));
                    }
                }
            }
        }
        let mut verifier_digests: Option<Vec<CanonicalOutputDigest>> = None;
        if let Some(verifier) = self.registry.verifier_optional(&plan.adapter_id) {
            let outcome = verifier
                .verify(&BuildVerificationRequest {
                    step: step.clone(),
                    graph_digest: graph.digest.clone(),
                    verification: plan.verification,
                    result: result.clone(),
                    config: nod_domain::ports::build::BuildPlannerConfig::empty(),
                })
                .await
                .map_err(|error| match error {
                    NodError::Build(error) => error,
                    other => BuildError::VerificationFailed(other.to_string()),
                })?;
            if !outcome.verified || !outcome.mode.satisfies(plan.verification) {
                return Err(BuildError::VerificationFailed(
                    outcome
                        .detail
                        .unwrap_or_else(|| "adapter verifier rejected output".into()),
                ));
            }
            if plan.verification == VerificationMode::RebuildVerify {
                if outcome.digests.is_empty() {
                    return Err(BuildError::VerificationFailed(
                        "adapter verifier returned no canonical rebuild digests".into(),
                    ));
                }
                verifier_digests = Some(outcome.digests);
            }
        } else if plan.verification == VerificationMode::RebuildVerify {
            return Err(BuildError::VerificationUnsupported(format!(
                "adapter `{}` provides no canonical digest verifier for rebuild-verify",
                plan.adapter_id
            )));
        }
        let _ = now;
        if plan.verification != VerificationMode::RebuildVerify {
            return Ok(StepVerification::Verified(VerificationRecord::verified(
                plan.verification,
            )));
        }
        let digests = verifier_digests.expect("rebuild verifier digests checked");
        let evidence_digests = digests_from_evidence(&result.outputs)?;
        compare_rebuild_digests(&digests, &evidence_digests)?;
        match step_state.rebuild_verify.clone() {
            None => Ok(StepVerification::RebuildPending {
                outputs: result.outputs.clone(),
                digests,
            }),
            Some(record) => {
                if record.phase != RebuildVerifyPhase::AwaitingSecond {
                    return Err(BuildError::VerificationFailed(format!(
                        "step `{}` rebuild-verify record is in phase {:?}",
                        result.step_id, record.phase
                    )));
                }
                if result.builder_node_id == record.first_builder_node_id {
                    return Err(BuildError::VerificationFailed(format!(
                        "rebuild-verify second attempt for step `{}` ran on the same builder `{}` as the first",
                        result.step_id, result.builder_node_id
                    )));
                }
                if result.attempt <= record.first_attempt {
                    return Err(BuildError::VerificationFailed(format!(
                        "rebuild-verify second attempt for step `{}` did not advance the attempt counter",
                        result.step_id
                    )));
                }
                compare_rebuild_digests(&record.first_digests, &digests)?;
                let first_evidence = digests_from_evidence(&record.first_outputs)?;
                compare_rebuild_digests(&first_evidence, &digests)?;
                compare_rebuild_digests(&record.first_digests, &evidence_digests)?;
                for evidence in &record.first_outputs {
                    let mut present = self
                        .artifacts
                        .has_reference(&evidence.reference)
                        .await
                        .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    if !present {
                        self.artifacts
                            .materialize_reference(&evidence.reference)
                            .await
                            .map_err(|error| {
                                BuildError::OutputCorrupt(format!(
                                    "cannot materialize rebuild-verify output `{}`: {error}",
                                    evidence.output
                                ))
                            })?;
                        present = self
                            .artifacts
                            .has_reference(&evidence.reference)
                            .await
                            .map_err(|error| BuildError::OutputCorrupt(error.to_string()))?;
                    }
                    if !present {
                        return Err(BuildError::OutputCorrupt(format!(
                            "rebuild-verify chosen output `{}` is not present/verifiable",
                            evidence.output
                        )));
                    }
                }
                Ok(StepVerification::RebuildMatched {
                    outputs: record.first_outputs,
                    verification: VerificationRecord::verified(VerificationMode::RebuildVerify),
                })
            }
        }
    }

    fn rejected_result_ack(
        &self,
        _state: &BuildCampaignState,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        result: &BuildStepResult,
        error: &BuildError,
        now: Timestamp,
    ) -> AppliedBuildResult {
        let ack = self
            .result_ack(
                result,
                false,
                false,
                false,
                Some(error.code().to_string()),
                Some(error.detail().to_string()),
                now,
            )
            .unwrap_or_else(|_| BuildStepResultAck {
                schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
                campaign_id: campaign_id.clone(),
                step_id: result.step_id.clone(),
                attempt: result.attempt,
                lease_id: result.lease_id.clone(),
                fencing_token: result.fencing_token,
                accepted: false,
                duplicate: false,
                retain_outputs: false,
                code: Some(error.code().to_string()),
                message: Some(error.detail().to_string()),
                tenant: plan.authority.tenant.clone(),
                trust_domain: plan.authority.trust_domain.clone(),
                issued_at: now,
                expires_at: now + chrono::Duration::seconds(RESULT_ACK_TTL_SECS),
                nonce: deterministic_nonce(
                    "result-ack",
                    &format!("{}:{}", result.step_id, now.timestamp()),
                ),
                coordinator_node_id: self.coordinator_node_id,
                signature: None,
            });
        AppliedBuildResult {
            ack,
            duplicate: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn result_ack(
        &self,
        result: &BuildStepResult,
        accepted: bool,
        duplicate: bool,
        retain_outputs: bool,
        code: Option<String>,
        message: Option<String>,
        now: Timestamp,
    ) -> Result<BuildStepResultAck, NodError> {
        let campaign_id = result.campaign_id.clone().ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(
                "result requires campaign_id for ack".into(),
            ))
        })?;
        let mut ack = BuildStepResultAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id,
            step_id: result.step_id.clone(),
            attempt: result.attempt,
            lease_id: result.lease_id.clone(),
            fencing_token: result.fencing_token,
            accepted,
            duplicate,
            retain_outputs,
            code,
            message,
            tenant: result.tenant.clone(),
            trust_domain: result.trust_domain.clone(),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(RESULT_ACK_TTL_SECS),
            nonce: deterministic_nonce(
                "result-ack",
                &format!(
                    "{}:{}:{}:{}",
                    result.step_id,
                    result.attempt,
                    accepted,
                    now.timestamp()
                ),
            ),
            coordinator_node_id: self.coordinator_node_id,
            signature: None,
        };
        ack.sign(&self.keypair)?;
        Ok(ack)
    }

    /// Applies a coordinator result acknowledgement (builder-side helper).
    pub async fn mark_result_acked_on_builder(
        &self,
        builder: &dyn BuildProtocolHandlerPort,
        ack: BuildStepResultAck,
        now: Timestamp,
    ) -> Result<(), NodError> {
        builder
            .handle_build_step_result_ack(ack, self.coordinator_node_id, now)
            .await
    }

    /// Bumps campaign authority epoch, invalidating outstanding leases/fencing
    /// tokens while preserving completed step progress for resume.
    pub async fn takeover_campaign(
        &self,
        campaign_id: &CampaignId,
        plan: &BuildPlan,
        graph: &nod_domain::build::BuildGraph,
        now: Timestamp,
    ) -> Result<BuildCampaignState, NodError> {
        let _mutation = self.mutation.lock().await;
        let _guard = self.lock_campaign(campaign_id).await?;
        let mut state = self.state_store.load(campaign_id).await?.ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(format!(
                "campaign `{campaign_id}` is not persisted"
            )))
        })?;
        state.verify_resume(plan, graph)?;
        if state.phase.is_terminal() {
            return Err(NodError::build(BuildError::AuthorityLost(
                "cannot take over a terminal campaign".into(),
            )));
        }
        let active: Vec<nod_domain::build::state::BuildLeaseRecord> = state
            .leases
            .iter()
            .filter(|record| record.status.is_active())
            .cloned()
            .collect();
        state.authority_epoch = state.authority_epoch.saturating_add(1);
        state.authority_sequence = 0;
        state.updated_at = Some(now);
        let failure = BuildFailure::from_error(&BuildError::AuthorityLost(
            "campaign authority epoch changed; lease superseded".into(),
        ));
        for active_record in &active {
            let lease_id = &active_record.lease_id;
            if let Some(record) = state
                .leases
                .iter_mut()
                .find(|record| &record.lease_id == lease_id)
            {
                record.status = BuildLeaseRecordStatus::Cancelled;
                record.detail = Some("authority epoch superseded".into());
                record.updated_at = Some(now);
            }
            for step_id in &active_record.step_ids {
                if let Some(step) = state.steps.get_mut(step_id) {
                    if step
                        .active_lease
                        .as_ref()
                        .is_some_and(|active| &active.lease_id == lease_id)
                    {
                        step.status = BuildStepStatus::Retrying;
                        step.active_lease = None;
                        step.failure = Some(failure.clone());
                        step.updated_at = Some(now);
                        if let Some(attempt) = step.attempts.last_mut() {
                            attempt.status = nod_domain::build::BuildAttemptStatus::Cancelled;
                            attempt.failure = Some(failure.clone());
                            attempt.finished_at = Some(now);
                        }
                    }
                }
            }
            self.emit(BuildLifecycleEvent::LeaseCancelled {
                campaign_id: campaign_id.clone(),
                lease_id: lease_id.clone(),
                fencing_token: active_record.fencing_token,
                at: now,
            });
        }
        state.validate()?;
        self.state_store.save(&state).await?;
        self.emit(BuildLifecycleEvent::CampaignResumed {
            campaign_id: campaign_id.clone(),
            plan_hash: plan.plan_hash.clone(),
            resume_count: state.resume.resume_count.saturating_add(1),
            at: now,
        });
        self.audit(
            now,
            "authority_takeover",
            plan,
            Some(&state),
            &format!(
                "campaign={campaign_id} epoch={} invalidated_leases={}",
                state.authority_epoch,
                active.len()
            ),
        )
        .await;
        Ok(state)
    }

    /// Cancels a campaign, broadcasts signed cancels to active builders and
    /// releases GC roots.
    pub async fn cancel_campaign(
        &self,
        campaign_id: &CampaignId,
        detail: Option<String>,
        now: Timestamp,
    ) -> Result<BuildCampaignState, NodError> {
        let _mutation = self.mutation.lock().await;
        let _guard = self.lock_campaign(campaign_id).await?;
        let mut state = self.state_store.load(campaign_id).await?.ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(format!(
                "campaign `{campaign_id}` is not persisted"
            )))
        })?;
        if state.phase == BuildCampaignPhase::Cancelled {
            return Ok(state);
        }
        let runtime = self.runtimes.lock().await.get(campaign_id).cloned();
        let active_leases = state
            .leases
            .iter()
            .filter(|record| record.status.is_active())
            .cloned()
            .collect::<Vec<_>>();
        state.apply_event(BuildStateEvent::CampaignCancelled {
            detail: detail.clone(),
            at: now,
        })?;
        self.cleanup_gc_roots(&mut state).await;
        self.state_store.save(&state).await?;
        for record in &active_leases {
            let cancel = BuildCancel {
                schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
                lease_id: record.lease_id.clone(),
                campaign_id: campaign_id.clone(),
                step_ids: record.step_ids.clone(),
                coordinator_node_id: self.coordinator_node_id,
                authority_id: record.authority_id.clone(),
                authority_epoch: record.authority_epoch,
                authority_sequence: record.authority_sequence,
                fencing_token: record.fencing_token,
                reason: detail
                    .clone()
                    .unwrap_or_else(|| "campaign cancelled".into()),
                tenant: runtime
                    .as_ref()
                    .and_then(|runtime| runtime.plan.authority.tenant.clone()),
                trust_domain: runtime
                    .as_ref()
                    .and_then(|runtime| runtime.plan.authority.trust_domain.clone()),
                issued_at: now,
                expires_at: now + chrono::Duration::seconds(300),
                nonce: deterministic_nonce(
                    "cancel",
                    &format!(
                        "{}:{}:{}",
                        record.lease_id,
                        record.fencing_token,
                        now.timestamp()
                    ),
                ),
                signature: None,
            };
            let mut cancel = cancel;
            cancel.sign(&self.keypair)?;
            if let Err(error) = self
                .transport
                .send_cancel(record.builder_node_id, &cancel)
                .await
            {
                tracing::debug!(%error, "build cancel delivery failed");
            }
            self.emit(BuildLifecycleEvent::LeaseCancelled {
                campaign_id: campaign_id.clone(),
                lease_id: record.lease_id.clone(),
                fencing_token: record.fencing_token,
                at: now,
            });
        }
        if let Some(runtime) = &runtime {
            self.emit(BuildLifecycleEvent::CampaignCancelled {
                campaign_id: campaign_id.clone(),
                plan_hash: runtime.plan.plan_hash.clone(),
                detail: detail.clone(),
                at: now,
            });
            self.audit(
                now,
                "cancelled",
                &runtime.plan,
                Some(&state),
                &format!(
                    "campaign={campaign_id} detail={}",
                    detail.unwrap_or_default()
                ),
            )
            .await;
        }
        Ok(state)
    }

    async fn cleanup_gc_roots(&self, state: &mut BuildCampaignState) {
        if state.gc_root_leases.is_empty() {
            return;
        }
        let leases = std::mem::take(&mut state.gc_root_leases);
        for lease in &leases {
            if let Err(error) = self.artifacts.release_gc_roots(lease).await {
                tracing::warn!(%error, "build GC-root release failed");
            }
        }
    }

    /// Loads one persisted campaign state.
    pub async fn campaign_status(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Option<BuildCampaignState>, NodError> {
        self.state_store.load(campaign_id).await
    }

    /// Deletes terminal campaign documents older than
    /// `[build].campaign_retention_secs`.
    ///
    /// Non-terminal campaigns, recent terminal campaigns, campaigns without a
    /// usable timestamp, future timestamps and locked campaigns are retained
    /// (fail-closed). Already-deleted documents are ignored; returns the
    /// number of campaign documents deleted.
    pub async fn prune_expired_campaigns(&self, now: Timestamp) -> Result<usize, NodError> {
        self.prune_expired_campaigns_except(now, None).await
    }

    async fn prune_expired_campaigns_except(
        &self,
        now: Timestamp,
        exclude: Option<&CampaignId>,
    ) -> Result<usize, NodError> {
        let retention_secs = self.config.campaign_retention_secs;
        let now_secs = nod_domain::time::to_unix_secs(now);
        let mut pruned = 0usize;
        for id in self.state_store.list().await? {
            if exclude.is_some_and(|excluded| excluded == &id) {
                continue;
            }
            // Serialize against active coordinators/readers for shared state;
            // a busy campaign is skipped rather than deleted mid-operation.
            let _guard = match &self.lock {
                Some(lock) => match lock.lock_campaign(&id).await {
                    Ok(guard) => Some(guard),
                    Err(NodError::Build(BuildError::LeaseConflict(_))) => {
                        tracing::debug!(
                            campaign = %id,
                            "campaign is locked; skipping retention pruning"
                        );
                        continue;
                    }
                    Err(error) => return Err(error),
                },
                None => None,
            };
            let Some(state) = self.state_store.load(&id).await? else {
                // Already deleted by another pass; idempotent.
                continue;
            };
            if !state.phase.is_terminal() {
                continue;
            }
            let Some(last_activity) = state.updated_at.or(state.started_at) else {
                continue;
            };
            let last_secs = nod_domain::time::to_unix_secs(last_activity);
            let age_secs = now_secs.saturating_sub(last_secs);
            if last_secs > now_secs || age_secs <= retention_secs {
                continue;
            }
            if self.state_store.delete(&id).await? {
                pruned += 1;
            }
        }
        Ok(pruned)
    }

    /// Lists persisted campaigns deterministically.
    pub async fn list_campaigns(&self) -> Result<Vec<BuildCampaignState>, NodError> {
        let mut states = Vec::new();
        for id in self.state_store.list().await? {
            if let Some(state) = self.state_store.load(&id).await? {
                states.push(state);
            }
        }
        Ok(states)
    }

    fn record_usage(&self, campaign_id: &CampaignId, result: &BuildStepResult, now: Timestamp) {
        let Some(usage) = &self.usage else {
            return;
        };
        let record = BuildUsageRecord {
            campaign_id: campaign_id.clone(),
            step_id: Some(result.step_id.clone()),
            builder_node_id: Some(result.builder_node_id),
            lease_id: result.lease_id.clone(),
            attempt: Some(result.attempt),
            usage: result.usage.clone(),
            recorded_at: now,
        };
        if let Err(error) = usage.record_usage(&record) {
            tracing::warn!(%error, "failed to record build usage");
        }
    }

    fn emit(&self, event: BuildLifecycleEvent) {
        if let Some(sink) = &self.events {
            let _ = event.validate();
            sink.emit(&event);
        }
    }

    async fn audit(
        &self,
        now: Timestamp,
        outcome: &str,
        plan: &BuildPlan,
        state: Option<&BuildCampaignState>,
        detail: &str,
    ) {
        let Some(store) = &self.audit else {
            return;
        };
        let mut entry = AuditEntry::at(now, "build-coordinator", AuditOperation::build(), outcome)
            .with_plan_hash(plan.plan_hash.as_str())
            .with_capability("build.plan")
            .with_executor(format!("node:{}", self.coordinator_node_id.to_hex()))
            .with_detail(detail.to_string());
        if let Some(state) = state {
            entry = entry.with_correlation_id(state.campaign_id.to_string());
        }
        if let Err(error) = store.record(entry).await {
            tracing::warn!(%error, "failed to record build audit entry");
        }
    }

    /// Handles a builder pull/claim request by issuing a lease for a ready
    /// step when the claiming builder is eligible and has capacity.
    pub async fn handle_claim(
        &self,
        claim: &BuildClaim,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<Option<BuildLease>, NodError> {
        claim.verify(now)?;
        self.binding
            .check(claim.tenant.as_deref(), claim.trust_domain.as_deref())?;
        if claim.builder_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "claim builder does not match authenticated peer".into(),
            )));
        }
        self.replay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .check_and_record(claim.nonce, claim.expires_at, now)
            .map_err(|_| {
                NodError::policy("policy.replay", "build claim nonce replay detected", false)
            })?;
        let _mutation = self.mutation.lock().await;
        let runtimes = self.runtimes.lock().await.clone();
        for (campaign_id, runtime) in runtimes {
            let _guard = self.lock_campaign(&campaign_id).await?;
            let mut state = match self.state_store.load(&campaign_id).await? {
                Some(state)
                    if !state.phase.is_terminal() && state.phase != BuildCampaignPhase::Paused =>
                {
                    state
                }
                _ => continue,
            };
            if claim.available_slots == 0 {
                continue;
            }
            let ready = ready_steps(&runtime.graph, &state)?;
            for step_id in ready {
                let Some(step) = runtime.graph.step(&step_id) else {
                    continue;
                };
                let rebuild_first_builder = state
                    .steps
                    .get(&step_id)
                    .and_then(|step| step.rebuild_verify.as_ref())
                    .map(|record| record.first_builder_node_id);
                if rebuild_first_builder == Some(peer_node_id) {
                    continue;
                }
                let candidate = runtime.plan.candidates.iter().find(|candidate| {
                    candidate.node_id == Some(peer_node_id)
                        && candidate.supports_step(
                            &runtime.plan.adapter_id,
                            step,
                            runtime.plan.verification,
                        )
                        && runtime
                            .plan
                            .trust
                            .authorize_builder(candidate, runtime.plan.verification)
                            .is_ok()
                        && candidate.max_slots >= step.requirements.slots
                });
                let Some(candidate) = candidate else {
                    continue;
                };
                if claim.available_slots < step.requirements.slots {
                    continue;
                }
                let graph_ref = self.artifacts.put_graph(&runtime.graph).await?;
                let fencing_token = state.resume.last_fencing_token.saturating_add(1);
                let authority_sequence = state.authority_sequence.saturating_add(1);
                let authority_epoch = state.authority_epoch;
                let lease_id = deterministic_lease_id(
                    &campaign_id,
                    &state.authority_id,
                    fencing_token,
                    std::slice::from_ref(&step_id),
                )?;
                let attempt = state.steps[&step_id].attempt.saturating_add(1);
                let (input_digests, input_refs) = self.collect_step_inputs(step, &state).await?;
                let mut lease_step = BuildLeaseStep {
                    step_id: step_id.clone(),
                    attempt,
                    action_digest: step.action.action_digest()?,
                    input_digests,
                    requirements: step.requirements.clone(),
                };
                lease_step.normalize();
                let mut lease = BuildLease {
                    schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
                    lease_id: lease_id.clone(),
                    campaign_id: campaign_id.clone(),
                    plan_hash: runtime.plan.plan_hash.clone(),
                    graph_digest: runtime.graph.digest.clone(),
                    steps: vec![lease_step],
                    input_refs,
                    verification: runtime.plan.verification,
                    coordinator_node_id: self.coordinator_node_id,
                    builder_node_id: peer_node_id,
                    authority_id: state.authority_id.clone(),
                    authority_epoch,
                    authority_sequence,
                    fencing_token,
                    nonce: deterministic_nonce(
                        "build-lease",
                        &format!("{lease_id}:{fencing_token}:{}", now.timestamp()),
                    ),
                    issued_at: now,
                    expires_at: now
                        + chrono::Duration::seconds(
                            i64::try_from(runtime.plan.limits.lease_ttl_secs).unwrap_or(60),
                        ),
                    policy_constraints: BTreeMap::from([(
                        "origin".to_string(),
                        "claim".to_string(),
                    )]),
                    tenant: runtime.plan.authority.tenant.clone(),
                    trust_domain: runtime.plan.authority.trust_domain.clone(),
                    graph_ref: Some(graph_ref),
                    signature: None,
                };
                lease.sign(&self.keypair)?;
                state.issue_lease_batch(
                    lease_id.clone(),
                    vec![step_id.clone()],
                    self.coordinator_node_id,
                    peer_node_id,
                    authority_epoch,
                    authority_sequence,
                    fencing_token,
                    lease.expires_at,
                    now,
                )?;
                self.state_store.save(&state).await?;
                self.emit(BuildLifecycleEvent::LeaseIssued {
                    campaign_id,
                    lease_id,
                    step_ids: vec![step_id],
                    builder_node_id: peer_node_id,
                    fencing_token,
                    at: now,
                });
                let _ = candidate;
                return Ok(Some(lease));
            }
        }
        Ok(None)
    }

    /// Handles builder progress/heartbeat and grants bounded lease extension.
    pub async fn handle_progress(
        &self,
        progress: &BuildProgress,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        progress.verify(now)?;
        self.binding
            .check(progress.tenant.as_deref(), progress.trust_domain.as_deref())?;
        if progress.builder_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "progress builder does not match authenticated peer".into(),
            )));
        }
        self.replay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .check_and_record(progress.nonce, progress.expires_at, now)
            .map_err(|_| {
                NodError::policy(
                    "policy.replay",
                    "build progress nonce replay detected",
                    false,
                )
            })?;
        let _mutation = self.mutation.lock().await;
        let _guard = self.lock_campaign(&progress.campaign_id).await?;
        let mut state = self
            .state_store
            .load(&progress.campaign_id)
            .await?
            .ok_or_else(|| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "unknown campaign `{}`",
                    progress.campaign_id
                )))
            })?;
        if state.phase.is_terminal() {
            return Ok(());
        }
        let record = state
            .leases
            .iter()
            .find(|record| record.lease_id == progress.lease_id)
            .ok_or_else(|| {
                NodError::build(BuildError::LeaseConflict(format!(
                    "progress references unknown lease `{}`",
                    progress.lease_id
                )))
            })?;
        if record.fencing_token != progress.fencing_token
            || record.authority_epoch != progress.authority_epoch
            || record.authority_sequence != progress.authority_sequence
            || record.builder_node_id != peer_node_id
        {
            return Err(NodError::build(BuildError::StaleFencing(
                "progress carries stale fencing/epoch/sequence".into(),
            )));
        }
        if !record.status.is_active() {
            return Err(NodError::build(BuildError::LeaseConflict(
                "progress references an inactive lease".into(),
            )));
        }
        if progress.renew_requested {
            if let Some(requested) = progress.requested_expires_at {
                let max_ttl =
                    u64::try_from(nod_domain::build::lease::MAX_LEASE_TTL_SECS).unwrap_or(604800);
                let _ = state.extend_lease(
                    &progress.lease_id,
                    progress.fencing_token,
                    requested,
                    max_ttl.max(self.config.lease_ttl_secs),
                    now,
                );
            }
        }
        self.state_store.save(&state).await?;
        Ok(())
    }
}

#[async_trait]
impl BuildProtocolHandlerPort for BuildCampaignCoordinator {
    async fn handle_build_lease(
        &self,
        _lease: BuildLease,
        _peer_node_id: NodeId,
        _now: Timestamp,
    ) -> Result<BuildLeaseAck, NodError> {
        Err(NodError::build(BuildError::AdapterUnsupported(
            "coordinator does not accept coordinator lease offers".into(),
        )))
    }

    async fn handle_build_claim(
        &self,
        claim: BuildClaim,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<Option<BuildLease>, NodError> {
        self.handle_claim(&claim, peer_node_id, now).await
    }

    async fn handle_build_progress(
        &self,
        progress: BuildProgress,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.handle_progress(&progress, peer_node_id, now).await
    }

    async fn handle_build_cancel(
        &self,
        _cancel: BuildCancel,
        _peer_node_id: NodeId,
        _now: Timestamp,
    ) -> Result<(), NodError> {
        Err(NodError::build(BuildError::AdapterUnsupported(
            "coordinator does not accept coordinator cancellations".into(),
        )))
    }

    async fn handle_build_step_result(
        &self,
        result: BuildStepResult,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildStepResultAck, NodError> {
        result.verify_signature()?;
        result.verify_expiry(now)?;
        if result.builder_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "step result builder does not match authenticated peer".into(),
            )));
        }
        let campaign_id = result.campaign_id.clone().ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(
                "step result requires campaign_id".into(),
            ))
        })?;
        let runtime = self
            .runtimes
            .lock()
            .await
            .get(&campaign_id)
            .cloned()
            .ok_or_else(|| {
                NodError::build(BuildError::StateInconsistent(format!(
                    "campaign `{campaign_id}` is not loaded for result verification"
                )))
            })?;
        let _mutation = self.mutation.lock().await;
        let _guard = self.lock_campaign(&campaign_id).await?;
        let mut state = self.state_store.load(&campaign_id).await?.ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(format!(
                "campaign `{campaign_id}` is not persisted"
            )))
        })?;
        let applied = self
            .apply_result_with_state(
                &mut state,
                &campaign_id,
                &runtime.plan,
                &runtime.graph,
                &result,
                Some(peer_node_id),
                now,
            )
            .await?;
        self.state_store.save(&state).await?;
        Ok(applied.ack)
    }

    async fn handle_build_step_result_ack(
        &self,
        ack: BuildStepResultAck,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        ack.verify(now)?;
        if ack.coordinator_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "result ack coordinator does not match authenticated peer".into(),
            )));
        }
        Ok(())
    }
}

fn reference_gc_root_path(reference: &BuildContentRef) -> Option<String> {
    reference.native_locator().map(str::to_string)
}

fn pending_reference_gc_root_path(reference: &BuildContentRef) -> Option<String> {
    match reference {
        BuildContentRef::Artifact(artifact) => artifact.native_locator.clone(),
        BuildContentRef::StoreClosure(_) => None,
    }
}

fn campaign_id_for(
    plan: &BuildPlan,
    campaign_id: Option<&CampaignId>,
) -> Result<CampaignId, NodError> {
    match campaign_id {
        Some(id) => Ok(id.clone()),
        None => CampaignId::parse(&plan.plan_id).map_err(NodError::from),
    }
}

fn state_progress_signature(
    state: &BuildCampaignState,
) -> (BuildCampaignPhase, usize, Vec<String>, usize) {
    (
        state.phase,
        state.leases.len(),
        state
            .steps
            .values()
            .map(|step| format!("{}:{}", step.step_id, step.status.as_str()))
            .collect(),
        state.gc_root_leases.len(),
    )
}

fn select_candidate_for_batch(
    campaign_id: &CampaignId,
    plan: &BuildPlan,
    graph: &nod_domain::build::BuildGraph,
    state: &BuildCampaignState,
    step_ids: &[StepId],
    now: Timestamp,
) -> Result<Option<BuildCandidate>, NodError> {
    let _ = now;
    let mut steps = Vec::with_capacity(step_ids.len());
    for step_id in step_ids {
        let step = graph.step(step_id).ok_or_else(|| {
            NodError::build(BuildError::GraphInvalid(format!(
                "step `{step_id}` missing from graph"
            )))
        })?;
        steps.push(step);
    }
    let mut tried_nodes: BTreeSet<NodeId> = step_ids
        .iter()
        .filter_map(|step_id| state.steps.get(step_id))
        .flat_map(|step| step.attempts.iter())
        .filter(|attempt| {
            // Cancelled attempts (lease loss / authority takeover) do not
            // disqualify a builder: fencing makes the same builder eligible
            // again under the new epoch/token. Transient slot/quota
            // rejections also keep the candidate eligible; other rejections
            // and execution failures fail over to the next candidate.
            if matches!(
                attempt.status,
                nod_domain::build::BuildAttemptStatus::Cancelled
            ) {
                return false;
            }
            !matches!(
                attempt.status,
                nod_domain::build::BuildAttemptStatus::Rejected
            ) || !attempt.failure.as_ref().is_some_and(|failure| {
                matches!(
                    failure.code.as_str(),
                    "build.slot_exhausted" | "build.quota_exceeded"
                )
            })
        })
        .filter_map(|attempt| attempt.builder_node_id)
        .collect();
    for step_id in step_ids {
        if let Some(record) = state
            .steps
            .get(step_id)
            .and_then(|step| step.rebuild_verify.as_ref())
        {
            tried_nodes.insert(record.first_builder_node_id);
        }
    }
    let requested_slots = steps
        .iter()
        .map(|step| step.requirements.slots)
        .fold(0u32, u32::saturating_add);
    let active_slots = |node_id: NodeId| -> u32 {
        state
            .steps
            .values()
            .filter_map(|step| {
                let active = step.active_lease.as_ref()?;
                if active.builder_node_id != node_id {
                    return None;
                }
                graph
                    .step(&step.step_id)
                    .map(|graph_step| graph_step.requirements.slots)
            })
            .fold(0u32, u32::saturating_add)
    };
    let candidates: Vec<&BuildCandidate> = plan
        .candidates
        .iter()
        .filter(|candidate| {
            let Some(node_id) = candidate.node_id else {
                return false;
            };
            if tried_nodes.contains(&node_id) {
                return false;
            }
            steps.iter().all(|step| {
                candidate.supports_step(&plan.adapter_id, step, plan.verification)
                    && plan
                        .trust
                        .authorize_builder(candidate, plan.verification)
                        .is_ok()
            }) && requested_slots <= candidate.max_slots
        })
        .collect();
    // Prefer candidates with free advertised capacity so independent parallel
    // steps spread across builders deterministically. When every eligible
    // builder is at capacity, keep them eligible and let builder admission
    // reject transiently (slot/quota) instead of failing the step.
    let free: Vec<&BuildCandidate> = candidates
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.node_id.is_some_and(|node_id| {
                active_slots(node_id).saturating_add(requested_slots) <= candidate.max_slots
            })
        })
        .collect();
    let mut eligible = if free.is_empty() { candidates } else { free };
    if eligible.is_empty() {
        return Ok(None);
    }
    let joined = step_ids
        .iter()
        .map(StepId::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let attempt_text = state
        .steps
        .get(&step_ids[0])
        .map(|step| step.attempt.saturating_add(1).to_string())
        .unwrap_or_else(|| "1".into());
    let offset = (stable_seed(&[campaign_id.as_str(), &joined, &attempt_text])
        % eligible.len() as u64) as usize;
    eligible.rotate_left(offset);
    Ok(eligible.first().copied().cloned())
}

/// Summary of one persisted campaign for CLI/status DTOs.
pub fn campaign_summary(state: &BuildCampaignState) -> CampaignStatusSummary {
    CampaignStatusSummary {
        campaign_id: state.campaign_id.clone(),
        plan_hash: state.plan_hash.clone(),
        graph_digest: state.graph_digest.clone(),
        verification: state.verification,
        phase: state.phase,
        authority_id: state.authority_id.clone(),
        authority_epoch: state.authority_epoch,
        authority_sequence: state.authority_sequence,
        steps_total: state.steps.len(),
        status_counts: state.status_counts(),
        active_leases: state
            .leases
            .iter()
            .filter(|record| record.status.is_active())
            .count(),
        usage: state.usage.clone(),
        failure: state.failure.clone(),
        started_at: state.started_at,
        updated_at: state.updated_at,
        resume_count: state.resume.resume_count,
    }
}

/// Compact campaign status DTO (catalog output).
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct CampaignStatusSummary {
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Plan hash.
    pub plan_hash: BuildPlanHash,
    /// Graph digest.
    pub graph_digest: GraphDigest,
    /// Verification policy bound to the campaign.
    #[serde(default)]
    pub verification: VerificationMode,
    /// Current campaign phase.
    pub phase: BuildCampaignPhase,
    /// Authority identity.
    pub authority_id: AuthorityId,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Total step count.
    pub steps_total: usize,
    /// Counts by step status.
    pub status_counts: BTreeMap<String, usize>,
    /// Active lease count.
    pub active_leases: usize,
    /// Campaign usage counters.
    pub usage: BuildUsage,
    /// Terminal failure, when failed.
    #[serde(default)]
    pub failure: Option<BuildFailure>,
    /// Start time.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
    /// Resume count.
    pub resume_count: u32,
}

/// Lease ledger entry DTO for status/leases views.
#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct CampaignLeaseView {
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Covered step ids.
    pub step_ids: Vec<StepId>,
    /// Assigned builder node id.
    pub builder_node_id: NodeId,
    /// Fencing token.
    pub fencing_token: u64,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Lease status.
    pub status: BuildLeaseRecordStatus,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Bounded detail.
    #[serde(default)]
    pub detail: Option<String>,
}

impl CampaignLeaseView {
    /// Converts a ledger record into a status view.
    pub fn from_record(
        campaign_id: &CampaignId,
        record: &nod_domain::build::BuildLeaseRecord,
    ) -> Self {
        Self {
            campaign_id: campaign_id.clone(),
            lease_id: record.lease_id.clone(),
            step_ids: record.step_ids.clone(),
            builder_node_id: record.builder_node_id,
            fencing_token: record.fencing_token,
            authority_epoch: record.authority_epoch,
            authority_sequence: record.authority_sequence,
            status: record.status,
            issued_at: record.issued_at,
            expires_at: record.expires_at,
            detail: record.detail.clone(),
        }
    }
}
