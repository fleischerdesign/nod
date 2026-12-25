//! Distributed build plan assembly and deterministic fallback selection.
//!
//! This service is build-system agnostic: it pulls a graph from a registered
//! adapter planner through the SPI, enforces policy/verification/candidate
//! constraints, stamps a deterministic `plan_hash`, and selects the existing
//! single-builder closure fallback in `auto` mode before any build starts.
//! Preview/planning never invokes an executor or verifier and never activates
//! anything.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_domain::build::{
    normalize_pool_selectors, BuildAuthorityPolicy, BuildCandidate, BuildError, BuildFallback,
    BuildGraph, BuildPlan, BuildPlanHash, BuildPlanLimits, BuildRequest, BuildSystemDescriptor,
    BuildSystemId, BuildTrustPolicy, DistributedBuildMode, VerificationMode,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::ports::build::{
    build_action, BuildAdapterRegistryPort, BuildEventSinkPort, BuildLifecycleEvent,
    BuildPlannerConfig, BuildPlannerOutcome, BuildPlannerPort, BuildPolicyContext,
    BuildPolicyDecision, BuildPolicyPort, BuildStepExecutorPort, BuildStepVerifierPort,
    BuildSystemAdapter, BuildUsageRecord,
};
use nod_domain::time::now;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// In-memory runtime registry of registered build-system adapters.
#[derive(Default)]
pub struct InMemoryBuildAdapterRegistry {
    adapters: Mutex<BTreeMap<BuildSystemId, Arc<dyn BuildSystemAdapter>>>,
    descriptors: Mutex<BTreeMap<BuildSystemId, BuildSystemDescriptor>>,
}

impl InMemoryBuildAdapterRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a registry with the supplied adapters registered.
    pub fn with_adapters(
        adapters: impl IntoIterator<Item = Arc<dyn BuildSystemAdapter>>,
    ) -> Result<Self, NodError> {
        let registry = Self::new();
        for adapter in adapters {
            registry.register(adapter)?;
        }
        Ok(registry)
    }
}

fn adapter_not_found(id: &BuildSystemId) -> NodError {
    NodError::build(BuildError::AdapterUnsupported(format!(
        "build adapter `{id}` is not registered"
    )))
}

impl BuildAdapterRegistryPort for InMemoryBuildAdapterRegistry {
    fn register(&self, adapter: Arc<dyn BuildSystemAdapter>) -> Result<(), NodError> {
        let descriptor = adapter
            .descriptor()
            .normalized_validated()
            .map_err(NodError::from)?;
        let id = descriptor.adapter_id.clone();
        let mut adapters = self
            .adapters
            .lock()
            .map_err(|_| NodError::internal("build adapter registry lock poisoned"))?;
        let mut descriptors = self
            .descriptors
            .lock()
            .map_err(|_| NodError::internal("build descriptor registry lock poisoned"))?;
        if adapters.contains_key(&id) {
            return Err(NodError::build(BuildError::AdapterUnsupported(format!(
                "build adapter `{id}` is already registered"
            ))));
        }
        adapters.insert(id.clone(), adapter);
        descriptors.insert(id, descriptor);
        Ok(())
    }

    fn descriptor(&self, id: &BuildSystemId) -> Result<BuildSystemDescriptor, NodError> {
        self.descriptors
            .lock()
            .map_err(|_| NodError::internal("build descriptor registry lock poisoned"))?
            .get(id)
            .cloned()
            .ok_or_else(|| adapter_not_found(id))
    }

    fn descriptors(&self) -> Result<Vec<BuildSystemDescriptor>, NodError> {
        Ok(self
            .descriptors
            .lock()
            .map_err(|_| NodError::internal("build descriptor registry lock poisoned"))?
            .values()
            .cloned()
            .collect())
    }

    fn planner(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildPlannerPort>, NodError> {
        let adapter = self
            .adapters
            .lock()
            .map_err(|_| NodError::internal("build adapter registry lock poisoned"))?
            .get(id)
            .cloned()
            .ok_or_else(|| adapter_not_found(id))?;
        adapter.planner().ok_or_else(|| {
            NodError::build(BuildError::AdapterUnsupported(format!(
                "build adapter `{id}` has no planner"
            )))
        })
    }

    fn executor(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildStepExecutorPort>, NodError> {
        let adapter = self
            .adapters
            .lock()
            .map_err(|_| NodError::internal("build adapter registry lock poisoned"))?
            .get(id)
            .cloned()
            .ok_or_else(|| adapter_not_found(id))?;
        adapter.executor().ok_or_else(|| {
            NodError::build(BuildError::AdapterUnsupported(format!(
                "build adapter `{id}` has no executor"
            )))
        })
    }

    fn verifier(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildStepVerifierPort>, NodError> {
        let adapter = self
            .adapters
            .lock()
            .map_err(|_| NodError::internal("build adapter registry lock poisoned"))?
            .get(id)
            .cloned()
            .ok_or_else(|| adapter_not_found(id))?;
        adapter.verifier().ok_or_else(|| {
            NodError::build(BuildError::AdapterUnsupported(format!(
                "build adapter `{id}` has no verifier"
            )))
        })
    }

    fn verifier_optional(&self, id: &BuildSystemId) -> Option<Arc<dyn BuildStepVerifierPort>> {
        self.adapters
            .lock()
            .ok()
            .and_then(|adapters| adapters.get(id).cloned())
            .and_then(|adapter| adapter.verifier())
    }
}

/// Inputs for distributed plan assembly/preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DistributedBuildPlanRequest {
    /// Build request passed to the adapter planner.
    pub request: BuildRequest,
    /// Distributed build mode (`off`, `auto`, `required`).
    pub mode: DistributedBuildMode,
    /// Policy-required verification mode; may strengthen `request.verification`.
    pub verification: VerificationMode,
    /// Open adapter configuration.
    pub planner_config: BuildPlannerConfig,
    /// Declared builder pool selectors.
    pub pool_selectors: Vec<String>,
    /// Declared builder candidate/eligibility policy in priority order.
    pub candidates: Vec<BuildCandidate>,
    /// Trust and distribution requirements.
    pub trust: BuildTrustPolicy,
    /// Authority identity/scope policy.
    pub authority: BuildAuthorityPolicy,
    /// Deterministic limits/policies.
    pub limits: BuildPlanLimits,
    /// Open bounded plan metadata.
    pub metadata: BTreeMap<String, String>,
}

impl DistributedBuildPlanRequest {
    /// Validates request inputs before planning.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.request.validate()?;
        self.planner_config.validate()?;
        normalize_pool_selectors(&self.pool_selectors)?;
        self.trust.validate()?;
        self.authority.validate()?;
        self.limits.validate()?;
        if self.candidates.len() > nod_domain::build::plan::MAX_PLAN_CANDIDATES {
            return Err(BuildError::GraphInvalid(
                "plan candidate list exceeds bounds".into(),
            ));
        }
        for candidate in &self.candidates {
            candidate.validate()?;
        }
        nod_domain::build::descriptor::validate_open_metadata(&self.metadata)?;
        Ok(())
    }
}

/// Result of plan assembly/fallback selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPlanSelection {
    /// Distributable plan + graph ready for execution/preview.
    Distributed {
        /// Deterministic plan.
        plan: Box<BuildPlan>,
        /// Content-addressed graph.
        graph: Box<BuildGraph>,
    },
    /// Deterministic single-builder fallback selected before any build.
    Fallback {
        /// Bounded deterministic reason.
        reason: String,
        /// Adapter/core fallback marker.
        fallback: BuildFallback,
    },
    /// Distributed build is disabled (`mode = off`); existing path unchanged.
    Disabled,
}

/// Distributed build plan assembler and preview service.
pub struct DistributedBuildPlanner {
    registry: Arc<dyn BuildAdapterRegistryPort>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    events: Option<Arc<dyn BuildEventSinkPort>>,
}

impl DistributedBuildPlanner {
    /// Creates a planner over a build-adapter registry.
    pub fn new(registry: Arc<dyn BuildAdapterRegistryPort>) -> Self {
        Self {
            registry,
            policy: None,
            events: None,
        }
    }

    /// Attaches an optional policy/authorization hook.
    pub fn with_policy(mut self, policy: Arc<dyn BuildPolicyPort>) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Attaches an optional lifecycle event sink hook.
    pub fn with_events(mut self, events: Arc<dyn BuildEventSinkPort>) -> Self {
        self.events = Some(events);
        self
    }

    /// The adapter registry used by this planner.
    pub fn registry(&self) -> &Arc<dyn BuildAdapterRegistryPort> {
        &self.registry
    }

    /// Assembles or selects a deterministic build plan without executing any
    /// step, exporting outputs or activating targets.
    pub async fn plan(
        &self,
        request: &DistributedBuildPlanRequest,
    ) -> Result<BuildPlanSelection, NodError> {
        request.validate().map_err(NodError::from)?;
        if request.mode == DistributedBuildMode::Off {
            return Ok(BuildPlanSelection::Disabled);
        }
        let mut normalized = request.clone();
        normalized.request.normalize();
        normalized.pool_selectors =
            normalize_pool_selectors(&normalized.pool_selectors).map_err(NodError::from)?;
        normalized.trust.normalize();
        normalized.authority.normalize();
        normalized
            .candidates
            .iter_mut()
            .for_each(BuildCandidate::normalize);

        let effective_verification =
            resolve_verification(request.verification, normalized.request.verification);
        self.authorize(&normalized, effective_verification).await?;

        let adapter_id = normalized.request.adapter_id.clone();
        let descriptor = self.registry.descriptor(&adapter_id)?;
        if !descriptor.supports_distributed_graph {
            return if normalized.mode == DistributedBuildMode::Auto
                && effective_verification == VerificationMode::TrustedBuilder
            {
                self.fallback_or_error(
                    normalized.mode,
                    BuildError::NotDistributable(format!(
                        "adapter `{adapter_id}` does not support distributed graphs"
                    )),
                    &adapter_id,
                )
            } else {
                Err(NodError::build(BuildError::NotDistributable(format!(
                    "adapter `{adapter_id}` does not support distributed graphs"
                ))))
            };
        }
        let planner = self.registry.planner(&adapter_id)?;
        let outcome = match planner
            .plan(&normalized.request, &normalized.planner_config)
            .await
        {
            Ok(outcome) => outcome,
            Err(NodError::Build(error))
                if normalized.mode == DistributedBuildMode::Auto
                    && effective_verification == VerificationMode::TrustedBuilder
                    && error.allows_auto_fallback() =>
            {
                let detail = format!("{}: {}", error.code(), error.detail());
                self.emit_fallback(&adapter_id, &detail);
                return Ok(BuildPlanSelection::Fallback {
                    reason: detail.clone(),
                    fallback: BuildFallback::single_builder_closure(detail),
                });
            }
            Err(error) => return Err(error),
        };
        let graph = match outcome {
            BuildPlannerOutcome::NotDistributable { reason, fallback } => {
                let detail = format!("adapter `{adapter_id}` reported not distributable: {reason}");
                if normalized.mode == DistributedBuildMode::Auto
                    && effective_verification == VerificationMode::TrustedBuilder
                {
                    fallback.validate().map_err(NodError::from)?;
                    self.emit_fallback(&adapter_id, &detail);
                    return Ok(BuildPlanSelection::Fallback {
                        reason: detail,
                        fallback: *fallback,
                    });
                }
                return Err(NodError::build(BuildError::NotDistributable(detail)));
            }
            BuildPlannerOutcome::Distributable(graph) => *graph,
        };

        let result = self
            .assemble_distributed(&normalized, &descriptor, graph, effective_verification)
            .await;
        match result {
            Ok(selection) => {
                if let BuildPlanSelection::Distributed { plan, .. } = &selection {
                    self.emit(BuildLifecycleEvent::PlanPreviewed {
                        plan_hash: plan.plan_hash.clone(),
                        graph_digest: plan.graph_digest.clone(),
                        adapter_id: adapter_id.clone(),
                        verification: effective_verification,
                        at: now(),
                    });
                }
                Ok(selection)
            }
            Err(NodError::Build(error))
                if normalized.mode == DistributedBuildMode::Auto
                    && effective_verification == VerificationMode::TrustedBuilder
                    && error.allows_auto_fallback() =>
            {
                let detail = format!("{}: {}", error.code(), error.detail());
                self.emit_fallback(&adapter_id, &detail);
                Ok(BuildPlanSelection::Fallback {
                    reason: detail.clone(),
                    fallback: BuildFallback::single_builder_closure(detail),
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Preview is the same deterministic plan assembly; it never builds or
    /// activates (no executor/verifier is called).
    pub async fn preview(
        &self,
        request: &DistributedBuildPlanRequest,
    ) -> Result<BuildPlanSelection, NodError> {
        self.plan(request).await
    }

    async fn assemble_distributed(
        &self,
        request: &DistributedBuildPlanRequest,
        descriptor: &BuildSystemDescriptor,
        graph: BuildGraph,
        effective_verification: VerificationMode,
    ) -> Result<BuildPlanSelection, NodError> {
        graph.validate().map_err(NodError::from)?;
        if graph.source != request.request.source {
            return Err(NodError::build(BuildError::PlanMismatch(
                "planner graph source pin does not match request source pin".into(),
            )));
        }
        if graph.adapter_id != descriptor.adapter_id
            || graph.adapter_version != descriptor.adapter_version
            || graph.descriptor_schema_version != descriptor.descriptor_schema_version
        {
            return Err(NodError::build(BuildError::AdapterUnsupported(format!(
                "planner graph identity does not match descriptor `{}`",
                descriptor.adapter_id
            ))));
        }
        if graph.steps.len() > request.request.constraints.max_steps {
            return Err(NodError::build(BuildError::GraphInvalid(format!(
                "graph has {} steps, request limit is {}",
                graph.steps.len(),
                request.request.constraints.max_steps
            ))));
        }
        // Enforce explicit FOD/network policy at the core boundary too.
        for step in &graph.steps {
            if step.requirements.network.allows_fixed_output()
                && !request.request.constraints.allow_fixed_output
            {
                return Err(NodError::build(BuildError::NotDistributable(format!(
                    "step `{}` requires fixed-output/network policy that the request did not allow",
                    step.id
                ))));
            }
            if step.requirements.network.allows_network()
                && !request.request.constraints.allow_network
            {
                return Err(NodError::build(BuildError::NotDistributable(format!(
                    "step `{}` requires general network policy that the request did not allow",
                    step.id
                ))));
            }
            if !descriptor.supports_action(&step.action.action_kind, step.action.schema_version) {
                return Err(NodError::build(BuildError::AdapterUnsupported(format!(
                    "adapter `{}` does not support action `{}` schema version {}",
                    descriptor.adapter_id, step.action.action_kind, step.action.schema_version
                ))));
            }
            if step.requirements.isolation == nod_domain::build::IsolationPolicy::Unsandboxed {
                return Err(NodError::build(BuildError::FeatureUnsupported(
                    "unsandboxed build steps are not permitted".into(),
                )));
            }
        }
        let plan = BuildPlan::new(
            request.request.source.clone(),
            request.request.adapter_id.clone(),
            descriptor.adapter_version.clone(),
            descriptor.descriptor_schema_version,
            graph.digest.clone(),
            graph.targets.clone(),
            effective_verification,
            request.pool_selectors.clone(),
            request.candidates.clone(),
            request.trust.clone(),
            request.authority.clone(),
            request.limits.clone(),
            request.metadata.clone(),
        )?;
        plan.validate_against_descriptor(descriptor, &graph)?;
        if effective_verification == VerificationMode::RebuildVerify
            && plan
                .candidates
                .iter()
                .any(|candidate| candidate.node_id.is_some())
        {
            for step in &graph.steps {
                let builders: BTreeSet<NodeId> = plan
                    .eligible_candidates_for_step(step)
                    .into_iter()
                    .filter_map(|candidate| candidate.node_id)
                    .collect();
                if builders.len() < 2 {
                    return Err(NodError::build(BuildError::VerificationFailed(format!(
                        "rebuild-verify requires an independent second eligible builder for step `{}`; found {} distinct builder(s)",
                        step.id,
                        builders.len()
                    ))));
                }
            }
        }
        Ok(BuildPlanSelection::Distributed {
            plan: Box::new(plan),
            graph: Box::new(graph),
        })
    }

    async fn authorize(
        &self,
        request: &DistributedBuildPlanRequest,
        verification: VerificationMode,
    ) -> Result<(), NodError> {
        let Some(policy) = &self.policy else {
            return Ok(());
        };
        let context = BuildPolicyContext {
            action: build_action::PLAN.to_string(),
            campaign_id: request.request.campaign_id.clone(),
            plan_hash: None,
            adapter_id: Some(request.request.adapter_id.clone()),
            verification: Some(verification),
            authority: Some(request.authority.clone()),
            builder_node_id: None,
            actor: None,
        };
        context.validate().map_err(NodError::from)?;
        match policy.authorize(&context).await? {
            BuildPolicyDecision::Allow => Ok(()),
            BuildPolicyDecision::RequireApproval => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: build_action::PLAN.to_string(),
                    detail: "approval required".into(),
                    at: now(),
                });
                Err(NodError::build(BuildError::ApprovalRequired(
                    "build policy requires an approval bound to the plan hash".into(),
                )))
            }
            BuildPolicyDecision::Deny { detail } => {
                self.emit(BuildLifecycleEvent::PolicyDenied {
                    action: build_action::PLAN.to_string(),
                    detail: detail.clone(),
                    at: now(),
                });
                Err(NodError::build(BuildError::PolicyDenied(detail)))
            }
        }
    }

    fn fallback_or_error(
        &self,
        mode: DistributedBuildMode,
        error: BuildError,
        adapter_id: &BuildSystemId,
    ) -> Result<BuildPlanSelection, NodError> {
        if mode == DistributedBuildMode::Auto && error.allows_auto_fallback() {
            let detail = format!("{}: {}", error.code(), error.detail());
            self.emit_fallback(adapter_id, &detail);
            return Ok(BuildPlanSelection::Fallback {
                reason: detail.clone(),
                fallback: BuildFallback::single_builder_closure(detail),
            });
        }
        Err(NodError::build(error))
    }

    fn emit_fallback(&self, adapter_id: &BuildSystemId, reason: &str) {
        self.emit(BuildLifecycleEvent::PlanFallback {
            adapter_id: adapter_id.clone(),
            reason: reason.to_string(),
            at: now(),
        });
    }

    fn emit(&self, event: BuildLifecycleEvent) {
        if let Some(events) = &self.events {
            let _ = event.validate();
            events.emit(&event);
        }
    }
}

/// Resolves the effective verification mode: policy may strengthen a requested
/// mode, never weaken it.
pub fn resolve_verification(
    policy: VerificationMode,
    requested: Option<VerificationMode>,
) -> VerificationMode {
    match requested {
        None => policy,
        Some(requested) if policy.satisfies(requested) => policy,
        Some(requested) => requested,
    }
}

/// Convenience helper for plan preview consumers that need the plan hash.
pub fn plan_hash_for_selection(selection: &BuildPlanSelection) -> Option<&BuildPlanHash> {
    match selection {
        BuildPlanSelection::Distributed { plan, .. } => Some(&plan.plan_hash),
        _ => None,
    }
}

/// Helper: whether a selection is the deterministic fallback.
pub fn selection_is_fallback(selection: &BuildPlanSelection) -> bool {
    matches!(selection, BuildPlanSelection::Fallback { .. })
}

/// Policy hook adapter that always allows (for tests/standalone use).
pub struct AllowAllBuildPolicy;

#[async_trait]
impl BuildPolicyPort for AllowAllBuildPolicy {
    async fn authorize(
        &self,
        _context: &BuildPolicyContext,
    ) -> Result<BuildPolicyDecision, NodError> {
        Ok(BuildPolicyDecision::Allow)
    }
}

/// Minimal usage hook adapter that drops records (for tests/standalone use).
#[derive(Debug, Default)]
pub struct NoopBuildUsagePort;

impl nod_domain::ports::build::BuildUsagePort for NoopBuildUsagePort {
    fn record_usage(&self, record: &BuildUsageRecord) -> Result<(), NodError> {
        let _ = record;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::build::{
        ActionEnvelope, ActionKind, ActionSchema, BuildOutputSpec, BuildRebuildSupport,
        BuildRequirements, BuildStep, BuildSystemDescriptor, CampaignId, CandidateId,
        CanonicalDigest, FeatureLabel, IsolationPolicy, NetworkPolicy, OutputName, PlatformLabel,
        RebuildVerifiability, SourcePin, StepId, TargetSelector,
    };
    use nod_domain::ports::build::{
        BuildCanonicalDigestRequest, BuildStepExecutionRequest, BuildUsagePort,
        BuildVerificationOutcome, BuildVerificationRequest,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct Counters {
        plan_calls: AtomicUsize,
        execute_calls: AtomicUsize,
        verify_calls: AtomicUsize,
    }

    struct FakePlanner {
        outcome: Mutex<Result<BuildPlannerOutcome, BuildError>>,
        counters: Arc<Counters>,
    }

    #[async_trait]
    impl BuildPlannerPort for FakePlanner {
        async fn plan(
            &self,
            request: &BuildRequest,
            _config: &BuildPlannerConfig,
        ) -> Result<BuildPlannerOutcome, NodError> {
            self.counters.plan_calls.fetch_add(1, Ordering::SeqCst);
            let outcome = self.outcome.lock().unwrap().clone();
            match outcome {
                Ok(BuildPlannerOutcome::Distributable(graph)) => {
                    if graph.source != request.source {
                        return Err(NodError::build(BuildError::PlanMismatch(
                            "fake source mismatch".into(),
                        )));
                    }
                    Ok(BuildPlannerOutcome::Distributable(graph))
                }
                Ok(other) => Ok(other),
                Err(error) => Err(NodError::build(error)),
            }
        }
    }

    struct PanicExecutor(Arc<Counters>);

    #[async_trait]
    impl BuildStepExecutorPort for PanicExecutor {
        async fn execute(
            &self,
            _request: &BuildStepExecutionRequest,
        ) -> Result<nod_domain::build::BuildStepResult, NodError> {
            self.0.execute_calls.fetch_add(1, Ordering::SeqCst);
            panic!("preview/plan must never execute steps");
        }
    }

    struct PanicVerifier(Arc<Counters>);

    #[async_trait]
    impl BuildStepVerifierPort for PanicVerifier {
        async fn verify(
            &self,
            _request: &BuildVerificationRequest,
        ) -> Result<BuildVerificationOutcome, NodError> {
            self.0.verify_calls.fetch_add(1, Ordering::SeqCst);
            panic!("preview/plan must never verify/build");
        }

        async fn canonical_digests(
            &self,
            _request: &BuildCanonicalDigestRequest,
        ) -> Result<Vec<nod_domain::build::CanonicalOutputDigest>, NodError> {
            panic!("preview/plan must never compute output digests");
        }
    }

    struct FakeAdapter {
        descriptor: BuildSystemDescriptor,
        planner: Arc<FakePlanner>,
        executor: Arc<PanicExecutor>,
        verifier: Arc<PanicVerifier>,
    }

    impl BuildSystemAdapter for FakeAdapter {
        fn descriptor(&self) -> BuildSystemDescriptor {
            self.descriptor.clone()
        }
        fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
            Some(self.planner.clone())
        }
        fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
            Some(self.executor.clone())
        }
        fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
            Some(self.verifier.clone())
        }
    }

    fn adapter_id() -> BuildSystemId {
        BuildSystemId::parse("fake").unwrap()
    }

    fn descriptor() -> BuildSystemDescriptor {
        BuildSystemDescriptor {
            adapter_id: adapter_id(),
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
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
            supports_distributed_graph: true,
            rebuild_support: BuildRebuildSupport {
                comparable: true,
                content_addressed: true,
                requires_explicit_opt_in: true,
            },
            metadata: BTreeMap::new(),
        }
    }

    fn source() -> SourcePin {
        SourcePin::pinned("rev-1", None, Some("/src".into())).unwrap()
    }

    fn sample_graph() -> BuildGraph {
        let mut requirements =
            BuildRequirements::for_platform(PlatformLabel::parse("linux").unwrap());
        requirements.rebuild_verifiability = RebuildVerifiability::ContentAddressed;
        let leaf = BuildStep {
            id: StepId::parse("leaf").unwrap(),
            action: ActionEnvelope::new(
                adapter_id(),
                ActionKind::parse("fake.action").unwrap(),
                1,
                b"leaf".to_vec(),
            )
            .unwrap(),
            inputs: Vec::new(),
            depends_on: Vec::new(),
            outputs: vec![BuildOutputSpec {
                name: OutputName::parse("out").unwrap(),
                expected_identity: Some(CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap()),
                verification_hints: BTreeMap::new(),
            }],
            requirements,
            metadata: BTreeMap::new(),
        };
        BuildGraph::new(
            source(),
            adapter_id(),
            "1",
            1,
            vec![leaf],
            vec![nod_domain::build::OutputRef {
                step_id: StepId::parse("leaf").unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            BTreeMap::new(),
            None,
        )
        .unwrap()
    }

    fn candidate() -> BuildCandidate {
        BuildCandidate {
            candidate_id: CandidateId::parse("local").unwrap(),
            node_id: None,
            local: true,
            kind: Some("local".into()),
            selector: Some("local".into()),
            adapters: vec![adapter_id()],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            verification_modes: vec![
                VerificationMode::TrustedBuilder,
                VerificationMode::ContentAddressed,
                VerificationMode::RebuildVerify,
            ],
            isolation: vec![IsolationPolicy::Sandboxed],
            network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
            max_slots: 4,
            metadata: BTreeMap::new(),
        }
    }

    fn request(mode: DistributedBuildMode) -> DistributedBuildPlanRequest {
        DistributedBuildPlanRequest {
            request: BuildRequest {
                adapter_id: adapter_id(),
                source: source(),
                targets: vec![TargetSelector::parse("leaf").unwrap()],
                verification: None,
                constraints: nod_domain::build::BuildRequestConstraints::default(),
                authority: None,
                campaign_id: Some(CampaignId::parse("campaign-1").unwrap()),
                metadata: BTreeMap::new(),
            },
            mode,
            verification: VerificationMode::TrustedBuilder,
            planner_config: BuildPlannerConfig::empty(),
            pool_selectors: vec!["tag:b".into(), "local".into(), "local".into()],
            candidates: vec![candidate()],
            trust: BuildTrustPolicy::default(),
            authority: BuildAuthorityPolicy {
                authority_id: nod_domain::build::AuthorityId::parse("authority-1").unwrap(),
                scope: vec!["scope-b".into(), "scope-a".into()],
                tenant: None,
                trust_domain: None,
            },
            limits: BuildPlanLimits::default(),
            metadata: BTreeMap::new(),
        }
    }

    fn planner_with(
        outcome: Result<BuildPlannerOutcome, BuildError>,
    ) -> (DistributedBuildPlanner, Arc<Counters>) {
        let counters = Arc::new(Counters::default());
        let adapter = Arc::new(FakeAdapter {
            descriptor: descriptor(),
            planner: Arc::new(FakePlanner {
                outcome: Mutex::new(outcome),
                counters: counters.clone(),
            }),
            executor: Arc::new(PanicExecutor(counters.clone())),
            verifier: Arc::new(PanicVerifier(counters.clone())),
        });
        let registry = Arc::new(
            InMemoryBuildAdapterRegistry::with_adapters([adapter as Arc<dyn BuildSystemAdapter>])
                .unwrap(),
        );
        (DistributedBuildPlanner::new(registry), counters)
    }

    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<BuildLifecycleEvent>>);

    impl BuildEventSinkPort for RecordingSink {
        fn emit(&self, event: &BuildLifecycleEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    #[tokio::test]
    async fn preview_assembles_deterministic_plan_without_building_or_activating() {
        let (planner, counters) =
            planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let sink = Arc::new(RecordingSink::default());
        let planner = planner.with_events(sink.clone());
        let req = request(DistributedBuildMode::Required);
        let first = planner.preview(&req).await.unwrap();
        let second = planner.plan(&req).await.unwrap();
        assert_eq!(first, second);
        let BuildPlanSelection::Distributed { plan, graph } = first else {
            panic!("expected distributed plan");
        };
        plan.validate().unwrap();
        plan.verify_against_graph(&graph).unwrap();
        assert_eq!(
            plan.pool_selectors,
            vec!["local".to_string(), "tag:b".into()]
        );
        assert_eq!(plan.targets, graph.targets);
        assert_eq!(plan.authority.scope, vec!["scope-a", "scope-b"]);
        assert_eq!(counters.plan_calls.load(Ordering::SeqCst), 2);
        assert_eq!(counters.execute_calls.load(Ordering::SeqCst), 0);
        assert_eq!(counters.verify_calls.load(Ordering::SeqCst), 0);
        {
            let events = sink.0.lock().unwrap();
            assert_eq!(events.len(), 2);
            assert!(events
                .iter()
                .all(|event| matches!(event, BuildLifecycleEvent::PlanPreviewed { .. })));
        }

        // Different source/graph/verification/pool changes the plan hash.
        let mut changed = req.clone();
        changed.verification = VerificationMode::RebuildVerify;
        changed.pool_selectors = vec!["tag:c".into()];
        let changed = planner.plan(&changed).await.unwrap();
        let BuildPlanSelection::Distributed {
            plan: changed_plan, ..
        } = changed
        else {
            panic!("expected distributed");
        };
        assert_ne!(changed_plan.plan_hash, plan.plan_hash);
        assert_eq!(changed_plan.verification, VerificationMode::RebuildVerify);
    }

    #[tokio::test]
    async fn auto_falls_back_before_build_while_required_fails_typed() {
        let graph = sample_graph();
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::not_distributable(
            "ifd",
            BuildFallback::single_builder_closure("ifd"),
        )));
        let auto = request(DistributedBuildMode::Auto);
        let selection = planner.plan(&auto).await.unwrap();
        match selection {
            BuildPlanSelection::Fallback { reason, fallback } => {
                assert!(reason.contains("not distributable"));
                assert_eq!(fallback.kind, "single-builder-closure");
            }
            other => panic!("expected fallback, got {other:?}"),
        }
        let required = request(DistributedBuildMode::Required);
        let error = planner.plan(&required).await.unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::NotDistributable(_))
        ));

        // Unsupported adapter/verification/feature shapes also fall back in auto
        // and fail typed in required.
        for error in [
            BuildError::AdapterUnsupported("ca".into()),
            BuildError::VerificationUnsupported("ca".into()),
            BuildError::FeatureUnsupported("kvm".into()),
            BuildError::NoEligibleBuilder("none".into()),
        ] {
            let (planner, _) = planner_with(Err(error.clone()));
            assert!(matches!(
                planner
                    .plan(&request(DistributedBuildMode::Auto))
                    .await
                    .unwrap(),
                BuildPlanSelection::Fallback { .. }
            ));
            let required_err = planner
                .plan(&request(DistributedBuildMode::Required))
                .await
                .unwrap_err();
            assert!(matches!(required_err, NodError::Build(ref e) if e.code() == error.code()));
        }

        // Malformed/plan-mismatch errors are never masked by auto fallback.
        let (planner, _) = planner_with(Err(BuildError::GraphInvalid("bad".into())));
        assert!(matches!(
            planner.plan(&request(DistributedBuildMode::Auto)).await,
            Err(NodError::Build(BuildError::GraphInvalid(_)))
        ));

        // Disabled mode never calls the planner and keeps the existing path.
        let (planner, counters) = planner_with(Ok(BuildPlannerOutcome::distributable(graph)));
        let selection = planner
            .plan(&request(DistributedBuildMode::Off))
            .await
            .unwrap();
        assert_eq!(selection, BuildPlanSelection::Disabled);
        assert_eq!(counters.plan_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn policy_denial_approval_required_and_unknown_adapter_are_typed() {
        struct Deny;
        #[async_trait]
        impl BuildPolicyPort for Deny {
            async fn authorize(
                &self,
                _context: &BuildPolicyContext,
            ) -> Result<BuildPolicyDecision, NodError> {
                Ok(BuildPolicyDecision::Deny {
                    detail: "not allowed".into(),
                })
            }
        }
        struct RequireApproval;
        #[async_trait]
        impl BuildPolicyPort for RequireApproval {
            async fn authorize(
                &self,
                _context: &BuildPolicyContext,
            ) -> Result<BuildPolicyDecision, NodError> {
                Ok(BuildPolicyDecision::RequireApproval)
            }
        }
        let (planner, counters) =
            planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let denied = planner.with_policy(Arc::new(Deny));
        let error = denied
            .plan(&request(DistributedBuildMode::Required))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::PolicyDenied(_))
        ));
        assert_eq!(counters.plan_calls.load(Ordering::SeqCst), 0);

        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let error = planner
            .with_policy(Arc::new(RequireApproval))
            .plan(&request(DistributedBuildMode::Required))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::ApprovalRequired(_))
        ));

        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let mut unknown = request(DistributedBuildMode::Required);
        unknown.request.adapter_id = BuildSystemId::parse("unknown").unwrap();
        assert!(matches!(
            planner.plan(&unknown).await,
            Err(NodError::Build(BuildError::AdapterUnsupported(_)))
        ));
    }

    #[tokio::test]
    async fn no_eligible_builder_and_policy_violations_follow_mode_rules() {
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let mut no_candidates = request(DistributedBuildMode::Required);
        no_candidates.candidates.clear();
        assert!(matches!(
            planner.plan(&no_candidates).await,
            Err(NodError::Build(BuildError::NoEligibleBuilder(_)))
        ));
        no_candidates.mode = DistributedBuildMode::Auto;
        assert!(matches!(
            planner.plan(&no_candidates).await.unwrap(),
            BuildPlanSelection::Fallback { .. }
        ));

        // Fixed-output step without explicit request policy is not distributable.
        let mut graph = sample_graph();
        graph.steps[0].requirements.network = NetworkPolicy::FixedOutput;
        graph.normalize();
        graph.digest = graph.compute_digest().unwrap();
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(graph)));
        let error = planner
            .plan(&request(DistributedBuildMode::Required))
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            NodError::Build(BuildError::NotDistributable(_))
        ));
        let mut allowed = request(DistributedBuildMode::Required);
        allowed.request.constraints.allow_fixed_output = true;
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable({
            let mut graph = sample_graph();
            graph.steps[0].requirements.network = NetworkPolicy::FixedOutput;
            graph.normalize();
            graph.digest = graph.compute_digest().unwrap();
            graph
        })));
        assert!(matches!(
            planner.plan(&allowed).await.unwrap(),
            BuildPlanSelection::Distributed { .. }
        ));

        // Requested verification can strengthen policy but policy never weakens it.
        assert_eq!(
            resolve_verification(
                VerificationMode::TrustedBuilder,
                Some(VerificationMode::RebuildVerify)
            ),
            VerificationMode::RebuildVerify
        );
        assert_eq!(
            resolve_verification(
                VerificationMode::RebuildVerify,
                Some(VerificationMode::TrustedBuilder)
            ),
            VerificationMode::RebuildVerify
        );
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(sample_graph())));
        let mut content = request(DistributedBuildMode::Required);
        content.verification = VerificationMode::ContentAddressed;
        // sample_graph is content-addressed and has expected identities, so
        // ContentAddressed is accepted; replacing it with a non-content graph
        // yields the typed unsupported combination.
        assert!(matches!(
            planner.plan(&content).await.unwrap(),
            BuildPlanSelection::Distributed { .. }
        ));
        let mut plain_graph = sample_graph();
        plain_graph.steps[0].requirements.rebuild_verifiability =
            RebuildVerifiability::NotSupported;
        plain_graph.steps[0].outputs[0].expected_identity = None;
        plain_graph.normalize();
        plain_graph.digest = plain_graph.compute_digest().unwrap();
        let (planner, _) = planner_with(Ok(BuildPlannerOutcome::distributable(plain_graph)));
        assert!(matches!(
            planner.plan(&content).await,
            Err(NodError::Build(BuildError::VerificationUnsupported(_)))
        ));
    }

    #[tokio::test]
    async fn registry_validates_descriptors_and_duplicates() {
        let counters = Arc::new(Counters::default());
        let adapter = Arc::new(FakeAdapter {
            descriptor: descriptor(),
            planner: Arc::new(FakePlanner {
                outcome: Mutex::new(Ok(BuildPlannerOutcome::distributable(sample_graph()))),
                counters,
            }),
            executor: Arc::new(PanicExecutor(Arc::new(Counters::default()))),
            verifier: Arc::new(PanicVerifier(Arc::new(Counters::default()))),
        });
        let registry = InMemoryBuildAdapterRegistry::new();
        registry.register(adapter.clone()).unwrap();
        assert!(matches!(
            registry.register(adapter),
            Err(NodError::Build(BuildError::AdapterUnsupported(_)))
        ));
        assert_eq!(registry.descriptors().unwrap().len(), 1);
        assert!(
            registry
                .descriptor(&adapter_id())
                .unwrap()
                .supports_distributed_graph
        );
        assert!(matches!(
            registry.descriptor(&BuildSystemId::parse("none").unwrap()),
            Err(NodError::Build(BuildError::AdapterUnsupported(_)))
        ));
        let mut bad = descriptor();
        bad.metadata.insert("api_key".into(), "secret".into());
        let bad_adapter = Arc::new(FakeAdapter {
            descriptor: bad,
            planner: Arc::new(FakePlanner {
                outcome: Mutex::new(Ok(BuildPlannerOutcome::not_distributable(
                    "x",
                    BuildFallback::single_builder_closure("x"),
                ))),
                counters: Arc::new(Counters::default()),
            }),
            executor: Arc::new(PanicExecutor(Arc::new(Counters::default()))),
            verifier: Arc::new(PanicVerifier(Arc::new(Counters::default()))),
        });
        let registry = InMemoryBuildAdapterRegistry::new();
        assert!(matches!(
            registry.register(bad_adapter),
            Err(NodError::Build(BuildError::GraphInvalid(_)))
        ));
        let allow = AllowAllBuildPolicy;
        assert_eq!(
            allow
                .authorize(&BuildPolicyContext {
                    action: build_action::PLAN.into(),
                    campaign_id: None,
                    plan_hash: None,
                    adapter_id: None,
                    verification: None,
                    authority: None,
                    builder_node_id: None,
                    actor: None,
                })
                .await
                .unwrap(),
            BuildPolicyDecision::Allow
        );
        let usage = NoopBuildUsagePort;
        let record = BuildUsageRecord {
            campaign_id: CampaignId::parse("c-1").unwrap(),
            step_id: None,
            builder_node_id: None,
            lease_id: None,
            attempt: None,
            usage: Default::default(),
            recorded_at: now(),
        };
        usage.record_usage(&record).unwrap();
        assert_eq!(plan_hash_for_selection(&BuildPlanSelection::Disabled), None);
        assert!(!selection_is_fallback(&BuildPlanSelection::Disabled));
    }
}
