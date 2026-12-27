//! Distributed build builder worker: admission, private write-ahead lease/
//! fencing state, local step execution and signed result publication.
//!
//! The worker is build-system agnostic: it composes the D1 `BuildSystemAdapter`
//! SPI with artifact transfer, policy, events, audit and usage ports.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use nod_domain::artifact::ArtifactCancellation;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::build::builder_state::{
    BuildBuilderState, LeaseAcceptOutcome, MAX_BUILDER_LEASE_HISTORY,
};
use nod_domain::build::descriptor::{
    AuthorityId, BuildSystemId, CampaignId, LeaseId, StepId, VerificationMode,
};
use nod_domain::build::error::{BuildError, BuildFailure};
use nod_domain::build::lease::{BuildLease, BuildLeaseIdentity};
use nod_domain::build::message::{BuildCancel, BuildLeaseAck, BuildStepResultAck};
use nod_domain::build::model::{
    BuildContentRef, BuildInput, BuildStepResult, BuildStepResultStatus, BuildUsage,
};
use nod_domain::build::{BuildConfig, BuilderLeaseStatus};
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{
    build_action, BuildAdapterRegistryPort, BuildBuilderStatePort, BuildContentTransferPort,
    BuildEventSinkPort, BuildInputArtifactMaterialization, BuildLifecycleEvent, BuildPolicyContext,
    BuildPolicyDecision, BuildPolicyPort, BuildProtocolHandlerPort, BuildStepExecutionRequest,
    BuildUsagePort, BuildUsageRecord,
};
use nod_domain::time::Timestamp;
use nod_domain::trust::MAX_CLOCK_SKEW_SECS;

const RESULT_MESSAGE_TTL_SECS: i64 = 300;

/// Optional expected tenant/trust-domain binding of this node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildNodeBinding {
    /// Configured tenant.
    pub tenant: Option<String>,
    /// Configured trust domain.
    pub trust_domain: Option<String>,
}

impl BuildNodeBinding {
    /// Checks a signed message's binding against this node's binding.
    pub fn check(
        &self,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
    ) -> Result<(), BuildError> {
        if self.tenant.as_deref() != tenant || self.trust_domain.as_deref() != trust_domain {
            return Err(BuildError::StateInconsistent(
                "build message tenant/trust-domain binding mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Builder worker runtime.
pub struct BuildBuilderWorker {
    builder_node_id: NodeId,
    keypair: Arc<NodeKeypair>,
    config: BuildConfig,
    binding: BuildNodeBinding,
    registry: Arc<dyn BuildAdapterRegistryPort>,
    artifacts: Arc<dyn BuildContentTransferPort>,
    state_store: Arc<dyn BuildBuilderStatePort>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    events: Option<Arc<dyn BuildEventSinkPort>>,
    usage: Option<Arc<dyn BuildUsagePort>>,
    audit: Option<Arc<dyn AuditStorePort>>,
    coordinator_allowlist: Vec<NodeId>,
    state: tokio::sync::Mutex<BuildBuilderState>,
    cancellations: tokio::sync::Mutex<BTreeMap<LeaseId, ArtifactCancellation>>,
}

/// Construction inputs for [`BuildBuilderWorker`].
pub struct BuildBuilderWorkerConfig {
    /// Builder node identity/signing key.
    pub keypair: Arc<NodeKeypair>,
    /// Node `[build]` configuration.
    pub config: BuildConfig,
    /// Expected tenant/trust-domain binding.
    pub binding: BuildNodeBinding,
    /// Optional explicit coordinator node allowlist (empty allows any
    /// authenticated coordinator subject to policy).
    pub coordinator_allowlist: Vec<NodeId>,
    /// Adapter registry with executor/verifier SPI implementations.
    pub registry: Arc<dyn BuildAdapterRegistryPort>,
    /// Artifact transfer/presence/GC-root adapter.
    pub artifacts: Arc<dyn BuildContentTransferPort>,
    /// Private builder state store.
    pub state_store: Arc<dyn BuildBuilderStatePort>,
    /// Optional policy hook.
    pub policy: Option<Arc<dyn BuildPolicyPort>>,
    /// Optional lifecycle event sink.
    pub events: Option<Arc<dyn BuildEventSinkPort>>,
    /// Optional usage/metering sink.
    pub usage: Option<Arc<dyn BuildUsagePort>>,
    /// Optional audit store.
    pub audit: Option<Arc<dyn AuditStorePort>>,
}

impl BuildBuilderWorker {
    /// Loads persisted builder state and constructs a worker.
    pub async fn new(input: BuildBuilderWorkerConfig) -> Result<Self, NodError> {
        let builder_node_id = input.keypair.node_id();
        let state = match input.state_store.load().await? {
            Some(state) => {
                if state.builder_node_id != builder_node_id {
                    return Err(NodError::build(BuildError::StateInconsistent(format!(
                        "persisted builder state belongs to node {}, not {}",
                        state.builder_node_id, builder_node_id
                    ))));
                }
                state
            }
            None => BuildBuilderState::new(builder_node_id),
        };
        state.validate().map_err(NodError::from)?;
        Ok(Self {
            builder_node_id,
            keypair: input.keypair,
            config: input.config,
            binding: input.binding,
            registry: input.registry,
            artifacts: input.artifacts,
            state_store: input.state_store,
            policy: input.policy,
            events: input.events,
            usage: input.usage,
            audit: input.audit,
            coordinator_allowlist: input.coordinator_allowlist,
            state: tokio::sync::Mutex::new(state),
            cancellations: tokio::sync::Mutex::new(BTreeMap::new()),
        })
    }

    /// Builder node identity.
    pub fn builder_node_id(&self) -> NodeId {
        self.builder_node_id
    }

    /// Returns a snapshot clone of private state (for status/tests).
    pub async fn state_snapshot(&self) -> BuildBuilderState {
        self.state.lock().await.clone()
    }

    /// Active builder slots.
    pub async fn active_slots(&self) -> u32 {
        self.state.lock().await.active_slots()
    }

    /// Recovers after a builder restart: expires out-of-date leases and marks
    /// interrupted active leases failed with signed results retained for
    /// idempotent resend.
    pub async fn recover_after_restart(&self, now: Timestamp) -> Result<Vec<LeaseId>, NodError> {
        let mut state = self.state.lock().await;
        let previous = state.clone();
        let _expired = state.expire_leases(now, MAX_CLOCK_SKEW_SECS)?;
        let active: Vec<(LeaseId, Vec<StepId>)> = state
            .leases
            .iter()
            .filter(|entry| entry.status.is_active())
            .map(|entry| {
                (
                    entry.lease.lease_id.clone(),
                    entry
                        .lease
                        .steps
                        .iter()
                        .map(|step| step.step_id.clone())
                        .collect(),
                )
            })
            .collect();
        let mut interrupted = Vec::new();
        for (lease_id, steps) in active {
            let lease = state
                .lease(&lease_id)
                .map(|entry| entry.lease.clone())
                .ok_or_else(|| {
                    NodError::build(BuildError::StateInconsistent(
                        "missing active lease during restart recovery".into(),
                    ))
                })?;
            for step_id in steps {
                let attempt = lease
                    .steps
                    .iter()
                    .find(|step| step.step_id == step_id)
                    .map(|step| step.attempt)
                    .unwrap_or(1);
                let result = self.build_terminal_result(
                    &lease,
                    &step_id,
                    attempt,
                    BuildStepResultStatus::Failed,
                    &BuildError::Cancelled("builder restarted before step completion".into()),
                    BuildUsage::default(),
                    now,
                )?;
                state.complete_result(result, now)?;
            }
            interrupted.push(lease_id);
        }
        // Revalidate unacknowledged succeeded outputs after restart: re-publish
        // serving publications when the local content is still complete, and
        // replace the retained result with a signed failed result when any
        // output path is gone/GC'd or no longer servable.
        let unacked: Vec<(BuildLease, BuildStepResult)> = state
            .leases
            .iter()
            .flat_map(|entry| {
                entry
                    .results
                    .iter()
                    .filter(|record| {
                        !record.acked && record.result.status == BuildStepResultStatus::Succeeded
                    })
                    .map(|record| (entry.lease.clone(), record.result.clone()))
            })
            .collect();
        let mut replaced: Vec<(LeaseId, StepId, u32, BuildStepResult)> = Vec::new();
        for (lease, result) in unacked {
            let mut unservable = false;
            for evidence in &result.outputs {
                match self.artifacts.has_reference(&evidence.reference).await {
                    Ok(true) => {
                        if let Err(error) = self.artifacts.publish_output(evidence).await {
                            tracing::warn!(
                                %error,
                                step = %result.step_id,
                                "unacked build output could not be republished after restart"
                            );
                            unservable = true;
                            break;
                        }
                    }
                    Ok(false) => {
                        unservable = true;
                        break;
                    }
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            step = %result.step_id,
                            "unacked build output reference could not be revalidated after restart"
                        );
                        unservable = true;
                        break;
                    }
                }
            }
            if unservable {
                let failed = self.build_terminal_result(
                    &lease,
                    &result.step_id,
                    result.attempt,
                    BuildStepResultStatus::Failed,
                    &BuildError::OutputCorrupt(
                        "unacknowledged build output is no longer present/servable after restart"
                            .into(),
                    ),
                    result.usage.clone(),
                    now,
                )?;
                for root_lease in &result.gc_root_leases {
                    let _ = self.artifacts.release_gc_roots(root_lease).await;
                }
                for evidence in &result.outputs {
                    let _ = self.artifacts.release_reference(&evidence.reference).await;
                }
                replaced.push((lease.lease_id, result.step_id, result.attempt, failed));
            }
        }
        for (lease_id, step_id, attempt, failed) in replaced {
            if let Some(entry) = state
                .leases
                .iter_mut()
                .find(|entry| entry.lease.lease_id == lease_id)
            {
                if let Some(record) = entry.results.iter_mut().find(|record| {
                    record.result.step_id == step_id && record.result.attempt == attempt
                }) {
                    record.result = failed;
                    record.acked = false;
                }
            }
        }
        state.prune(now);
        if let Err(error) = self.state_store.save(&state).await {
            *state = previous;
            return Err(error);
        }
        Ok(interrupted)
    }

    /// Signed completed results not yet acknowledged by their coordinator.
    pub async fn unacked_results(&self) -> Vec<BuildStepResult> {
        self.state.lock().await.unacked_results()
    }

    /// Resends retained unacknowledged signed results through `transport`.
    pub async fn resend_unacked(
        &self,
        transport: &dyn nod_domain::ports::build::BuildTransportPort,
        now: Timestamp,
    ) -> Result<usize, NodError> {
        let results = self.unacked_results().await;
        let count = results.len();
        for result in results {
            if let Some(coordinator) = self.find_coordinator_for_result(&result).await {
                match transport.send_step_result(coordinator, &result).await {
                    Ok(ack) => {
                        self.mark_result_acked(&ack, now).await?;
                    }
                    Err(error) => {
                        tracing::debug!(%error, "unacked build result resend failed");
                    }
                }
            }
        }
        Ok(count)
    }

    async fn find_coordinator_for_result(&self, result: &BuildStepResult) -> Option<NodeId> {
        let Some(lease_id) = &result.lease_id else {
            return None;
        };
        let state = self.state.lock().await;
        state
            .lease(lease_id)
            .map(|entry| entry.lease.coordinator_node_id)
    }

    /// Handles an incoming lease: verifies signature/binding/peer authority,
    /// policy, disk/quota/slot admission, persists write-ahead state and
    /// returns a signed acknowledgement.
    pub async fn handle_lease(
        &self,
        lease: BuildLease,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildLeaseAck, NodError> {
        lease.verify(now)?;
        self.binding
            .check(lease.tenant.as_deref(), lease.trust_domain.as_deref())?;
        if lease.coordinator_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "lease coordinator does not match the authenticated peer".into(),
            )));
        }
        if lease.builder_node_id != self.builder_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "lease targets another builder node".into(),
            )));
        }
        if !self.coordinator_allowlist.is_empty()
            && !self.coordinator_allowlist.contains(&peer_node_id)
        {
            return Err(NodError::build(BuildError::BuilderUntrusted(format!(
                "coordinator `{peer_node_id}` is not in the builder's explicit coordinator allowlist"
            ))));
        }
        self.authorize(
            build_action::LEASE,
            Some(&lease),
            &lease.coordinator_node_id,
            now,
        )
        .await?;

        // Disk preflight before mutating state.
        let available = self.artifacts.available_bytes().await?;
        if available < self.config.min_free_bytes {
            return self
                .rejected_ack(
                    &lease,
                    &BuildError::DiskFull(format!(
                        "builder has {available} bytes free, below minimum {}",
                        self.config.min_free_bytes
                    )),
                    now,
                    Some(peer_node_id),
                )
                .await;
        }

        let mut state = self.state.lock().await;
        let outcome = match state.validate_lease_admission(&lease, now) {
            Ok(outcome) => outcome,
            Err(error) => {
                return self
                    .rejected_ack_locked(&state, &lease, &error, now, Some(peer_node_id))
                    .await;
            }
        };
        if outcome == LeaseAcceptOutcome::Duplicate {
            let queued = state
                .lease(&lease.lease_id)
                .is_some_and(|entry| entry.status.is_active());
            let ack = self.build_ack(&lease, true, queued, None, None, now)?;
            self.emit(BuildLifecycleEvent::LeaseAccepted {
                campaign_id: lease.campaign_id.clone(),
                lease_id: lease.lease_id.clone(),
                fencing_token: lease.fencing_token,
                at: now,
            });
            return Ok(ack);
        }

        // Global slot and per-coordinator quota admission.
        let requested: u32 = lease
            .steps
            .iter()
            .map(|step| step.requirements.slots)
            .fold(0u32, |sum, slots| sum.saturating_add(slots));
        let active = state.active_slots();
        let quota_grant = if self.config.coordinator_quotas.is_empty() {
            None
        } else {
            let keys = self.quota_keys(&lease);
            let quota = keys
                .iter()
                .find_map(|key| self.config.coordinator_quota(key));
            let Some(quota) = quota else {
                let error = BuildError::QuotaExceeded(
                    "coordinator has no explicit builder quota grant".into(),
                );
                return self
                    .rejected_ack_locked(&state, &lease, &error, now, Some(peer_node_id))
                    .await;
            };
            Some(quota)
        };
        if active.saturating_add(requested) > self.config.slots {
            let error = BuildError::SlotExhausted(format!(
                "builder slots exhausted: {active} active + {requested} requested > {}",
                self.config.slots
            ));
            return self
                .rejected_ack_locked(&state, &lease, &error, now, Some(peer_node_id))
                .await;
        }
        if let Some(quota) = quota_grant {
            let used = state.coordinator_active_slots(lease.coordinator_node_id);
            if used.saturating_add(requested) > quota {
                let error = BuildError::QuotaExceeded(format!(
                    "coordinator quota exceeded: {used} active + {requested} requested > {quota}"
                ));
                return self
                    .rejected_ack_locked(&state, &lease, &error, now, Some(peer_node_id))
                    .await;
            }
            // Federated fairness: an idle granted coordinator keeps a
            // one-slot reservation when enough global slots exist. A busy
            // coordinator cannot starve another grant holder.
            if let Some(reserved_for) = self.fairness_reservation(&lease, &state) {
                if active.saturating_add(requested).saturating_add(1) > self.config.slots {
                    let error = BuildError::SlotExhausted(format!(
                        "builder capacity is reserved for federated coordinator `{reserved_for}`"
                    ));
                    return self
                        .rejected_ack_locked(&state, &lease, &error, now, Some(peer_node_id))
                        .await;
                }
            }
        }

        let previous = state.clone();
        let accepted = state.accept_lease(lease.clone(), now)?;
        debug_assert_eq!(accepted, LeaseAcceptOutcome::Applied);
        // Write-ahead persistence MUST succeed before acknowledging. A failed
        // save must not leave the in-memory lease consuming slots/replay state.
        if let Err(error) = self.state_store.save(&state).await {
            *state = previous;
            return Err(error);
        }
        let cancellation = ArtifactCancellation::new();
        self.cancellations
            .lock()
            .await
            .insert(lease.lease_id.clone(), cancellation);
        let ack = self.build_ack(&lease, true, true, None, None, now)?;
        drop(state);
        self.emit(BuildLifecycleEvent::LeaseAccepted {
            campaign_id: lease.campaign_id.clone(),
            lease_id: lease.lease_id.clone(),
            fencing_token: lease.fencing_token,
            at: now,
        });
        self.audit_lease("accepted", &lease, now);
        Ok(ack)
    }

    async fn rejected_ack(
        &self,
        lease: &BuildLease,
        error: &BuildError,
        now: Timestamp,
        peer: Option<NodeId>,
    ) -> Result<BuildLeaseAck, NodError> {
        let state = self.state.lock().await;
        self.rejected_ack_locked(&state, lease, error, now, peer)
            .await
    }

    async fn rejected_ack_locked(
        &self,
        _state: &BuildBuilderState,
        lease: &BuildLease,
        error: &BuildError,
        now: Timestamp,
        _peer: Option<NodeId>,
    ) -> Result<BuildLeaseAck, NodError> {
        let ack = self.build_ack(
            lease,
            false,
            false,
            Some(error.code().to_string()),
            Some(error.detail().to_string()),
            now,
        )?;
        self.emit(BuildLifecycleEvent::LeaseRejected {
            campaign_id: lease.campaign_id.clone(),
            lease_id: lease.lease_id.clone(),
            detail: Some(error.detail().to_string()),
            at: now,
        });
        self.audit_lease("rejected", lease, now);
        Ok(ack)
    }

    fn build_ack(
        &self,
        lease: &BuildLease,
        accepted: bool,
        queued: bool,
        reason_code: Option<String>,
        reason: Option<String>,
        now: Timestamp,
    ) -> Result<BuildLeaseAck, BuildError> {
        let mut ack = BuildLeaseAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: lease.campaign_id.clone(),
            lease_id: lease.lease_id.clone(),
            builder_node_id: self.builder_node_id,
            fencing_token: lease.fencing_token,
            authority_id: lease.authority_id.clone(),
            authority_epoch: lease.authority_epoch,
            authority_sequence: lease.authority_sequence,
            accepted,
            queued,
            reason_code,
            reason,
            renewed_expires_at: None,
            tenant: lease.tenant.clone(),
            trust_domain: lease.trust_domain.clone(),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(RESULT_MESSAGE_TTL_SECS),
            nonce: deterministic_nonce(
                "lease-ack",
                &format!(
                    "{}:{}:{}",
                    lease.lease_id,
                    lease.fencing_token,
                    now.timestamp()
                ),
            ),
            signature: None,
        };
        ack.sign(&self.keypair)?;
        Ok(ack)
    }

    async fn authorize(
        &self,
        action: &str,
        lease: Option<&BuildLease>,
        actor_node: &NodeId,
        _now: Timestamp,
    ) -> Result<(), NodError> {
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        let context = BuildPolicyContext {
            action: action.to_string(),
            campaign_id: lease.map(|lease| lease.campaign_id.clone()),
            plan_hash: lease.map(|lease| lease.plan_hash.clone()),
            adapter_id: None,
            verification: lease.map(|lease| lease.verification),
            authority: lease.map(|lease| nod_domain::build::BuildAuthorityPolicy {
                authority_id: lease.authority_id.clone(),
                scope: Vec::new(),
                tenant: lease.tenant.clone(),
                trust_domain: lease.trust_domain.clone(),
            }),
            builder_node_id: Some(self.builder_node_id),
            actor: Some(format!("node:{}", actor_node.to_hex())),
        };
        context.validate()?;
        match policy.authorize(&context).await? {
            BuildPolicyDecision::Allow => Ok(()),
            BuildPolicyDecision::RequireApproval => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: action.to_string(),
                    detail: "approval required".into(),
                    at: nod_domain::time::now(),
                });
                Err(NodError::build(BuildError::ApprovalRequired(
                    "builder policy requires an approval bound to the plan hash".into(),
                )))
            }
            BuildPolicyDecision::Deny { detail } => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: action.to_string(),
                    detail: detail.clone(),
                    at: nod_domain::time::now(),
                });
                Err(NodError::build(BuildError::PolicyDenied(detail)))
            }
        }
    }

    fn quota_keys(&self, lease: &BuildLease) -> Vec<String> {
        vec![
            format!("node:{}", lease.coordinator_node_id.to_hex()),
            format!("authority:{}", lease.authority_id),
            lease.authority_id.to_string(),
            lease.coordinator_node_id.to_hex(),
        ]
    }

    /// Returns the first idle granted coordinator key that should keep a
    /// one-slot fairness reservation from this lease, if reservations are
    /// feasible for the configured grant count.
    fn fairness_reservation(
        &self,
        lease: &BuildLease,
        state: &BuildBuilderState,
    ) -> Option<String> {
        if self.config.coordinator_quotas.len() <= 1
            || self.config.slots < self.config.coordinator_quotas.len() as u32
        {
            return None;
        }
        let own_keys = self.quota_keys(lease);
        let active_keys: Vec<Vec<String>> = state
            .leases
            .iter()
            .filter(|entry| entry.status.is_active())
            .map(|entry| self.quota_keys(&entry.lease))
            .collect();
        for key in self.config.coordinator_quotas.keys() {
            if own_keys.contains(key) || active_keys.iter().any(|keys| keys.contains(key)) {
                continue;
            }
            return Some(key.clone());
        }
        None
    }

    /// Executes all steps of an accepted lease using the adapter executor,
    /// publishes outputs and persists signed terminal results write-ahead.
    pub async fn execute_lease(
        &self,
        lease_id: &LeaseId,
        now: Timestamp,
    ) -> Result<Vec<BuildStepResult>, NodError> {
        let lease = {
            let mut state = self.state.lock().await;
            let entry = state
                .lease(lease_id)
                .ok_or_else(|| {
                    NodError::build(BuildError::LeaseConflict(format!(
                        "unknown builder lease `{lease_id}`"
                    )))
                })?
                .clone();
            if entry.status == BuilderLeaseStatus::Cancelled {
                return Err(NodError::build(BuildError::Cancelled(
                    "lease was cancelled before execution".into(),
                )));
            }
            if entry.status != BuilderLeaseStatus::Running {
                if !entry.status.is_active() {
                    return Err(NodError::build(BuildError::StateInconsistent(format!(
                        "lease `{lease_id}` is not active"
                    ))));
                }
                let previous = state.clone();
                state.mark_running(lease_id, now)?;
                if let Err(error) = self.state_store.save(&state).await {
                    *state = previous;
                    return Err(error);
                }
            }
            entry.lease
        };
        let cancellation = {
            let mut cancellations = self.cancellations.lock().await;
            cancellations
                .entry(lease_id.clone())
                .or_insert_with(ArtifactCancellation::new)
                .clone()
        };
        let graph = self
            .artifacts
            .fetch_graph(&lease.graph_digest, lease.graph_ref.as_ref())
            .await?;
        let mut results = Vec::with_capacity(lease.steps.len());
        for lease_step in &lease.steps {
            if cancellation.is_cancelled() {
                return Err(NodError::build(BuildError::Cancelled(
                    "builder execution cancelled".into(),
                )));
            }
            let step = graph.step(&lease_step.step_id).ok_or_else(|| {
                NodError::build(BuildError::GraphInvalid(format!(
                    "lease step `{}` is missing from graph {}",
                    lease_step.step_id, lease.graph_digest
                )))
            })?;
            let action_digest = step.action.action_digest()?;
            if action_digest != lease_step.action_digest {
                return Err(NodError::build(BuildError::GraphInvalid(format!(
                    "lease step `{}` action digest does not match graph step",
                    lease_step.step_id
                ))));
            }
            self.emit(BuildLifecycleEvent::StepRunning {
                campaign_id: lease.campaign_id.clone(),
                step_id: lease_step.step_id.clone(),
                lease_id: lease.lease_id.clone(),
                fencing_token: lease.fencing_token,
                at: now,
            });
            // Materialize content references (store closure delta pull or
            // generic artifact blob fetch) before executor side effects.
            let mut input_refs: Vec<BuildContentRef> = lease.input_refs.clone();
            for input in &step.inputs {
                if let BuildInput::Artifact(artifact) = input {
                    input_refs.push(BuildContentRef::Artifact(artifact.clone()));
                }
            }
            input_refs.iter_mut().for_each(BuildContentRef::normalize);
            input_refs.sort();
            input_refs.dedup();
            let mut materializations = Vec::with_capacity(input_refs.len());
            let mut bytes_in = 0u64;
            let mut input_failure: Option<BuildError> = None;
            for reference in &input_refs {
                match self.artifacts.has_reference(reference).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::debug!(
                            "build input is not materialized locally; fetching before execution"
                        );
                        match self.artifacts.materialize_reference(reference).await {
                            Ok(bytes) => bytes_in = bytes_in.saturating_add(bytes),
                            Err(error) => {
                                input_failure =
                                    Some(BuildError::InputUnavailable(error.to_string()));
                                break;
                            }
                        }
                        match self.artifacts.has_reference(reference).await {
                            Ok(true) => {}
                            Ok(false) => {
                                input_failure = Some(BuildError::InputUnavailable(
                                    "input reference is still absent after materialization".into(),
                                ));
                                break;
                            }
                            Err(error) => {
                                input_failure =
                                    Some(BuildError::InputUnavailable(error.to_string()));
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        input_failure = Some(BuildError::InputUnavailable(error.to_string()));
                        break;
                    }
                }
                materializations.push(BuildInputArtifactMaterialization {
                    reference: reference.clone(),
                    manifest: None,
                    manifest_hash: None,
                    source: None,
                });
            }
            if let Some(build_error) = input_failure {
                let result = self.build_terminal_result(
                    &lease,
                    &lease_step.step_id,
                    lease_step.attempt,
                    BuildStepResultStatus::Failed,
                    &build_error,
                    BuildUsage {
                        attempts: 1,
                        bytes_in,
                        ..BuildUsage::default()
                    },
                    now,
                )?;
                self.persist_result(result.clone(), now).await?;
                results.push(result);
                continue;
            }
            let executor = self.registry.executor(&step.action.adapter_id)?;
            let request = BuildStepExecutionRequest {
                step: step.clone(),
                graph_digest: lease.graph_digest.clone(),
                plan_hash: Some(lease.plan_hash.clone()),
                campaign_id: Some(lease.campaign_id.clone()),
                source: graph.source.clone(),
                adapter_id: graph.adapter_id.clone(),
                verification: lease.verification,
                builder_node_id: self.builder_node_id,
                lease: Some(BuildLeaseIdentity::from_lease(&lease)),
                attempt: lease_step.attempt,
                timeout_ms: Some(self.config.step_timeout_secs.saturating_mul(1000)),
                cancellation: cancellation.clone(),
                config: nod_domain::ports::build::BuildPlannerConfig::empty(),
                input_artifacts: materializations,
            };
            request.validate()?;
            let mut result = match executor.execute(&request).await {
                Ok(mut result) => {
                    // Stamp authoritative lease/authority/binding fields and
                    // sign the final result with the builder key.
                    result.campaign_id = Some(lease.campaign_id.clone());
                    result.plan_hash = Some(lease.plan_hash.clone());
                    result.lease_id = Some(lease.lease_id.clone());
                    result.fencing_token = Some(lease.fencing_token);
                    result.authority_id = Some(lease.authority_id.clone());
                    result.authority_epoch = Some(lease.authority_epoch);
                    result.authority_sequence = Some(lease.authority_sequence);
                    result.tenant = lease.tenant.clone();
                    result.trust_domain = lease.trust_domain.clone();
                    result.builder_node_id = self.builder_node_id;
                    result.attempt = lease_step.attempt;
                    result.completed_at = now;
                    result.nonce = Some(deterministic_nonce(
                        "step-result",
                        &format!(
                            "{}:{}:{}:{}",
                            lease.lease_id,
                            lease_step.step_id,
                            lease_step.attempt,
                            now.timestamp()
                        ),
                    ));
                    result.expires_at =
                        Some(now + chrono::Duration::seconds(RESULT_MESSAGE_TTL_SECS));
                    if result.status == BuildStepResultStatus::Succeeded {
                        let mut published = 0u64;
                        for evidence in &mut result.outputs {
                            evidence.provenance.builder_node_id = self.builder_node_id;
                            evidence.provenance.lease_id = Some(lease.lease_id.clone());
                            evidence.provenance.fencing_token = Some(lease.fencing_token);
                            evidence.normalize();
                            match self.artifacts.publish_output(evidence).await {
                                Ok(bytes) => {
                                    published = published.saturating_add(bytes);
                                }
                                Err(error) => {
                                    result.status = BuildStepResultStatus::Failed;
                                    result.outputs.clear();
                                    let build_error = match error {
                                        NodError::Build(
                                            build_error @ (BuildError::VerificationFailed(_)
                                            | BuildError::InputUntrusted(_)),
                                        ) => build_error,
                                        other => BuildError::OutputCorrupt(other.to_string()),
                                    };
                                    result.failure = Some(BuildFailure::from_error(&build_error));
                                    break;
                                }
                            }
                        }
                        result.usage.bytes_out = result.usage.bytes_out.max(published);
                    }
                    result.builder_signature = None;
                    result.sign(&self.keypair)?;
                    result
                }
                Err(error) => {
                    let build_error = match error {
                        NodError::Build(error) => error,
                        other => BuildError::ExecutionFailed(other.to_string()),
                    };
                    self.build_terminal_result(
                        &lease,
                        &lease_step.step_id,
                        lease_step.attempt,
                        BuildStepResultStatus::Failed,
                        &build_error,
                        BuildUsage {
                            attempts: 1,
                            bytes_in,
                            ..BuildUsage::default()
                        },
                        now,
                    )?
                }
            };
            if cancellation.is_cancelled() {
                result.status = BuildStepResultStatus::Cancelled;
                result.outputs.clear();
                result.failure = Some(BuildFailure::from_error(&BuildError::Cancelled(
                    "builder execution cancelled".into(),
                )));
                result.builder_signature = None;
                result.sign(&self.keypair)?;
            }
            result.validate()?;
            self.persist_result(result.clone(), now).await?;
            self.record_usage(&lease, &result, now);
            match result.status {
                BuildStepResultStatus::Succeeded => {
                    self.emit(BuildLifecycleEvent::StepCompleted {
                        campaign_id: lease.campaign_id.clone(),
                        step_id: lease_step.step_id.clone(),
                        at: now,
                    });
                }
                _ => {
                    if let Some(failure) = &result.failure {
                        self.emit(BuildLifecycleEvent::StepFailed {
                            campaign_id: lease.campaign_id.clone(),
                            step_id: lease_step.step_id.clone(),
                            failure: failure.clone(),
                            at: now,
                        });
                    }
                }
            }
            results.push(result);
        }
        self.cancellations.lock().await.remove(lease_id);
        Ok(results)
    }

    /// Produces and persists signed terminal failure results for any steps of
    /// an active lease whose execution failed before producing a result.
    ///
    /// This keeps builder slot/quota accounting deterministic: a failed
    /// execution transitions the lease to terminal and lets the coordinator
    /// retry promptly instead of leaving the lease active until expiry.
    pub async fn fail_lease_execution(
        &self,
        lease_id: &LeaseId,
        error: &NodError,
        now: Timestamp,
    ) -> Result<Vec<BuildStepResult>, NodError> {
        let (lease, completed) = {
            let state = self.state.lock().await;
            let Some(entry) = state.lease(lease_id) else {
                return Ok(Vec::new());
            };
            if !entry.status.is_active() {
                return Ok(Vec::new());
            }
            let completed: BTreeSet<StepId> = entry
                .results
                .iter()
                .map(|record| record.result.step_id.clone())
                .collect();
            (entry.lease.clone(), completed)
        };
        let build_error = match error {
            NodError::Build(build_error) => build_error.clone(),
            other => BuildError::ExecutionFailed(other.to_string()),
        };
        let mut results = Vec::new();
        for lease_step in &lease.steps {
            if completed.contains(&lease_step.step_id) {
                continue;
            }
            let result = self.build_terminal_result(
                &lease,
                &lease_step.step_id,
                lease_step.attempt,
                BuildStepResultStatus::Failed,
                &build_error,
                BuildUsage::default(),
                now,
            )?;
            self.persist_result(result.clone(), now).await?;
            self.record_usage(&lease, &result, now);
            self.emit(BuildLifecycleEvent::StepFailed {
                campaign_id: lease.campaign_id.clone(),
                step_id: lease_step.step_id.clone(),
                failure: BuildFailure::from_error(&build_error),
                at: now,
            });
            results.push(result);
        }
        self.cancellations.lock().await.remove(lease_id);
        Ok(results)
    }

    async fn persist_result(
        &self,
        result: BuildStepResult,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let mut state = self.state.lock().await;
        let previous = state.clone();
        state.complete_result(result, now)?;
        if let Err(error) = self.state_store.save(&state).await {
            *state = previous;
            return Err(error);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_terminal_result(
        &self,
        lease: &BuildLease,
        step_id: &StepId,
        attempt: u32,
        status: BuildStepResultStatus,
        error: &BuildError,
        usage: BuildUsage,
        now: Timestamp,
    ) -> Result<BuildStepResult, NodError> {
        let mut result = BuildStepResult::failed(
            lease.graph_digest.clone(),
            step_id.clone(),
            attempt,
            self.builder_node_id,
            status,
            error,
            usage,
        );
        result.campaign_id = Some(lease.campaign_id.clone());
        result.plan_hash = Some(lease.plan_hash.clone());
        result.lease_id = Some(lease.lease_id.clone());
        result.fencing_token = Some(lease.fencing_token);
        result.authority_id = Some(lease.authority_id.clone());
        result.authority_epoch = Some(lease.authority_epoch);
        result.authority_sequence = Some(lease.authority_sequence);
        result.tenant = lease.tenant.clone();
        result.trust_domain = lease.trust_domain.clone();
        result.completed_at = now;
        result.nonce = Some(deterministic_nonce(
            "step-result",
            &format!(
                "{}:{}:{}:{}:failed",
                lease.lease_id,
                step_id,
                attempt,
                now.timestamp()
            ),
        ));
        result.expires_at = Some(now + chrono::Duration::seconds(RESULT_MESSAGE_TTL_SECS));
        result.sign(&self.keypair)?;
        Ok(result)
    }

    fn record_usage(&self, lease: &BuildLease, result: &BuildStepResult, now: Timestamp) {
        let Some(usage) = &self.usage else {
            return;
        };
        let record = BuildUsageRecord {
            campaign_id: lease.campaign_id.clone(),
            step_id: Some(result.step_id.clone()),
            builder_node_id: Some(self.builder_node_id),
            lease_id: Some(lease.lease_id.clone()),
            attempt: Some(result.attempt),
            usage: result.usage.clone(),
            recorded_at: now,
        };
        if let Err(error) = usage.record_usage(&record) {
            tracing::warn!(%error, "failed to record build usage");
        }
    }

    /// Handles coordinator cancellation best-effort.
    pub async fn handle_cancel(
        &self,
        cancel: &BuildCancel,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        cancel.verify(now)?;
        self.binding
            .check(cancel.tenant.as_deref(), cancel.trust_domain.as_deref())?;
        if cancel.coordinator_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "cancel coordinator does not match authenticated peer".into(),
            )));
        }
        let mut state = self.state.lock().await;
        let entry = state
            .lease(&cancel.lease_id)
            .ok_or_else(|| {
                NodError::build(BuildError::LeaseConflict(format!(
                    "cancel references unknown lease `{}`",
                    cancel.lease_id
                )))
            })?
            .clone();
        if entry.lease.coordinator_node_id != cancel.coordinator_node_id
            || entry.lease.campaign_id != cancel.campaign_id
        {
            return Err(NodError::build(BuildError::LeaseConflict(
                "cancel lease/campaign/coordinator mismatch".into(),
            )));
        }
        if entry.lease.authority_id != cancel.authority_id
            || entry.lease.authority_epoch != cancel.authority_epoch
            || entry.lease.authority_sequence != cancel.authority_sequence
            || entry.lease.fencing_token != cancel.fencing_token
        {
            return Err(NodError::build(BuildError::StaleFencing(
                "cancel does not match the active lease fencing tuple".into(),
            )));
        }
        let previous = state.clone();
        state.cancel_lease(
            &cancel.lease_id,
            cancel.fencing_token,
            now,
            Some(cancel.reason.clone()),
        )?;
        if let Err(error) = self.state_store.save(&state).await {
            *state = previous;
            return Err(error);
        }
        drop(state);
        if let Some(token) = self.cancellations.lock().await.get(&cancel.lease_id) {
            token.cancel();
        }
        self.emit(BuildLifecycleEvent::LeaseCancelled {
            campaign_id: cancel.campaign_id.clone(),
            lease_id: cancel.lease_id.clone(),
            fencing_token: cancel.fencing_token,
            at: now,
        });
        self.audit_lease("cancelled", &entry.lease, now);
        Ok(())
    }

    /// Handles a coordinator result acknowledgement, marking the retained
    /// result acknowledged and pruning history.
    pub async fn handle_result_ack(
        &self,
        ack: &BuildStepResultAck,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        ack.verify(now)?;
        self.binding
            .check(ack.tenant.as_deref(), ack.trust_domain.as_deref())?;
        if ack.coordinator_node_id != peer_node_id {
            return Err(NodError::build(BuildError::LeaseConflict(
                "result ack coordinator does not match authenticated peer".into(),
            )));
        }
        self.apply_result_ack(ack, now).await
    }

    async fn apply_result_ack(
        &self,
        ack: &BuildStepResultAck,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let Some(fencing_token) = ack.fencing_token else {
            return Err(NodError::build(BuildError::StateInconsistent(
                "result ack requires fencing_token".into(),
            )));
        };
        let lease_id = ack.lease_id.clone().ok_or_else(|| {
            NodError::build(BuildError::StateInconsistent(
                "result ack requires lease_id".into(),
            ))
        })?;
        let mut state = self.state.lock().await;
        let previous = state.clone();
        let record = state
            .lease(&lease_id)
            .and_then(|entry| {
                entry.results.iter().find(|record| {
                    record.result.step_id == ack.step_id && record.result.attempt == ack.attempt
                })
            })
            .cloned()
            .ok_or_else(|| {
                NodError::build(BuildError::LeaseConflict(format!(
                    "no retained result for step `{}` attempt {}",
                    ack.step_id, ack.attempt
                )))
            })?;
        if state
            .lease(&lease_id)
            .is_some_and(|entry| entry.lease.fencing_token != fencing_token)
        {
            return Err(NodError::build(BuildError::StaleFencing(format!(
                "result ack for lease `{lease_id}` carries stale fencing token"
            ))));
        }
        if record.acked && !ack.retain_outputs {
            return Ok(());
        }
        if ack.retain_outputs {
            // Keep the result unacknowledged so the builder retains its GC-root
            // leases and resends it; a later terminal ack releases it.
            return Ok(());
        }
        state.mark_result_acked(&lease_id, &ack.step_id, ack.attempt, fencing_token, now)?;
        if let Err(error) = self.state_store.save(&state).await {
            *state = previous;
            return Err(error);
        }
        drop(state);
        for lease in &record.result.gc_root_leases {
            let _ = self.artifacts.release_gc_roots(lease).await;
        }
        if !ack.accepted {
            // Accepted outputs stay published for downstream consumers until
            // the configured publication TTL; rejected results are never
            // consumed and can release their serving references immediately.
            for evidence in &record.result.outputs {
                let _ = self.artifacts.release_reference(&evidence.reference).await;
            }
        }
        Ok(())
    }

    async fn mark_result_acked(
        &self,
        ack: &BuildStepResultAck,
        now: Timestamp,
    ) -> Result<(), NodError> {
        if ack.fencing_token.is_none() || ack.lease_id.is_none() {
            return Ok(());
        }
        self.apply_result_ack(ack, now).await
    }

    /// Builds and sends a signed pull-mode claim to `coordinator`, accepting
    /// any offered lease.
    pub async fn claim_work(
        &self,
        coordinator: NodeId,
        transport: &dyn nod_domain::ports::build::BuildTransportPort,
        now: Timestamp,
    ) -> Result<Option<BuildLeaseAck>, NodError> {
        let state = self.state.lock().await;
        let available = self
            .config
            .slots
            .saturating_sub(state.active_slots())
            .max(1);
        let verification_modes =
            if self.config.default_verification == VerificationMode::TrustedBuilder {
                vec![VerificationMode::TrustedBuilder]
            } else {
                vec![self.config.default_verification]
            };
        drop(state);
        let mut claim = nod_domain::build::BuildClaim {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            claim_id: format!(
                "claim-{}",
                deterministic_nonce("claim", &now.to_string()).to_hex()
            ),
            builder_node_id: self.builder_node_id,
            available_slots: available,
            adapters: self.config.adapters.clone(),
            platforms: Vec::new(),
            features: Vec::new(),
            verification_modes,
            tenant: self.binding.tenant.clone(),
            trust_domain: self.binding.trust_domain.clone(),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(60),
            nonce: deterministic_nonce("claim-nonce", &now.to_string()),
            signature: None,
        };
        claim.sign(&self.keypair)?;
        let Some(lease) = transport.send_claim(coordinator, &claim).await? else {
            return Ok(None);
        };
        Ok(Some(self.handle_lease(lease, coordinator, now).await?))
    }

    fn emit(&self, event: BuildLifecycleEvent) {
        if let Some(sink) = &self.events {
            let _ = event.validate();
            sink.emit(&event);
        }
    }

    fn audit_lease(&self, outcome: &str, lease: &BuildLease, now: Timestamp) {
        let Some(store) = &self.audit else {
            return;
        };
        let entry = AuditEntry::at(now, "build-builder", AuditOperation::build(), outcome)
            .with_capability("build.execute")
            .with_plan_hash(lease.plan_hash.as_str())
            .with_executor(format!("node:{}", self.builder_node_id.to_hex()))
            .with_detail(format!(
                "lease={} campaign={} fence={}",
                lease.lease_id, lease.campaign_id, lease.fencing_token
            ));
        // AuditStorePort is async; log failures without blocking the builder.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let store = store.clone();
            handle.spawn(async move {
                if let Err(error) = store.record(entry).await {
                    tracing::warn!(%error, "failed to record build audit entry");
                }
            });
        }
    }
}

#[async_trait]
impl BuildProtocolHandlerPort for BuildBuilderWorker {
    async fn handle_build_lease(
        &self,
        lease: BuildLease,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildLeaseAck, NodError> {
        self.handle_lease(lease, peer_node_id, now).await
    }

    async fn handle_build_claim(
        &self,
        _claim: nod_domain::build::BuildClaim,
        _peer_node_id: NodeId,
        _now: Timestamp,
    ) -> Result<Option<BuildLease>, NodError> {
        Err(NodError::build(BuildError::AdapterUnsupported(
            "builder worker does not serve coordinator claims".into(),
        )))
    }

    async fn handle_build_progress(
        &self,
        _progress: nod_domain::build::BuildProgress,
        _peer_node_id: NodeId,
        _now: Timestamp,
    ) -> Result<(), NodError> {
        Err(NodError::build(BuildError::AdapterUnsupported(
            "builder worker does not coordinate progress".into(),
        )))
    }

    async fn handle_build_cancel(
        &self,
        cancel: BuildCancel,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.handle_cancel(&cancel, peer_node_id, now).await
    }

    async fn handle_build_step_result(
        &self,
        _result: BuildStepResult,
        _peer_node_id: NodeId,
        _now: Timestamp,
    ) -> Result<BuildStepResultAck, NodError> {
        Err(NodError::build(BuildError::AdapterUnsupported(
            "builder worker does not coordinate step results".into(),
        )))
    }

    async fn handle_build_step_result_ack(
        &self,
        ack: BuildStepResultAck,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.handle_result_ack(&ack, peer_node_id, now).await
    }
}

/// Deterministic nonce derived from a domain label and canonical material.
pub fn deterministic_nonce(label: &str, material: &str) -> Nonce {
    let mut hasher = Sha256::new();
    hasher.update(label.as_bytes());
    hasher.update([0u8]);
    hasher.update(material.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 32];
    bytes.copy_from_slice(&digest[..32]);
    Nonce::from_bytes(bytes)
}

/// Builder-side status snapshot exposed to daemon/node status.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct BuildWorkerSnapshot {
    /// Configured global slots.
    pub slots: u32,
    /// Active slots currently reserved by accepted leases.
    pub active_slots: u32,
    /// Active lease count.
    pub active_leases: u32,
    /// Retained lease history entries.
    pub retained_leases: u32,
    /// Unacknowledged results awaiting resend.
    pub unacked_results: u32,
}

impl BuildWorkerSnapshot {
    /// Builds a snapshot from worker state.
    pub fn from_state(state: &BuildBuilderState, config: &BuildConfig) -> Self {
        Self {
            slots: config.slots,
            active_slots: state.active_slots(),
            active_leases: u32::try_from(state.active_lease_count()).unwrap_or(u32::MAX),
            retained_leases: u32::try_from(state.leases.len().min(MAX_BUILDER_LEASE_HISTORY))
                .unwrap_or(u32::MAX),
            unacked_results: u32::try_from(state.unacked_results().len()).unwrap_or(u32::MAX),
        }
    }
}

/// Re-export helper for tests constructing deterministic lease ids.
pub fn deterministic_lease_id(
    campaign: &CampaignId,
    authority: &AuthorityId,
    fencing_token: u64,
    step_ids: &[StepId],
) -> Result<LeaseId, BuildError> {
    let steps = step_ids
        .iter()
        .map(StepId::as_str)
        .collect::<Vec<_>>()
        .join(",");
    let hex = {
        let mut hasher = Sha256::new();
        hasher.update(campaign.as_str().as_bytes());
        hasher.update([0]);
        hasher.update(authority.as_str().as_bytes());
        hasher.update(fencing_token.to_le_bytes());
        hasher.update(steps.as_bytes());
        let digest = hasher.finalize();
        digest
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    LeaseId::parse(&format!("lease-{}", &hex[..32]))
}

/// Helper to convert an arbitrary node id list to adapter ids for tests.
pub fn build_system_ids(ids: &[&str]) -> Result<Vec<BuildSystemId>, BuildError> {
    ids.iter().map(|id| BuildSystemId::parse(id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::build::descriptor::{
        ActionKind, BuildRequirements, CandidateId, PlatformLabel, VerificationMode,
    };
    use nod_domain::build::lease::BuildLeaseStep;
    use nod_domain::build::model::{
        ActionEnvelope, BuildAuthorityPolicy, BuildGraph, BuildOutputSpec, BuildPlanHash,
        BuildStep, GraphDigest, OutputRef, SourcePin,
    };
    use nod_domain::build::plan::{BuildPlanLimits, BuildTrustPolicy};
    use nod_domain::ports::build::BuildPlannerConfig;
    use nod_domain::time::from_unix_secs;
    use std::collections::BTreeMap;

    // Worker integration tests live in crates/nod-infrastructure/tests/distributed_build_d2.rs
    // so they can compose concrete transfer/state adapters and a non-Nix
    // test adapter while keeping application free of infrastructure imports.

    fn sample_lease_id() -> LeaseId {
        deterministic_lease_id(
            &CampaignId::parse("campaign-1").unwrap(),
            &AuthorityId::parse("authority-1").unwrap(),
            1,
            &[StepId::parse("leaf").unwrap()],
        )
        .unwrap()
    }

    #[test]
    fn deterministic_ids_are_stable_and_validated() {
        let id = sample_lease_id();
        assert!(id.as_str().starts_with("lease-"));
        assert_eq!(
            id,
            deterministic_lease_id(
                &CampaignId::parse("campaign-1").unwrap(),
                &AuthorityId::parse("authority-1").unwrap(),
                1,
                &[StepId::parse("leaf").unwrap()],
            )
            .unwrap()
        );
        assert!(build_system_ids(&["test"]).unwrap().len() == 1);
        // Keep imports exercised for schema compatibility.
        let _ = (
            BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"a"),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            },
            VerificationMode::TrustedBuilder,
            CandidateId::parse("b").unwrap(),
            PlatformLabel::parse("linux").unwrap(),
            ActionKind::parse("test.action").unwrap(),
            ActionEnvelope::new(
                BuildSystemId::parse("test").unwrap(),
                ActionKind::parse("test.action").unwrap(),
                1,
                b"a".to_vec(),
            )
            .unwrap(),
            BuildAuthorityPolicy {
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                scope: Vec::new(),
                tenant: None,
                trust_domain: None,
            },
            BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            BuildGraph::new(
                SourcePin::pinned("rev", None, None).unwrap(),
                BuildSystemId::parse("test").unwrap(),
                "1",
                1,
                vec![BuildStep {
                    id: StepId::parse("leaf").unwrap(),
                    action: ActionEnvelope::new(
                        BuildSystemId::parse("test").unwrap(),
                        ActionKind::parse("test.action").unwrap(),
                        1,
                        b"a".to_vec(),
                    )
                    .unwrap(),
                    inputs: Vec::new(),
                    depends_on: Vec::new(),
                    outputs: vec![BuildOutputSpec {
                        name: nod_domain::build::OutputName::parse("out").unwrap(),
                        expected_identity: None,
                        verification_hints: BTreeMap::new(),
                    }],
                    requirements: BuildRequirements::default(),
                    metadata: BTreeMap::new(),
                }],
                vec![OutputRef {
                    step_id: StepId::parse("leaf").unwrap(),
                    output: nod_domain::build::OutputName::parse("out").unwrap(),
                }],
                BTreeMap::new(),
                None,
            )
            .unwrap(),
            BuildPlanLimits::default(),
            BuildTrustPolicy::default(),
            BuildPlannerConfig::empty(),
            from_unix_secs(1_700_000_000),
            BuildLease {
                schema_version: 1,
                lease_id: sample_lease_id(),
                campaign_id: CampaignId::parse("campaign-1").unwrap(),
                plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
                graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
                steps: Vec::new(),
                input_refs: Vec::new(),
                verification: VerificationMode::TrustedBuilder,
                coordinator_node_id: NodeKeypair::from_secret_bytes([1; 32]).node_id(),
                builder_node_id: NodeKeypair::from_secret_bytes([2; 32]).node_id(),
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                nonce: Nonce::from_bytes([1; 32]),
                issued_at: from_unix_secs(1_700_000_000),
                expires_at: from_unix_secs(1_700_000_060),
                policy_constraints: BTreeMap::new(),
                tenant: None,
                trust_domain: None,
                graph_ref: None,
                signature: None,
            },
        );
    }
}
