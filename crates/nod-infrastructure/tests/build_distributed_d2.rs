//! D2 distributed execution core integration tests: signed protocol messages,
//! builder private state/admission, coordinator campaign orchestration,
//! scheduler batching/retries/fallback/cancel, cache/presence, artifacts/GC
//! roots, verification modes, resume/corruption/locks and a non-Nix test
//! adapter proving the SPI without core coupling.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nod_application::build::{DistributedBuildPlanRequest, InMemoryBuildAdapterRegistry};
use nod_application::build_campaign::{BuildCampaignCoordinator, BuildCampaignCoordinatorConfig};
use nod_application::build_worker::{
    BuildBuilderWorker, BuildBuilderWorkerConfig, BuildNodeBinding,
};
use nod_application::operations::build::{
    build_plan as preview_build_plan, BuildPlanPreviewInput, BuildPlanPreviewSelection,
};
use nod_application::operations::OperationsContext;
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::build::builder_state::BuilderLeaseStatus;
use nod_domain::build::descriptor::{
    ActionKind, ActionSchema, AuthorityId, BuildRebuildSupport, BuildRequirements, BuildSystemId,
    CampaignId, CandidateId, FeatureLabel, IsolationPolicy, LeaseId, NetworkPolicy, OutputName,
    PlatformLabel, RebuildVerifiability, StepId, TargetSelector, VerificationMode,
};
use nod_domain::build::lease::{BuildLease, BuildLeaseIdentity, BuildLeaseStep};
use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildProgress, BuildProgressPhase, BuildStepResultAck,
};
use nod_domain::build::model::{
    ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef, BuildGraph, BuildInput,
    BuildOutputEvidence, BuildOutputSpec, BuildProvenance, BuildRequest, BuildRequestConstraints,
    BuildStep, BuildStepResult, BuildStepResultStatus, BuildUsage, CanonicalDigest, OutputRef,
    SourcePin, VerificationRecord,
};
use nod_domain::build::plan::{
    BuildBatchingPolicy, BuildCandidate, BuildPlan, BuildPlanLimits, BuildTrustPolicy,
    DistributedBuildMode,
};
use nod_domain::build::scheduler::CachedOutputPresence;
use nod_domain::build::state::{
    BuildCampaignPhase, BuildCampaignState, BuildLeaseRecordStatus, BuildStateEvent,
    BuildStepStatus,
};
use nod_domain::build::{BuildConfig, BuildError, BuildSystemDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::ports::artifact::GcRootLease;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{
    build_action, BuildBuilderStatePort, BuildCampaignLockPort, BuildCampaignStatePort,
    BuildCanonicalDigestRequest, BuildContentTransferPort, BuildEventSinkPort, BuildLifecycleEvent,
    BuildPolicyContext, BuildPolicyDecision, BuildPolicyPort, BuildStepExecutionRequest,
    BuildStepExecutorPort, BuildStepVerifierPort, BuildSystemAdapter, BuildTransportPort,
    BuildUsagePort, BuildUsageRecord, BuildVerificationOutcome, BuildVerificationRequest,
};
use nod_domain::time::{from_unix_secs, now, Timestamp};
use nod_infrastructure::build::{
    FileBuildCampaignLock, JsonBuildCampaignStore, LocalBuildArtifactTransfer,
    PrivateBuildBuilderStateStore,
};
use sha2::{Digest, Sha256};

const ADAPTER_ID: &str = "test";

fn test_adapter_id() -> BuildSystemId {
    BuildSystemId::parse(ADAPTER_ID).unwrap()
}

fn step_payload(step: &str) -> Vec<u8> {
    format!("payload:{step}").into_bytes()
}

fn store_locator(name: &str) -> String {
    format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{name}")
}

fn output_digest(payload: &[u8]) -> CanonicalDigest {
    CanonicalDigest::blake3_content(&ArtifactHash::of_bytes(payload))
}

fn descriptor() -> BuildSystemDescriptor {
    BuildSystemDescriptor {
        adapter_id: test_adapter_id(),
        adapter_version: "1".into(),
        descriptor_schema_version: 1,
        action_schemas: vec![ActionSchema {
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

fn output_spec(name: &str, expected: CanonicalDigest) -> BuildOutputSpec {
    BuildOutputSpec {
        name: OutputName::parse(name).unwrap(),
        expected_identity: Some(expected),
        verification_hints: BTreeMap::new(),
    }
}

fn build_graph() -> BuildGraph {
    let adapter = test_adapter_id();
    let step = |id: &str, deps: &[&str]| {
        let inputs = deps
            .iter()
            .map(|dep| BuildInput::StepOutput {
                step_id: StepId::parse(dep).unwrap(),
                output: OutputName::parse("out").unwrap(),
            })
            .collect::<Vec<_>>();
        BuildStep {
            id: StepId::parse(id).unwrap(),
            action: ActionEnvelope::new(
                adapter.clone(),
                ActionKind::parse("test.action").unwrap(),
                1,
                step_payload(id),
            )
            .unwrap(),
            inputs,
            depends_on: deps.iter().map(|dep| StepId::parse(dep).unwrap()).collect(),
            outputs: vec![output_spec("out", output_digest(&step_payload(id)))],
            requirements: BuildRequirements {
                systems: vec![PlatformLabel::parse("linux").unwrap()],
                features: Vec::new(),
                slots: 1,
                network: NetworkPolicy::None,
                isolation: IsolationPolicy::Sandboxed,
                rebuild_verifiability: RebuildVerifiability::ContentAddressed,
                ..BuildRequirements::default()
            },
            metadata: BTreeMap::new(),
        }
    };
    let mut steps = vec![
        step("leaf-a", &[]),
        step("leaf-b", &[]),
        step("parent", &["leaf-a", "leaf-b"]),
    ];
    for step in &mut steps {
        step.normalize();
    }
    BuildGraph::new(
        SourcePin::pinned("rev-1", None, Some("path:/pinned".into())).unwrap(),
        adapter,
        "1",
        1,
        steps,
        vec![OutputRef {
            step_id: StepId::parse("parent").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

fn rebuild_graph() -> BuildGraph {
    let mut graph = build_graph();
    for step in &mut graph.steps {
        for output in &mut step.outputs {
            output.expected_identity = None;
        }
        step.requirements.rebuild_verifiability = RebuildVerifiability::Comparable;
        step.normalize();
    }
    graph.normalize();
    graph.digest = graph.compute_digest().unwrap();
    graph
}

fn candidate(id: &str, node_id: NodeId, max_slots: u32) -> BuildCandidate {
    BuildCandidate {
        candidate_id: CandidateId::parse(id).unwrap(),
        node_id: Some(node_id),
        local: false,
        kind: Some("pool_host".into()),
        selector: Some("tag:builder".into()),
        adapters: vec![test_adapter_id()],
        platforms: vec![PlatformLabel::parse("linux").unwrap()],
        features: vec![FeatureLabel::parse("kvm").unwrap()],
        verification_modes: vec![
            VerificationMode::TrustedBuilder,
            VerificationMode::ContentAddressed,
            VerificationMode::RebuildVerify,
        ],
        isolation: vec![IsolationPolicy::Sandboxed],
        network_policies: vec![NetworkPolicy::None, NetworkPolicy::FixedOutput],
        max_slots,
        metadata: BTreeMap::new(),
    }
}

fn build_plan(
    graph: &BuildGraph,
    candidates: Vec<BuildCandidate>,
    verification: VerificationMode,
    batching: BuildBatchingPolicy,
    max_retries: u32,
) -> BuildPlan {
    let trusted = candidates
        .iter()
        .filter_map(|candidate| candidate.node_id)
        .collect();
    BuildPlan::new(
        graph.source.clone(),
        test_adapter_id(),
        "1",
        1,
        graph.digest.clone(),
        graph.targets.clone(),
        verification,
        vec!["tag:builder".into()],
        candidates,
        BuildTrustPolicy {
            trusted_builder_node_ids: trusted,
            distribution_trusted_nodes: Vec::new(),
            trust_local: true,
            allow_untrusted_verified_builders: verification != VerificationMode::TrustedBuilder,
            require_signed_outputs: true,
        },
        BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            scope: vec!["scope-a".into()],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
        },
        BuildPlanLimits {
            max_parallel: 2,
            max_retries,
            step_timeout_ms: Some(5_000),
            lease_ttl_secs: 60,
            batching,
        },
        BTreeMap::new(),
    )
    .unwrap()
}

fn builder_config(slots: u32) -> BuildConfig {
    BuildConfig {
        adapters: vec![test_adapter_id()],
        slots,
        min_free_bytes: 0,
        step_timeout_secs: 60,
        ..BuildConfig::default()
    }
}

struct TestTransfer {
    inner: LocalBuildArtifactTransfer,
    roots: Mutex<BTreeMap<String, GcRootLease>>,
    acquired: AtomicUsize,
    released: AtomicUsize,
    available: AtomicU64,
    cache: Mutex<BTreeMap<String, Vec<CachedOutputPresence>>>,
    fail_fetch_graph: AtomicBool,
}

impl TestTransfer {
    fn new(root: &Path) -> Self {
        Self {
            inner: LocalBuildArtifactTransfer::new(root.join("shared").join("build-artifacts")),
            roots: Mutex::new(BTreeMap::new()),
            acquired: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            available: AtomicU64::new(u64::MAX),
            cache: Mutex::new(BTreeMap::new()),
            fail_fetch_graph: AtomicBool::new(false),
        }
    }

    fn set_fail_fetch_graph(&self, fail: bool) {
        self.fail_fetch_graph.store(fail, Ordering::SeqCst);
    }

    async fn put_output(&self, bytes: &[u8]) -> ArtifactRef {
        self.inner.put_blob(bytes).await.unwrap()
    }

    fn set_cached(&self, step_id: &str, presence: Vec<CachedOutputPresence>) {
        self.cache
            .lock()
            .unwrap()
            .insert(step_id.to_string(), presence);
    }
}

#[async_trait]
impl BuildContentTransferPort for TestTransfer {
    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(self.available.load(Ordering::SeqCst))
    }

    async fn has_reference(&self, reference: &BuildContentRef) -> Result<bool, NodError> {
        self.inner.has_reference(reference).await
    }

    async fn materialize_reference(&self, reference: &BuildContentRef) -> Result<u64, NodError> {
        self.inner.materialize_reference(reference).await
    }

    async fn verify_reference_digest(
        &self,
        reference: &BuildContentRef,
    ) -> Result<Option<CanonicalDigest>, NodError> {
        self.inner.verify_reference_digest(reference).await
    }

    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError> {
        self.inner.publish_output(evidence).await
    }

    async fn put_graph(&self, graph: &BuildGraph) -> Result<ArtifactRef, NodError> {
        self.inner.put_graph(graph).await
    }

    async fn prepare_external_input(
        &self,
        locator: &str,
    ) -> Result<Option<BuildContentRef>, NodError> {
        self.inner.prepare_external_input(locator).await
    }

    async fn fetch_graph(
        &self,
        digest: &nod_domain::build::GraphDigest,
        reference: Option<&ArtifactRef>,
    ) -> Result<BuildGraph, NodError> {
        if self.fail_fetch_graph.load(Ordering::SeqCst) {
            return Err(NodError::build(BuildError::InputUnavailable(
                "simulated graph fetch failure".into(),
            )));
        }
        self.inner.fetch_graph(digest, reference).await
    }

    async fn acquire_gc_roots(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError> {
        let lease = self.inner.acquire_gc_roots(lease_id, store_paths).await?;
        self.roots
            .lock()
            .unwrap()
            .insert(lease_id.to_string(), lease.clone());
        self.acquired.fetch_add(1, Ordering::SeqCst);
        Ok(lease)
    }

    async fn release_gc_roots(&self, lease: &GcRootLease) -> Result<(), NodError> {
        self.inner.release_gc_roots(lease).await?;
        self.roots.lock().unwrap().remove(&lease.lease_id);
        self.released.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn has_gc_roots(&self, lease: &GcRootLease) -> Result<bool, NodError> {
        Ok(self.roots.lock().unwrap().contains_key(&lease.lease_id))
    }

    async fn cached_outputs(
        &self,
        step: &BuildStep,
        _verification: VerificationMode,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        Ok(self
            .cache
            .lock()
            .unwrap()
            .get(step.id.as_str())
            .cloned()
            .unwrap_or_default())
    }
}

struct TestExecutor {
    keypair: Arc<NodeKeypair>,
    transfer: Arc<TestTransfer>,
    fail_steps: Arc<Mutex<BTreeSet<String>>>,
    wrong_digest_steps: Arc<Mutex<BTreeSet<String>>>,
    tamper_builders: Arc<Mutex<BTreeSet<NodeId>>>,
}

#[async_trait]
impl BuildStepExecutorPort for TestExecutor {
    async fn execute(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<BuildStepResult, NodError> {
        request.validate()?;
        if request.cancellation.is_cancelled() {
            let mut result = BuildStepResult::failed(
                request.graph_digest.clone(),
                request.step.id.clone(),
                request.attempt,
                self.keypair.node_id(),
                BuildStepResultStatus::Cancelled,
                &BuildError::Cancelled("test executor cancelled".into()),
                BuildUsage::default(),
            );
            result.campaign_id = request.campaign_id.clone();
            result.plan_hash = request.plan_hash.clone();
            result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
            result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
            result.sign(&self.keypair)?;
            return Ok(result);
        }
        if self
            .fail_steps
            .lock()
            .unwrap()
            .contains(request.step.id.as_str())
        {
            let mut result = BuildStepResult::failed(
                request.graph_digest.clone(),
                request.step.id.clone(),
                request.attempt,
                self.keypair.node_id(),
                BuildStepResultStatus::Failed,
                &BuildError::ExecutionFailed("injected failure".into()),
                BuildUsage {
                    attempts: 1,
                    ..BuildUsage::default()
                },
            );
            result.campaign_id = request.campaign_id.clone();
            result.plan_hash = request.plan_hash.clone();
            result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
            result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
            result.sign(&self.keypair)?;
            return Ok(result);
        }
        let payload = &request.step.action.payload;
        let artifact = self.transfer.put_output(payload).await;
        let wrong = self
            .wrong_digest_steps
            .lock()
            .unwrap()
            .contains(request.step.id.as_str());
        let builder_tampered = self
            .tamper_builders
            .lock()
            .unwrap()
            .contains(&self.keypair.node_id());
        let digest = if wrong || builder_tampered {
            output_digest(b"tampered")
        } else {
            output_digest(payload)
        };
        let output_name = &request.step.outputs[0].name;
        let provenance = BuildProvenance {
            step_id: request.step.id.clone(),
            graph_digest: request.graph_digest.clone(),
            builder_node_id: self.keypair.node_id(),
            adapter_id: test_adapter_id(),
            action_digest: request.step.action.action_digest()?,
            input_digests: Vec::new(),
            lease_id: request.lease.as_ref().map(|lease| lease.lease_id.clone()),
            fencing_token: request.lease.as_ref().map(|lease| lease.fencing_token),
        };
        let mut evidence = BuildOutputEvidence {
            output: output_name.clone(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: artifact.content_hash,
                size_bytes: artifact.size_bytes,
                artifact_id: Some(format!("artifact-{}", request.step.id)),
                native_locator: Some(store_locator(request.step.id.as_str())),
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: digest,
            provenance,
            verification: VerificationRecord::verified(request.verification),
            builder_signature: None,
        };
        evidence.sign(&self.keypair)?;
        let size_bytes = evidence
            .reference
            .as_artifact()
            .map(|artifact| artifact.size_bytes)
            .unwrap_or(0);
        let usage = BuildUsage {
            bytes_in: 0,
            bytes_out: size_bytes,
            outputs_size_bytes: size_bytes,
            outputs_count: 1,
            wall_time_ms: 5,
            attempts: 1,
            cache_hits: 0,
        };
        let mut result = BuildStepResult::succeeded(
            request.graph_digest.clone(),
            request.step.id.clone(),
            request.attempt,
            self.keypair.node_id(),
            vec![evidence],
            usage,
        );
        result.campaign_id = request.campaign_id.clone();
        result.plan_hash = request.plan_hash.clone();
        result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
        result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
        result.completed_at = now();
        result.sign(&self.keypair)?;
        Ok(result)
    }
}

struct TestAdapter {
    descriptor: BuildSystemDescriptor,
    executor: Option<Arc<dyn BuildStepExecutorPort>>,
    verifier: Option<Arc<dyn BuildStepVerifierPort>>,
}

impl BuildSystemAdapter for TestAdapter {
    fn descriptor(&self) -> BuildSystemDescriptor {
        self.descriptor.clone()
    }
    fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
        self.executor.clone()
    }
    fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
        self.verifier.clone()
    }
}

struct TestVerifier;

#[async_trait]
impl BuildStepVerifierPort for TestVerifier {
    async fn verify(
        &self,
        request: &BuildVerificationRequest,
    ) -> Result<BuildVerificationOutcome, NodError> {
        request.validate()?;
        request.result.verify_signature()?;
        for output in &request.result.outputs {
            output.verify_signature()?;
        }
        let digests = nod_domain::build::verify::digests_from_evidence(&request.result.outputs)?;
        Ok(BuildVerificationOutcome {
            mode: request.verification,
            verified: true,
            digests,
            detail: None,
        })
    }

    async fn canonical_digests(
        &self,
        request: &BuildCanonicalDigestRequest,
    ) -> Result<Vec<nod_domain::build::verify::CanonicalOutputDigest>, NodError> {
        request.step.validate()?;
        request.result.validate()?;
        request.config.validate()?;
        Ok(nod_domain::build::verify::digests_from_evidence(
            &request.result.outputs,
        )?)
    }

    fn compare_rebuild_outputs(
        &self,
        first: &[nod_domain::build::verify::CanonicalOutputDigest],
        second: &[nod_domain::build::verify::CanonicalOutputDigest],
    ) -> Result<(), NodError> {
        nod_domain::build::verify::compare_rebuild_digests(first, second).map_err(NodError::from)
    }
}

struct BuilderNode {
    keypair: Arc<NodeKeypair>,
    worker: Arc<BuildBuilderWorker>,
    store: Arc<PrivateBuildBuilderStateStore>,
    fail_steps: Arc<Mutex<BTreeSet<String>>>,
    wrong_digest_steps: Arc<Mutex<BTreeSet<String>>>,
    tamper_builders: Arc<Mutex<BTreeSet<NodeId>>>,
    events: Arc<RecordingEvents>,
    usage: Arc<RecordingUsage>,
    audit: Arc<RecordingAudit>,
}

async fn make_builder(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    config: BuildConfig,
) -> BuilderNode {
    make_builder_with_policy(state_root, transfer, config, None).await
}

async fn make_builder_with_policy(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    config: BuildConfig,
    policy: Option<Arc<dyn BuildPolicyPort>>,
) -> BuilderNode {
    let seed: [u8; 32] = Sha256::digest(state_root.to_string_lossy().as_bytes()).into();
    let keypair = Arc::new(NodeKeypair::from_secret_bytes(seed));
    let fail_steps = Arc::new(Mutex::new(BTreeSet::new()));
    let wrong_digest_steps = Arc::new(Mutex::new(BTreeSet::new()));
    let tamper_builders = Arc::new(Mutex::new(BTreeSet::new()));
    let executor = Arc::new(TestExecutor {
        keypair: keypair.clone(),
        transfer: transfer.clone(),
        fail_steps: fail_steps.clone(),
        wrong_digest_steps: wrong_digest_steps.clone(),
        tamper_builders: tamper_builders.clone(),
    });
    let adapter: Arc<dyn BuildSystemAdapter> = Arc::new(TestAdapter {
        descriptor: descriptor(),
        executor: Some(executor as Arc<dyn BuildStepExecutorPort>),
        verifier: Some(Arc::new(TestVerifier)),
    });
    let registry = Arc::new(InMemoryBuildAdapterRegistry::with_adapters([adapter]).unwrap());
    let store = Arc::new(PrivateBuildBuilderStateStore::new(state_root));
    let events = Arc::new(RecordingEvents::default());
    let usage = Arc::new(RecordingUsage::default());
    let audit = Arc::new(RecordingAudit::default());
    let worker = Arc::new(
        BuildBuilderWorker::new(BuildBuilderWorkerConfig {
            keypair: keypair.clone(),
            config,
            binding: BuildNodeBinding {
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
            },
            coordinator_allowlist: Vec::new(),
            registry,
            artifacts: transfer,
            state_store: store.clone(),
            policy,
            events: Some(events.clone() as Arc<dyn BuildEventSinkPort>),
            usage: Some(usage.clone() as Arc<dyn BuildUsagePort>),
            audit: Some(audit.clone() as Arc<dyn AuditStorePort>),
        })
        .await
        .unwrap(),
    );
    BuilderNode {
        keypair,
        worker,
        store,
        fail_steps,
        wrong_digest_steps,
        tamper_builders,
        events,
        usage,
        audit,
    }
}

type Handles = Arc<Mutex<BTreeMap<NodeId, Arc<BuildBuilderWorker>>>>;

#[derive(Default)]
struct TestTransport {
    coordinator_id: Mutex<Option<NodeId>>,
    builders: Handles,
    offline: Mutex<BTreeSet<NodeId>>,
    results: Mutex<VecDeque<BuildStepResult>>,
    cancels: Mutex<Vec<BuildCancel>>,
}

impl TestTransport {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            coordinator_id: Mutex::new(None),
            builders: Arc::new(Mutex::new(BTreeMap::new())),
            offline: Mutex::new(BTreeSet::new()),
            results: Mutex::new(VecDeque::new()),
            cancels: Mutex::new(Vec::new()),
        })
    }

    fn register(&self, node_id: NodeId, worker: Arc<BuildBuilderWorker>) {
        self.builders.lock().unwrap().insert(node_id, worker);
    }

    fn set_coordinator(&self, node_id: NodeId) {
        *self.coordinator_id.lock().unwrap() = Some(node_id);
    }

    fn set_offline(&self, node_id: NodeId) {
        self.offline.lock().unwrap().insert(node_id);
    }
}

#[async_trait]
impl BuildTransportPort for TestTransport {
    async fn send_lease(
        &self,
        builder_node_id: NodeId,
        lease: &BuildLease,
    ) -> Result<nod_domain::build::BuildLeaseAck, NodError> {
        if self.offline.lock().unwrap().contains(&builder_node_id) {
            return Err(NodError::transport(
                "transport.unavailable",
                "builder is offline",
            ));
        }
        let worker = self
            .builders
            .lock()
            .unwrap()
            .get(&builder_node_id)
            .cloned()
            .ok_or_else(|| NodError::transport("transport.unavailable", "builder missing"))?;
        let coordinator = self.coordinator_id.lock().unwrap().unwrap();
        let at = lease.issued_at;
        let ack = worker.handle_lease(lease.clone(), coordinator, at).await?;
        if ack.accepted {
            let results = worker.execute_lease(&lease.lease_id, at).await?;
            self.results.lock().unwrap().extend(results);
        }
        Ok(ack)
    }

    async fn send_cancel(
        &self,
        builder_node_id: NodeId,
        cancel: &BuildCancel,
    ) -> Result<(), NodError> {
        self.cancels.lock().unwrap().push(cancel.clone());
        let worker = self.builders.lock().unwrap().get(&builder_node_id).cloned();
        let coordinator = *self.coordinator_id.lock().unwrap();
        if let (Some(worker), Some(coordinator)) = (worker, coordinator) {
            let _ = worker
                .handle_cancel(cancel, coordinator, cancel.issued_at)
                .await;
        }
        Ok(())
    }

    async fn send_progress(
        &self,
        _peer_node_id: NodeId,
        _progress: &BuildProgress,
    ) -> Result<(), NodError> {
        Ok(())
    }

    async fn send_step_result(
        &self,
        coordinator_node_id: NodeId,
        result: &BuildStepResult,
    ) -> Result<BuildStepResultAck, NodError> {
        let _ = (coordinator_node_id, result);
        Err(NodError::capability(
            "capability.unavailable",
            "test transport does not deliver builder results",
        ))
    }

    async fn send_claim(
        &self,
        coordinator_node_id: NodeId,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError> {
        let _ = coordinator_node_id;
        let _ = claim;
        Ok(None)
    }

    async fn take_step_results(
        &self,
        _coordinator_node_id: NodeId,
    ) -> Result<Vec<BuildStepResult>, NodError> {
        Ok(self.results.lock().unwrap().drain(..).collect())
    }

    async fn deliver_result_ack(
        &self,
        builder_node_id: NodeId,
        ack: &BuildStepResultAck,
    ) -> Result<(), NodError> {
        let worker = self.builders.lock().unwrap().get(&builder_node_id).cloned();
        let coordinator = *self.coordinator_id.lock().unwrap();
        if let (Some(worker), Some(coordinator)) = (worker, coordinator) {
            worker
                .handle_result_ack(ack, coordinator, ack.issued_at)
                .await?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct RecordingEvents(Mutex<Vec<BuildLifecycleEvent>>);
impl BuildEventSinkPort for RecordingEvents {
    fn emit(&self, event: &BuildLifecycleEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

#[derive(Default)]
struct RecordingUsage(Mutex<Vec<BuildUsageRecord>>);
impl BuildUsagePort for RecordingUsage {
    fn record_usage(&self, record: &BuildUsageRecord) -> Result<(), NodError> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
struct RecordingAudit(Mutex<Vec<AuditEntry>>);
#[async_trait]
impl AuditStorePort for RecordingAudit {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.0.lock().unwrap().push(entry);
        Ok(())
    }
    async fn entries(
        &self,
        _host: Option<String>,
        _limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        Ok(Vec::new())
    }
}

struct DenyBuildPolicy {
    deny_action: String,
}
#[async_trait]
impl BuildPolicyPort for DenyBuildPolicy {
    async fn authorize(
        &self,
        context: &BuildPolicyContext,
    ) -> Result<BuildPolicyDecision, NodError> {
        if context.action == self.deny_action {
            Ok(BuildPolicyDecision::Deny {
                detail: "policy denied build action".into(),
            })
        } else {
            Ok(BuildPolicyDecision::Allow)
        }
    }
}

struct CoordinatorHarness {
    coordinator: Arc<BuildCampaignCoordinator>,
    events: Arc<RecordingEvents>,
    usage: Arc<RecordingUsage>,
    audit: Arc<RecordingAudit>,
}

fn make_coordinator(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    transport: Arc<TestTransport>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
) -> CoordinatorHarness {
    make_coordinator_with_config(state_root, transfer, transport, policy, builder_config(2))
}

fn make_coordinator_with_config(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    transport: Arc<TestTransport>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    config: BuildConfig,
) -> CoordinatorHarness {
    let keypair = Arc::new(NodeKeypair::from_secret_bytes([1; 32]));
    transport.set_coordinator(keypair.node_id());
    let adapter: Arc<dyn BuildSystemAdapter> = Arc::new(TestAdapter {
        descriptor: descriptor(),
        executor: None,
        verifier: Some(Arc::new(TestVerifier)),
    });
    let registry = Arc::new(InMemoryBuildAdapterRegistry::with_adapters([adapter]).unwrap());
    let events = Arc::new(RecordingEvents::default());
    let usage = Arc::new(RecordingUsage::default());
    let audit = Arc::new(RecordingAudit::default());
    let coordinator = Arc::new(BuildCampaignCoordinator::new(
        BuildCampaignCoordinatorConfig {
            keypair,
            config,
            binding: BuildNodeBinding {
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
            },
            state_store: Arc::new(JsonBuildCampaignStore::new(state_root)),
            lock: Some(Arc::new(FileBuildCampaignLock::new(state_root))),
            artifacts: transfer,
            transport,
            registry,
            policy,
            events: Some(events.clone() as Arc<dyn BuildEventSinkPort>),
            usage: Some(usage.clone() as Arc<dyn BuildUsagePort>),
            audit: Some(audit.clone() as Arc<dyn AuditStorePort>),
        },
    ));
    CoordinatorHarness {
        coordinator,
        events,
        usage,
        audit,
    }
}

fn campaign_id(name: &str) -> CampaignId {
    CampaignId::parse(name).unwrap()
}

#[tokio::test]
async fn coordinator_executes_batched_dag_with_artifacts_gc_roots_events_and_usage() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport.clone(), None);
    let graph = build_graph();
    let plan = build_plan(
        &graph,
        vec![
            candidate("builder-a", a_id, 2),
            candidate("builder-b", b_id, 2),
        ],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy {
            enabled: true,
            max_steps_per_batch: 4,
            max_total_slots: 4,
        },
        2,
    );
    let at = from_unix_secs(1_700_000_000);
    let id = campaign_id("campaign-batched");
    let state_doc = harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at)
        .await
        .unwrap();
    assert_eq!(state_doc.phase, BuildCampaignPhase::Planned);
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "state: {done:?}");
    for step in done.steps.values() {
        assert_eq!(step.status, BuildStepStatus::Done, "step {}", step.step_id);
        assert!(!step.outputs.is_empty());
    }
    // Leaf steps were batched into one lease; parent got a second lease.
    assert_eq!(done.leases.len(), 2, "leases: {done:?}");
    assert_eq!(done.leases[0].step_ids.len(), 2);
    assert_eq!(
        done.steps[&StepId::parse("leaf-a").unwrap()].attempts.len(),
        1
    );
    assert_eq!(
        done.steps[&StepId::parse("parent").unwrap()].attempts.len(),
        1
    );
    assert_eq!(done.usage.outputs_count, 3);
    // GC-root leases acquired for upstream/output native locators and released.
    assert!(transfer.acquired.load(Ordering::SeqCst) > 0);
    assert_eq!(
        transfer.acquired.load(Ordering::SeqCst),
        transfer.released.load(Ordering::SeqCst)
    );
    assert!(transfer.roots.lock().unwrap().is_empty());
    assert!(done.gc_root_leases.is_empty());
    // Events/audit/usage recorded without secrets.
    let events = harness.events.0.lock().unwrap().clone();
    assert!(events
        .iter()
        .any(|e| matches!(e, BuildLifecycleEvent::CampaignPlanned { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, BuildLifecycleEvent::CampaignStarted { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, BuildLifecycleEvent::CampaignCompleted { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, BuildLifecycleEvent::LeaseIssued { .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, BuildLifecycleEvent::StepVerified { .. })));
    assert!(harness
        .audit
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|entry| entry.operation == AuditOperation::build()));
    let usage = harness.usage.0.lock().unwrap();
    assert_eq!(usage.len(), 3);
    // Shared state permissions and private builder state permissions.
    use std::os::unix::fs::PermissionsExt;
    let campaign_path = JsonBuildCampaignStore::new(&state)
        .document_path(&id)
        .unwrap();
    assert_eq!(
        std::fs::metadata(&campaign_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o660
    );
    let builder_state_path = [builder_a.store.path(), builder_b.store.path()]
        .into_iter()
        .find(|path| path.exists())
        .expect("at least one builder persisted private state");
    assert_eq!(
        std::fs::metadata(builder_state_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[tokio::test]
async fn cache_presence_skips_verified_steps_and_untrusted_presence_rebuilds() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let b_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(b_id, builder.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport, None);
    let graph = build_graph();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", b_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let leaf_a_payload = step_payload("leaf-a");
    let artifact_ref = transfer.put_output(&leaf_a_payload).await;
    transfer.set_cached(
        "leaf-a",
        vec![CachedOutputPresence {
            output: OutputName::parse("out").unwrap(),
            present: true,
            canonical_digest: Some(output_digest(&leaf_a_payload)),
            reference: Some(BuildContentRef::Artifact(ArtifactRef {
                content_hash: artifact_ref.content_hash,
                size_bytes: artifact_ref.size_bytes,
                artifact_id: Some("cached-leaf-a".into()),
                native_locator: Some(store_locator("cached-leaf-a")),
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            })),
            trusted: true,
            verification: Some(VerificationRecord::verified(
                VerificationMode::TrustedBuilder,
            )),
        }],
    );
    let id = campaign_id("campaign-cache");
    let at = from_unix_secs(1_700_000_000);
    let done = harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at)
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Planned);
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed);
    let leaf_a = &done.steps[&StepId::parse("leaf-a").unwrap()];
    assert_eq!(leaf_a.status, BuildStepStatus::SkippedCached);
    assert_eq!(leaf_a.usage.cache_hits, 1);
    assert!(done
        .leases
        .iter()
        .all(|lease| !lease.covers(&StepId::parse("leaf-a").unwrap())));

    // Untrusted cached presence is rebuilt instead of trusted.
    let transfer2 = Arc::new(TestTransfer::new(temp.path()));
    let builder2 = make_builder(
        temp.path().join("builder2").as_path(),
        transfer2.clone(),
        builder_config(2),
    )
    .await;
    let b2_id = builder2.keypair.node_id();
    let transport2 = TestTransport::new();
    transport2.register(b2_id, builder2.worker.clone());
    let harness2 = make_coordinator(&state, transfer2.clone(), transport2, None);
    transfer2.set_cached(
        "leaf-a",
        vec![CachedOutputPresence {
            output: OutputName::parse("out").unwrap(),
            present: true,
            canonical_digest: Some(output_digest(&leaf_a_payload)),
            reference: Some(BuildContentRef::Artifact(artifact_ref.clone())),
            trusted: false,
            verification: Some(VerificationRecord::verified(
                VerificationMode::TrustedBuilder,
            )),
        }],
    );
    let plan2 = build_plan(
        &graph,
        vec![candidate("builder-b", b2_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let id2 = campaign_id("campaign-cache-untrusted");
    let done2 = harness2
        .coordinator
        .run_campaign(&id2, &plan2, &graph, at)
        .await
        .unwrap();
    assert_eq!(done2.phase, BuildCampaignPhase::Completed);
    assert_eq!(
        done2.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Done
    );
}

#[tokio::test]
async fn retry_failover_offline_rejection_and_exhaustion() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport.clone(), None);
    let graph = build_graph();
    let candidates = vec![
        candidate("builder-a", a_id, 2),
        candidate("builder-b", b_id, 2),
    ];
    let plan = build_plan(
        &graph,
        candidates.clone(),
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        2,
    );
    let id = campaign_id("campaign-failover");
    let at = from_unix_secs(1_700_000_000);
    // Force the first selected builder to fail the leaf-a step; the retry
    // excludes it and succeeds on the other builder.
    let chosen = nod_domain::build::select_attempt_candidate(
        &id,
        &StepId::parse("leaf-a").unwrap(),
        1,
        &candidates,
        &test_adapter_id(),
        graph.step(&StepId::parse("leaf-a").unwrap()).unwrap(),
        VerificationMode::TrustedBuilder,
        &plan.trust,
        &BTreeSet::new(),
    )
    .unwrap()
    .node_id
    .unwrap();
    if chosen == a_id {
        builder_a.fail_steps.lock().unwrap().insert("leaf-a".into());
    } else {
        builder_b.fail_steps.lock().unwrap().insert("leaf-a".into());
    }
    let done = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(done.phase, BuildCampaignPhase::Completed, "state: {done:?}");
    let leaf = &done.steps[&StepId::parse("leaf-a").unwrap()];
    assert_eq!(leaf.status, BuildStepStatus::Done);
    assert_eq!(leaf.attempts.len(), 2);
    assert_eq!(
        leaf.attempts[0].status,
        nod_domain::build::BuildAttemptStatus::Failed
    );
    assert_eq!(
        leaf.attempts[1].status,
        nod_domain::build::BuildAttemptStatus::Succeeded
    );
    assert_ne!(
        leaf.attempts[0].builder_node_id,
        leaf.attempts[1].builder_node_id
    );

    // Offline builder failover: mark the first chosen builder offline.
    let transfer2 = Arc::new(TestTransfer::new(temp.path()));
    let ba2 = make_builder(
        temp.path().join("off-a").as_path(),
        transfer2.clone(),
        builder_config(2),
    )
    .await;
    let bb2 = make_builder(
        temp.path().join("off-b").as_path(),
        transfer2.clone(),
        builder_config(2),
    )
    .await;
    let a2_id = ba2.keypair.node_id();
    let b2_id = bb2.keypair.node_id();
    let transport2 = TestTransport::new();
    transport2.register(a2_id, ba2.worker.clone());
    transport2.register(b2_id, bb2.worker.clone());
    let harness2 = make_coordinator(&state, transfer2.clone(), transport2.clone(), None);
    let candidates2 = vec![candidate("off-a", a2_id, 2), candidate("off-b", b2_id, 2)];
    let plan2 = build_plan(
        &graph,
        candidates2.clone(),
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        1,
    );
    let id2 = campaign_id("campaign-offline");
    let chosen2 = nod_domain::build::select_attempt_candidate(
        &id2,
        &StepId::parse("leaf-b").unwrap(),
        1,
        &candidates2,
        &test_adapter_id(),
        graph.step(&StepId::parse("leaf-b").unwrap()).unwrap(),
        VerificationMode::TrustedBuilder,
        &plan2.trust,
        &BTreeSet::new(),
    )
    .unwrap()
    .node_id
    .unwrap();
    transport2.set_offline(chosen2);
    let done2 = harness2
        .coordinator
        .run_campaign(&id2, &plan2, &graph, at)
        .await
        .unwrap();
    assert_eq!(
        done2.phase,
        BuildCampaignPhase::Completed,
        "state: {done2:?}"
    );
    let leaf_b = &done2.steps[&StepId::parse("leaf-b").unwrap()];
    assert_eq!(leaf_b.attempts.len(), 2);
    assert_eq!(
        leaf_b.attempts[0].status,
        nod_domain::build::BuildAttemptStatus::Rejected
    );
    // exhausted retries fail campaign
    let transfer3 = Arc::new(TestTransfer::new(temp.path()));
    let bc = make_builder(
        temp.path().join("exhaust").as_path(),
        transfer3.clone(),
        builder_config(2),
    )
    .await;
    let c_id = bc.keypair.node_id();
    bc.fail_steps.lock().unwrap().insert("leaf-a".into());
    let transport3 = TestTransport::new();
    transport3.register(c_id, bc.worker.clone());
    let harness3 = make_coordinator(&state, transfer3.clone(), transport3, None);
    let plan3 = build_plan(
        &graph,
        vec![candidate("builder-c", c_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let id3 = campaign_id("campaign-exhaust");
    let failed = harness3
        .coordinator
        .run_campaign(&id3, &plan3, &graph, at)
        .await
        .unwrap();
    assert_eq!(failed.phase, BuildCampaignPhase::Failed);
    assert_eq!(
        failed.steps[&StepId::parse("leaf-a").unwrap()].status,
        BuildStepStatus::Failed
    );
}

#[tokio::test]
async fn content_addressed_mismatch_quarantines_outputs_and_policy_denial_is_typed() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let b_id = builder.keypair.node_id();
    builder
        .wrong_digest_steps
        .lock()
        .unwrap()
        .insert("leaf-a".into());
    let transport = TestTransport::new();
    transport.register(b_id, builder.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport, None);
    let graph = build_graph();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", b_id, 2)],
        VerificationMode::ContentAddressed,
        BuildBatchingPolicy::default(),
        0,
    );
    let id = campaign_id("campaign-ca");
    let at = from_unix_secs(1_700_000_000);
    let failed = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(
        failed.phase,
        BuildCampaignPhase::Failed,
        "state: {failed:?}"
    );
    let leaf = &failed.steps[&StepId::parse("leaf-a").unwrap()];
    assert_eq!(leaf.status, BuildStepStatus::Failed);
    let code = leaf.failure.as_ref().unwrap().code.as_str();
    assert!(code == "build.output_mismatch" || code == "build.verification_failed");
    assert!(harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::VerificationFailed { .. })));
    assert!(!harness
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::CampaignCompleted { .. })));
    assert!(failed.gc_root_leases.is_empty());

    // Coordinator policy denial before any lease is issued.
    let state2 = temp.path().join("state-policy");
    let transfer2 = Arc::new(TestTransfer::new(temp.path()));
    let builder2 = make_builder(
        temp.path().join("builder-policy").as_path(),
        transfer2.clone(),
        builder_config(2),
    )
    .await;
    let b2_id = builder2.keypair.node_id();
    let transport2 = TestTransport::new();
    transport2.register(b2_id, builder2.worker.clone());
    let deny = Arc::new(DenyBuildPolicy {
        deny_action: build_action::PLAN.into(),
    });
    let harness2 = make_coordinator(&state2, transfer2, transport2, Some(deny));
    let plan2 = build_plan(
        &graph,
        vec![candidate("builder-a", b2_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let id2 = campaign_id("campaign-policy");
    let error = harness2
        .coordinator
        .start_campaign(Some(&id2), &plan2, &graph, false, at)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::PolicyDenied(_))
    ));
    assert!(harness2
        .events
        .0
        .lock()
        .unwrap()
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::PolicyDenied { .. })));
}

#[allow(clippy::too_many_arguments)]
fn signed_lease(
    coord: &NodeKeypair,
    builder: &NodeKeypair,
    campaign: &str,
    lease_id: &str,
    steps: &[&str],
    token: u64,
    nonce_byte: u8,
    issued: Timestamp,
    expires: Timestamp,
) -> BuildLease {
    let mut lease = BuildLease {
        schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
        lease_id: LeaseId::parse(lease_id).unwrap(),
        campaign_id: CampaignId::parse(campaign).unwrap(),
        plan_hash: nod_domain::build::BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
        graph_digest: nod_domain::build::GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
        steps: steps
            .iter()
            .map(|id| BuildLeaseStep {
                step_id: StepId::parse(id).unwrap(),
                attempt: 1,
                action_digest: ArtifactHash::of_bytes(step_payload(id).as_slice()),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            })
            .collect(),
        input_refs: Vec::new(),
        verification: VerificationMode::TrustedBuilder,
        coordinator_node_id: coord.node_id(),
        builder_node_id: builder.node_id(),
        authority_id: AuthorityId::parse("authority-1").unwrap(),
        authority_epoch: 1,
        authority_sequence: token,
        fencing_token: token,
        nonce: Nonce::from_bytes([nonce_byte; 32]),
        issued_at: issued,
        expires_at: expires,
        policy_constraints: BTreeMap::new(),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        graph_ref: None,
        signature: None,
    };
    lease.sign(coord).unwrap();
    lease
}

#[tokio::test]
async fn builder_admission_slots_quotas_duplicate_replay_cancel_and_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let other_coord = NodeKeypair::from_secret_bytes([4; 32]);
    let mut config = builder_config(2);
    config.coordinator_quotas = BTreeMap::from([(format!("node:{}", coord.node_id().to_hex()), 1)]);
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        config,
    )
    .await;
    let issued = from_unix_secs(1_700_000_000);
    let expires = from_unix_secs(1_700_000_060);
    let now_ts = from_unix_secs(1_700_000_010);

    let first = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-1",
        "lease-1",
        &["leaf"],
        1,
        1,
        issued,
        expires,
    );
    let ack = builder
        .worker
        .handle_lease(first.clone(), coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(ack.accepted && ack.queued);
    assert_eq!(builder.worker.active_slots().await, 1);
    // Exact duplicate lease ack is idempotent.
    let duplicate = builder
        .worker
        .handle_lease(first.clone(), coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(duplicate.accepted);
    // Per-coordinator quota rejects a second accepted lease.
    let second = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-1",
        "lease-2",
        &["leaf-b"],
        2,
        2,
        issued,
        expires,
    );
    let rejected = builder
        .worker
        .handle_lease(second, coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.quota_exceeded")
    );
    // Unknown coordinator has no explicit grant.
    let unapproved = signed_lease(
        &other_coord,
        &builder.keypair,
        "campaign-2",
        "lease-3",
        &["leaf"],
        1,
        3,
        issued,
        expires,
    );
    let rejected = builder
        .worker
        .handle_lease(unapproved, other_coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.quota_exceeded")
    );
    // Nonce replay with a new lease id is rejected without mutating state.
    let replay = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-1",
        "lease-replay",
        &["leaf"],
        2,
        1,
        issued,
        expires,
    );
    let rejected = builder
        .worker
        .handle_lease(replay, coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.lease_conflict")
    );
    // Global slots: two slots consumed by one 2-slot lease, next rejected.
    let temp2 = tempfile::tempdir().unwrap();
    let transfer2 = Arc::new(TestTransfer::new(temp2.path()));
    let mut config2 = builder_config(2);
    config2.coordinator_quotas =
        BTreeMap::from([(format!("node:{}", coord.node_id().to_hex()), 2)]);
    let builder2 = make_builder(
        temp2.path().join("builder2").as_path(),
        transfer2.clone(),
        config2,
    )
    .await;
    let mut big = signed_lease(
        &coord,
        &builder2.keypair,
        "campaign-big",
        "lease-big",
        &["leaf-a"],
        1,
        9,
        issued,
        expires,
    );
    big.steps[0].requirements.slots = 2;
    big.signature = None;
    big.sign(&coord).unwrap();
    let ack = builder2
        .worker
        .handle_lease(big, coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(ack.accepted);
    let next = signed_lease(
        &coord,
        &builder2.keypair,
        "campaign-big",
        "lease-next",
        &["leaf-b"],
        2,
        10,
        issued,
        expires,
    );
    let rejected = builder2
        .worker
        .handle_lease(next, coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.slot_exhausted")
    );

    // Cancellation stops execution best-effort and frees slots.
    let mut cancel = BuildCancel {
        schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
        lease_id: first.lease_id.clone(),
        campaign_id: first.campaign_id.clone(),
        step_ids: vec![StepId::parse("leaf").unwrap()],
        coordinator_node_id: coord.node_id(),
        authority_id: AuthorityId::parse("authority-1").unwrap(),
        authority_epoch: 1,
        authority_sequence: 1,
        fencing_token: 1,
        reason: "operator".into(),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: now_ts,
        expires_at: expires,
        nonce: Nonce::from_bytes([99; 32]),
        signature: None,
    };
    cancel.sign(&coord).unwrap();
    builder
        .worker
        .handle_cancel(&cancel, coord.node_id(), now_ts)
        .await
        .unwrap();
    let snapshot = builder.worker.state_snapshot().await;
    assert_eq!(
        snapshot.lease(&first.lease_id).unwrap().status,
        BuilderLeaseStatus::Cancelled
    );
    assert_eq!(builder.worker.active_slots().await, 0);
    let error = builder
        .worker
        .execute_lease(&first.lease_id, now_ts)
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Build(BuildError::Cancelled(_))));

    // Restart recovery marks interrupted active leases failed with signed
    // results retained for idempotent resend; result ack clears replay state.
    let temp3 = tempfile::tempdir().unwrap();
    let transfer3 = Arc::new(TestTransfer::new(temp3.path()));
    let mut config3 = builder_config(2);
    config3.coordinator_quotas =
        BTreeMap::from([(format!("node:{}", coord.node_id().to_hex()), 2)]);
    let builder3 = make_builder(
        temp3.path().join("builder3").as_path(),
        transfer3.clone(),
        config3.clone(),
    )
    .await;
    let active = signed_lease(
        &coord,
        &builder3.keypair,
        "campaign-crash",
        "lease-crash",
        &["leaf"],
        1,
        11,
        issued,
        expires,
    );
    builder3
        .worker
        .handle_lease(active.clone(), coord.node_id(), now_ts)
        .await
        .unwrap();
    let interrupted = builder3
        .worker
        .recover_after_restart(from_unix_secs(1_700_000_020))
        .await
        .unwrap();
    assert_eq!(interrupted, vec![active.lease_id.clone()]);
    let unacked = builder3.worker.unacked_results().await;
    assert_eq!(unacked.len(), 1);
    assert_eq!(unacked[0].status, BuildStepResultStatus::Failed);
    let mut result_ack = BuildStepResultAck {
        schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
        campaign_id: active.campaign_id.clone(),
        step_id: StepId::parse("leaf").unwrap(),
        attempt: 1,
        lease_id: Some(active.lease_id.clone()),
        fencing_token: Some(active.fencing_token),
        accepted: true,
        duplicate: false,
        retain_outputs: false,
        code: None,
        message: None,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: from_unix_secs(1_700_000_021),
        expires_at: from_unix_secs(1_700_000_060),
        nonce: Nonce::from_bytes([12; 32]),
        coordinator_node_id: coord.node_id(),
        signature: None,
    };
    result_ack.sign(&coord).unwrap();
    builder3
        .worker
        .handle_result_ack(&result_ack, coord.node_id(), from_unix_secs(1_700_000_021))
        .await
        .unwrap();
    assert!(builder3.worker.unacked_results().await.is_empty());
    assert!(builder3.store.load().await.unwrap().is_some());
}

#[tokio::test]
async fn campaign_resume_corruption_lock_duplicate_and_stale_result_rejection() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let b_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(b_id, builder.worker.clone());
    let harness = make_coordinator(&state_root, transfer.clone(), transport, None);
    let graph = build_graph();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", b_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let id = campaign_id("campaign-resume");
    let at = from_unix_secs(1_700_000_000);
    let started = harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at)
        .await
        .unwrap();
    assert_eq!(started.phase, BuildCampaignPhase::Planned);
    let resumed = harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, true, at)
        .await
        .unwrap();
    assert_eq!(resumed.resume.resume_count, 1);
    // Changed plan/graph is rejected typed.
    let mut changed_graph = graph.clone();
    changed_graph.source.revision = "rev-2".into();
    changed_graph.normalize();
    changed_graph.digest = changed_graph.compute_digest().unwrap();
    let changed_plan = build_plan(
        &changed_graph,
        vec![candidate("builder-a", b_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let error = harness
        .coordinator
        .start_campaign(Some(&id), &changed_plan, &changed_graph, true, at)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::PlanMismatch(_))
            | NodError::Build(BuildError::ResumeMismatch(_))
    ));
    // Per-campaign lock excludes another coordinator.
    let lock = FileBuildCampaignLock::new(&state_root);
    let _held = lock.lock_campaign(&id).await.unwrap();
    let error = harness
        .coordinator
        .cancel_campaign(&id, Some("test".into()), at)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::LeaseConflict(_))
    ));
    drop(_held);
    // Corrupt campaign document is rejected typed.
    let store = JsonBuildCampaignStore::new(&state_root);
    let path = store.document_path(&id).unwrap();
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"{ not json").unwrap();
    let error = store.load(&id).await.unwrap_err();
    assert!(matches!(
        error,
        NodError::Build(BuildError::StateInconsistent(_))
    ));
    std::fs::write(&path, original).unwrap();

    // Duplicate and stale/tampered step results.
    let mut state = BuildCampaignState::from_plan(id.clone(), &plan, &graph, 1, at).unwrap();
    state
        .apply_event(BuildStateEvent::CampaignStarted { at })
        .unwrap();
    state
        .apply_event(BuildStateEvent::StepReady {
            step_id: StepId::parse("leaf-a").unwrap(),
            at,
        })
        .unwrap();
    let coord_key = NodeKeypair::from_secret_bytes([1; 32]);
    state
        .apply_event(BuildStateEvent::LeaseIssued {
            step_id: StepId::parse("leaf-a").unwrap(),
            lease_id: LeaseId::parse("lease-result").unwrap(),
            coordinator_node_id: coord_key.node_id(),
            builder_node_id: b_id,
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            expires_at: from_unix_secs(1_700_000_060),
            at,
        })
        .unwrap();
    state
        .apply_event(BuildStateEvent::StepRunning {
            step_id: StepId::parse("leaf-a").unwrap(),
            lease_id: LeaseId::parse("lease-result").unwrap(),
            fencing_token: 1,
            at,
        })
        .unwrap();
    let payload = step_payload("leaf-a");
    let artifact = transfer.put_output(&payload).await;
    let mut evidence = BuildOutputEvidence {
        output: OutputName::parse("out").unwrap(),
        reference: BuildContentRef::Artifact(ArtifactRef {
            content_hash: artifact.content_hash,
            size_bytes: artifact.size_bytes,
            artifact_id: Some("artifact-leaf-a".into()),
            native_locator: Some(store_locator("leaf-a")),
            manifest_hash: None,
            source_ticket: None,
            signatures: Vec::new(),
        }),
        canonical_digest: output_digest(&payload),
        provenance: BuildProvenance {
            step_id: StepId::parse("leaf-a").unwrap(),
            graph_digest: graph.digest.clone(),
            builder_node_id: b_id,
            adapter_id: test_adapter_id(),
            action_digest: graph
                .step(&StepId::parse("leaf-a").unwrap())
                .unwrap()
                .action
                .action_digest()
                .unwrap(),
            input_digests: Vec::new(),
            lease_id: Some(LeaseId::parse("lease-result").unwrap()),
            fencing_token: Some(1),
        },
        verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
        builder_signature: None,
    };
    evidence.sign(&builder.keypair).unwrap();
    let mut result = BuildStepResult::succeeded(
        graph.digest.clone(),
        StepId::parse("leaf-a").unwrap(),
        1,
        b_id,
        vec![evidence],
        BuildUsage {
            outputs_count: 1,
            ..BuildUsage::default()
        },
    );
    result.campaign_id = Some(id.clone());
    result.plan_hash = Some(plan.plan_hash.clone());
    result.lease_id = Some(LeaseId::parse("lease-result").unwrap());
    result.fencing_token = Some(1);
    result.authority_id = Some(AuthorityId::parse("authority-1").unwrap());
    result.authority_epoch = Some(1);
    result.authority_sequence = Some(1);
    result.tenant = Some("acme".into());
    result.trust_domain = Some("default".into());
    result.completed_at = at;
    result.nonce = Some(Nonce::from_bytes([44; 32]));
    result.expires_at = Some(from_unix_secs(1_700_000_300));
    result.sign(&builder.keypair).unwrap();
    let applied = harness
        .coordinator
        .apply_result_with_state(&mut state, &id, &plan, &graph, &result, Some(b_id), at)
        .await
        .unwrap();
    assert!(applied.ack.accepted);
    assert!(!applied.duplicate);
    let duplicate = harness
        .coordinator
        .apply_result_with_state(&mut state, &id, &plan, &graph, &result, Some(b_id), at)
        .await
        .unwrap();
    assert!(duplicate.ack.accepted && duplicate.ack.duplicate);
    let mut stale_epoch_state = state.clone();
    stale_epoch_state.authority_epoch = 2;
    stale_epoch_state.authority_sequence = 0;
    let rejected_epoch = harness
        .coordinator
        .apply_result_with_state(
            &mut stale_epoch_state,
            &id,
            &plan,
            &graph,
            &result,
            Some(b_id),
            at,
        )
        .await
        .unwrap();
    assert!(!rejected_epoch.ack.accepted);
    assert!(rejected_epoch
        .ack
        .code
        .as_deref()
        .is_some_and(|code| code == "build.stale_fencing" || code == "build.authority_lost"));
    let mut stale = result.clone();
    stale.fencing_token = Some(99);
    stale.sign(&builder.keypair).unwrap();
    let rejected = harness
        .coordinator
        .apply_result_with_state(&mut state, &id, &plan, &graph, &stale, Some(b_id), at)
        .await
        .unwrap();
    assert!(!rejected.ack.accepted);
    assert!(rejected
        .ack
        .code
        .as_deref()
        .is_some_and(|code| code == "build.stale_fencing" || code == "build.output_conflict"));
    let mut tampered = result.clone();
    tampered.attempt = 2;
    let error = match harness
        .coordinator
        .apply_result_with_state(&mut state, &id, &plan, &graph, &tampered, Some(b_id), at)
        .await
    {
        Ok(_) => panic!("tampered result must be rejected"),
        Err(error) => error,
    };
    assert!(matches!(
        error,
        NodError::Build(BuildError::StateInconsistent(_))
    ));
    // Campaign cancellation releases GC roots and transitions phase.
    let cancelled = harness
        .coordinator
        .cancel_campaign(&id, Some("operator stop".into()), at)
        .await
        .unwrap();
    assert_eq!(cancelled.phase, BuildCampaignPhase::Cancelled);
    assert!(cancelled.gc_root_leases.is_empty());
}

#[tokio::test]
async fn claim_progress_renewal_and_cancel_broadcast() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let b_id = builder.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(b_id, builder.worker.clone());
    let harness = make_coordinator(&state_root, transfer.clone(), transport.clone(), None);
    let graph = build_graph();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", b_id, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    let id = campaign_id("campaign-claim");
    let at = from_unix_secs(1_700_000_000);
    let started = harness
        .coordinator
        .start_campaign(Some(&id), &plan, &graph, false, at)
        .await
        .unwrap();
    assert_eq!(started.phase, BuildCampaignPhase::Planned);
    // Start the campaign by one tick with a builder claim unavailable? First
    // tick starts it and would dispatch if result drained; use pause/claim by
    // adding a claim directly before run:
    let mut claim = BuildClaim {
        schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
        claim_id: "claim-1".into(),
        builder_node_id: b_id,
        available_slots: 2,
        adapters: vec![test_adapter_id()],
        platforms: vec![PlatformLabel::parse("linux").unwrap()],
        features: vec![FeatureLabel::parse("kvm").unwrap()],
        verification_modes: vec![VerificationMode::TrustedBuilder],
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: at,
        expires_at: from_unix_secs(1_700_000_060),
        nonce: Nonce::from_bytes([55; 32]),
        signature: None,
    };
    claim.sign(&builder.keypair).unwrap();
    // Queue ready state via a first tick with all builders offline so the
    // campaign starts without leasing, then claim.
    transport.set_offline(b_id);
    let state = harness
        .coordinator
        .tick_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(state.phase, BuildCampaignPhase::Running);
    transport.offline.lock().unwrap().clear();
    let claim_lease = harness
        .coordinator
        .handle_claim(&claim, b_id, at)
        .await
        .unwrap()
        .expect("claim must receive a lease");
    assert_eq!(claim_lease.builder_node_id, b_id);
    let mut progress = BuildProgress {
        schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
        lease_id: claim_lease.lease_id.clone(),
        campaign_id: id.clone(),
        builder_node_id: b_id,
        authority_id: claim_lease.authority_id.clone(),
        authority_epoch: claim_lease.authority_epoch,
        authority_sequence: claim_lease.authority_sequence,
        fencing_token: claim_lease.fencing_token,
        progress_seq: 1,
        phase: BuildProgressPhase::Heartbeat,
        percent: Some(25),
        renew_requested: true,
        requested_expires_at: Some(claim_lease.expires_at + chrono::Duration::seconds(30)),
        detail: None,
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        issued_at: at,
        expires_at: from_unix_secs(1_700_000_060),
        nonce: Nonce::from_bytes([56; 32]),
        signature: None,
    };
    progress.sign(&builder.keypair).unwrap();
    harness
        .coordinator
        .handle_progress(&progress, b_id, at)
        .await
        .unwrap();
    // Replayed claim nonce is rejected typed before issuing another lease.
    let replay = harness
        .coordinator
        .handle_claim(&claim, b_id, at)
        .await
        .unwrap_err();
    assert!(matches!(
        replay,
        NodError::Policy { ref code, .. } if code == "policy.replay"
    ));
    let state = harness
        .coordinator
        .campaign_status(&id)
        .await
        .unwrap()
        .unwrap();
    let record = state
        .leases
        .iter()
        .find(|record| record.lease_id == claim_lease.lease_id)
        .unwrap();
    assert!(record.expires_at > claim_lease.expires_at);
    assert_eq!(record.status, BuildLeaseRecordStatus::Issued);
    let cancelled = harness
        .coordinator
        .cancel_campaign(&id, Some("operator cancel".into()), at)
        .await
        .unwrap();
    assert_eq!(cancelled.phase, BuildCampaignPhase::Cancelled);
    assert_eq!(transport.cancels.lock().unwrap().len(), 1);
}

#[test]
fn build_plan_catalog_operation_previews_without_building() {
    // The catalog preview operation is exercised through the application
    // context in unit tests; here verify the DTO round-trips into the planner
    // request shape used by CLI/MCP.
    let graph = build_graph();
    let builder = NodeKeypair::from_secret_bytes([7; 32]).node_id();
    let plan = build_plan(
        &graph,
        vec![candidate("builder-a", builder, 2)],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    );
    assert_eq!(plan.verify_against_graph(&graph), Ok(()));
    let request = DistributedBuildPlanRequest {
        request: BuildRequest {
            adapter_id: test_adapter_id(),
            source: graph.source.clone(),
            targets: vec![TargetSelector::parse("parent").unwrap()],
            verification: Some(VerificationMode::TrustedBuilder),
            constraints: BuildRequestConstraints::default(),
            authority: None,
            campaign_id: None,
            metadata: BTreeMap::new(),
        },
        mode: DistributedBuildMode::Required,
        verification: VerificationMode::TrustedBuilder,
        planner_config: nod_domain::ports::build::BuildPlannerConfig::empty(),
        pool_selectors: vec!["tag:builder".into()],
        candidates: vec![candidate("builder-a", builder, 2)],
        trust: plan.trust.clone(),
        authority: plan.authority.clone(),
        limits: plan.limits.clone(),
        metadata: BTreeMap::new(),
    };
    let encoded = serde_json::to_value(&request).unwrap();
    let decoded: DistributedBuildPlanRequest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded, request);
    let _ = BuildPlanPreviewSelection::Disabled;
    let _ = OperationsContext::bare(".");
    let _ = (
        BuildPlanPreviewInput { request },
        preview_build_plan,
        BuildStateEvent::CampaignStarted {
            at: from_unix_secs(1),
        },
        BuildLeaseIdentity {
            lease_id: LeaseId::parse("l").unwrap(),
            authority_id: AuthorityId::parse("a").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            builder_node_id: builder,
        },
    );
}

#[tokio::test]
async fn d3_rebuild_verify_requires_explicit_metadata_and_independent_second_builder() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(1),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(1),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport, None);
    let at = from_unix_secs(1_700_000_000);

    // Missing explicit rebuild-verifiability metadata is a typed failure.
    let mut metadata_graph = rebuild_graph();
    for step in &mut metadata_graph.steps {
        step.requirements.rebuild_verifiability = RebuildVerifiability::NotSupported;
        step.normalize();
    }
    metadata_graph.normalize();
    metadata_graph.digest = metadata_graph.compute_digest().unwrap();
    let metadata_plan = build_plan(
        &metadata_graph,
        vec![
            candidate("builder-a", a_id, 1),
            candidate("builder-b", b_id, 1),
        ],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let error = harness
        .coordinator
        .start_campaign(
            Some(&campaign_id("rebuild-no-metadata")),
            &metadata_plan,
            &metadata_graph,
            false,
            at,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Build(BuildError::VerificationFailed(_))),
        "got {error:?}"
    );

    // A single distinct builder cannot satisfy independent rebuild verify.
    let graph = rebuild_graph();
    let single_plan = build_plan(
        &graph,
        vec![candidate("builder-a", a_id, 1)],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let error = harness
        .coordinator
        .start_campaign(
            Some(&campaign_id("rebuild-single-builder")),
            &single_plan,
            &graph,
            false,
            at,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Build(BuildError::VerificationFailed(_))),
        "got {error:?}"
    );

    let same_node_plan = build_plan(
        &graph,
        vec![
            candidate("builder-a", a_id, 1),
            candidate("builder-b", a_id, 1),
        ],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let error = harness
        .coordinator
        .start_campaign(
            Some(&campaign_id("rebuild-same-node")),
            &same_node_plan,
            &graph,
            false,
            at,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Build(BuildError::VerificationFailed(_))),
        "got {error:?}"
    );
}

#[tokio::test]
async fn d3_rebuild_verify_runs_independent_second_builder_and_compares_canonical_digests() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(&state, transfer.clone(), transport, None);
    let graph = rebuild_graph();
    let plan = build_plan(
        &graph,
        vec![
            candidate("builder-a", a_id, 2),
            candidate("builder-b", b_id, 2),
        ],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let id = campaign_id("rebuild-match");
    let at = from_unix_secs(1_700_000_000);
    let state = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(
        state.phase,
        BuildCampaignPhase::Completed,
        "{:?}",
        state.failure
    );
    let mut builders = BTreeSet::new();
    for step in state.steps.values() {
        assert_eq!(step.status, BuildStepStatus::Done);
        let record = step
            .rebuild_verify
            .as_ref()
            .expect("rebuild record persisted");
        assert_eq!(
            record.phase,
            nod_domain::build::state::RebuildVerifyPhase::Matched
        );
        let second = record
            .second_builder_node_id
            .expect("second independent builder recorded");
        assert_ne!(second, record.first_builder_node_id);
        builders.insert(record.first_builder_node_id);
        builders.insert(second);
        assert_eq!(
            step.verification.as_ref().unwrap().mode,
            VerificationMode::RebuildVerify
        );
        assert!(step.verification.as_ref().unwrap().verified);
    }
    assert_eq!(
        builders.len(),
        2,
        "both independent builders must have produced results"
    );
    let state_events = harness.events.0.lock().unwrap();
    assert!(state_events
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::StepVerified { verification, .. } if verification.mode == VerificationMode::RebuildVerify)));
    assert!(!state_events
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::VerificationFailed { .. })));
    let usage = harness.usage.0.lock().unwrap();
    assert!(usage.len() >= 3);
    let audit = harness.audit.0.lock().unwrap();
    assert!(audit.iter().any(|entry| entry.outcome == "verified"));
    assert!(audit.iter().any(|entry| entry.outcome == "rebuild_pending"));
    // All independent attempts were issued as distinct builder leases.
    let lease_builders: BTreeSet<NodeId> = state
        .leases
        .iter()
        .map(|lease| lease.builder_node_id)
        .collect();
    assert_eq!(lease_builders.len(), 2);
}

#[tokio::test]
async fn d3_rebuild_verify_mismatch_fails_without_downgrade() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let builder_a = make_builder(
        temp.path().join("builder-a").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let builder_b = make_builder(
        temp.path().join("builder-b").as_path(),
        transfer.clone(),
        builder_config(2),
    )
    .await;
    let a_id = builder_a.keypair.node_id();
    let b_id = builder_b.keypair.node_id();
    builder_b.tamper_builders.lock().unwrap().insert(b_id);
    let transport = TestTransport::new();
    transport.register(a_id, builder_a.worker.clone());
    transport.register(b_id, builder_b.worker.clone());
    let harness = make_coordinator(&state_root, transfer.clone(), transport, None);
    let graph = rebuild_graph();
    let plan = build_plan(
        &graph,
        vec![
            candidate("builder-a", a_id, 2),
            candidate("builder-b", b_id, 2),
        ],
        VerificationMode::RebuildVerify,
        BuildBatchingPolicy::default(),
        0,
    );
    let id = campaign_id("rebuild-mismatch");
    let at = from_unix_secs(1_700_000_000);
    let state = harness
        .coordinator
        .run_campaign(&id, &plan, &graph, at)
        .await
        .unwrap();
    assert_eq!(state.phase, BuildCampaignPhase::Failed);
    let failure = state.failure.as_ref().expect("campaign failure recorded");
    assert_eq!(failure.code, "build.verification_failed", "{failure:?}");
    assert!(state
        .steps
        .values()
        .any(|step| step.status == BuildStepStatus::Failed));
    assert!(!state
        .steps
        .values()
        .any(|step| step.status == BuildStepStatus::Done));
    let events = harness.events.0.lock().unwrap();
    assert!(events
        .iter()
        .any(|event| matches!(event, BuildLifecycleEvent::VerificationFailed { .. })));
    let audit = harness.audit.0.lock().unwrap();
    assert!(audit
        .iter()
        .any(|entry| entry.outcome == "verification_failed"));
}

#[tokio::test]
async fn d3_federated_shared_builder_enforces_quotas_fairness_and_denial() {
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let coord_a = NodeKeypair::from_secret_bytes([1; 32]);
    let coord_b = NodeKeypair::from_secret_bytes([2; 32]);
    let outsider = NodeKeypair::from_secret_bytes([3; 32]);
    let mut config = builder_config(2);
    config.coordinator_quotas = BTreeMap::from([
        (format!("node:{}", coord_a.node_id().to_hex()), 2),
        (format!("node:{}", coord_b.node_id().to_hex()), 2),
    ]);
    let builder = make_builder(
        temp.path().join("builder").as_path(),
        transfer.clone(),
        config,
    )
    .await;
    let issued = from_unix_secs(1_700_000_000);
    let expires = from_unix_secs(1_700_000_060);
    let at = from_unix_secs(1_700_000_010);
    let graph = build_graph();
    transfer.inner.put_graph(&graph).await.unwrap();
    let lease = |coord: &NodeKeypair, id: &str, token: u64, steps: &[&str]| -> BuildLease {
        let mut lease = signed_lease(
            coord,
            &builder.keypair,
            "fed-campaign",
            id,
            steps,
            token,
            token as u8,
            issued,
            expires,
        );
        lease.graph_digest = graph.digest.clone();
        for lease_step in &mut lease.steps {
            if let Some(step) = graph.step(&lease_step.step_id) {
                lease_step.action_digest = step.action.action_digest().unwrap();
                lease_step.requirements = step.requirements.clone();
            }
        }
        lease.signature = None;
        lease.sign(coord).unwrap();
        lease
    };
    let first_a = lease(&coord_a, "fed-a-1", 1, &["leaf-a"]);
    let ack = builder
        .worker
        .handle_lease(first_a.clone(), coord_a.node_id(), at)
        .await
        .unwrap();
    assert!(ack.accepted && ack.queued);
    // Fairness keeps one global slot available for the idle granted peer.
    let second_a = lease(&coord_a, "fed-a-2", 2, &["leaf-b"]);
    let rejected = builder
        .worker
        .handle_lease(second_a, coord_a.node_id(), at)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.slot_exhausted"),
        "{rejected:?}"
    );
    // The other granted coordinator still acquires its reserved slot.
    let first_b = lease(&coord_b, "fed-b-1", 3, &["parent"]);
    let ack = builder
        .worker
        .handle_lease(first_b.clone(), coord_b.node_id(), at)
        .await
        .unwrap();
    assert!(ack.accepted && ack.queued);
    assert_eq!(builder.worker.active_slots().await, 2);
    // No double booking once global slots are full.
    let next_b = lease(&coord_b, "fed-b-2", 4, &["leaf-b"]);
    let rejected = builder
        .worker
        .handle_lease(next_b, coord_b.node_id(), at)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.slot_exhausted")
    );
    // A coordinator without an explicit grant is denied typed.
    let unapproved = lease(&outsider, "fed-out-1", 5, &["leaf-a"]);
    let rejected = builder
        .worker
        .handle_lease(unapproved, outsider.node_id(), at)
        .await
        .unwrap();
    assert!(!rejected.accepted);
    assert_eq!(
        rejected.reason_code.as_deref(),
        Some("build.quota_exceeded")
    );
    // Events, audit and usage capture federation admission lifecycle.
    {
        let events = builder.events.0.lock().unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            BuildLifecycleEvent::LeaseAccepted { lease_id, .. } if lease_id == &first_a.lease_id
        )));
        assert!(events
            .iter()
            .any(|event| matches!(event, BuildLifecycleEvent::LeaseRejected { .. })));
    }
    tokio::task::yield_now().await;
    {
        let audit = builder.audit.0.lock().unwrap();
        assert!(audit.iter().any(|entry| entry.outcome == "accepted"));
        assert!(audit.iter().any(|entry| entry.outcome == "rejected"));
    }
    // Execute one lease and confirm usage is recorded per builder/campaign.
    let results = builder
        .worker
        .execute_lease(&first_a.lease_id, at)
        .await
        .unwrap();
    assert_eq!(results.len(), 1);
    let usage = builder.usage.0.lock().unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].builder_node_id, Some(builder.keypair.node_id()));
    assert_eq!(usage[0].campaign_id, first_a.campaign_id);
}

fn retention_test_plan(graph: &BuildGraph) -> BuildPlan {
    build_plan(
        graph,
        vec![candidate(
            "builder-a",
            NodeKeypair::from_secret_bytes([2; 32]).node_id(),
            2,
        )],
        VerificationMode::TrustedBuilder,
        BuildBatchingPolicy::default(),
        0,
    )
}

async fn seed_retention_state(
    store: &JsonBuildCampaignStore,
    graph: &BuildGraph,
    plan: &BuildPlan,
    id: &str,
    phase: BuildCampaignPhase,
    updated_at: Option<Timestamp>,
    started_at: Option<Timestamp>,
) {
    let mut state =
        BuildCampaignState::from_plan(campaign_id(id), plan, graph, 1, from_unix_secs(1_000_000))
            .unwrap();
    state.phase = phase;
    state.updated_at = updated_at;
    state.started_at = started_at;
    if phase == BuildCampaignPhase::Failed {
        state.failure = Some(nod_domain::build::error::BuildFailure::from_error(
            &BuildError::ExecutionFailed("seeded retention failure".into()),
        ));
    }
    if phase == BuildCampaignPhase::Completed {
        for step in state.steps.values_mut() {
            step.status = BuildStepStatus::Done;
        }
    }
    if phase == BuildCampaignPhase::Cancelled {
        for step in state.steps.values_mut() {
            step.status = BuildStepStatus::Cancelled;
        }
    }
    store.save(&state).await.unwrap();
}

#[tokio::test]
async fn campaign_retention_prunes_only_expired_terminal_states() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let transport = TestTransport::new();
    let mut config = builder_config(2);
    config.campaign_retention_secs = 60;
    let harness = make_coordinator_with_config(&state_root, transfer, transport, None, config);
    let graph = build_graph();
    let plan = retention_test_plan(&graph);
    let store = JsonBuildCampaignStore::new(&state_root);
    let now = from_unix_secs(2_000_000_000);
    let expired = now - chrono::Duration::seconds(61);
    let boundary = now - chrono::Duration::seconds(60);
    let recent = now - chrono::Duration::seconds(1);
    let future = now + chrono::Duration::seconds(30);
    let older_start = now - chrono::Duration::seconds(3_600);

    seed_retention_state(
        &store,
        &graph,
        &plan,
        "completed-old",
        BuildCampaignPhase::Completed,
        Some(expired),
        Some(older_start),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "failed-old-started-only",
        BuildCampaignPhase::Failed,
        None,
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "cancelled-old",
        BuildCampaignPhase::Cancelled,
        Some(expired),
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "completed-old-started-only",
        BuildCampaignPhase::Completed,
        None,
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "planned-old",
        BuildCampaignPhase::Planned,
        Some(expired),
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "running-old",
        BuildCampaignPhase::Running,
        Some(expired),
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "paused-old",
        BuildCampaignPhase::Paused,
        Some(expired),
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "completed-boundary",
        BuildCampaignPhase::Completed,
        Some(boundary),
        Some(older_start),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "failed-recent",
        BuildCampaignPhase::Failed,
        Some(recent),
        Some(older_start),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "completed-missing-timestamps",
        BuildCampaignPhase::Completed,
        None,
        None,
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "completed-future",
        BuildCampaignPhase::Completed,
        Some(future),
        Some(older_start),
    )
    .await;

    let pruned = harness
        .coordinator
        .prune_expired_campaigns(now)
        .await
        .unwrap();
    assert_eq!(pruned, 4);
    for deleted in [
        "completed-old",
        "failed-old-started-only",
        "cancelled-old",
        "completed-old-started-only",
    ] {
        assert!(
            store.load(&campaign_id(deleted)).await.unwrap().is_none(),
            "expired terminal campaign `{deleted}` must be pruned"
        );
    }
    for retained in [
        "planned-old",
        "running-old",
        "paused-old",
        "completed-boundary",
        "failed-recent",
        "completed-missing-timestamps",
        "completed-future",
    ] {
        assert!(
            store.load(&campaign_id(retained)).await.unwrap().is_some(),
            "campaign `{retained}` must be retained"
        );
    }
    // Second pass is idempotent (already-deleted documents are ignored).
    assert_eq!(
        harness
            .coordinator
            .prune_expired_campaigns(now)
            .await
            .unwrap(),
        0
    );
    // A later timestamp expires the exact-boundary terminal campaign.
    let later = now + chrono::Duration::seconds(1);
    assert_eq!(
        harness
            .coordinator
            .prune_expired_campaigns(later)
            .await
            .unwrap(),
        1
    );
    assert!(store
        .load(&campaign_id("completed-boundary"))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn campaign_retention_skips_locked_campaigns() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let transport = TestTransport::new();
    let mut config = builder_config(2);
    config.campaign_retention_secs = 60;
    let harness = make_coordinator_with_config(&state_root, transfer, transport, None, config);
    let graph = build_graph();
    let plan = retention_test_plan(&graph);
    let store = JsonBuildCampaignStore::new(&state_root);
    let now = from_unix_secs(2_000_000_000);
    let expired = now - chrono::Duration::seconds(120);
    for id in ["stale-unlocked", "stale-locked", "active-campaign"] {
        let phase = if id == "active-campaign" {
            BuildCampaignPhase::Running
        } else {
            BuildCampaignPhase::Completed
        };
        seed_retention_state(
            &store,
            &graph,
            &plan,
            id,
            phase,
            Some(expired),
            Some(expired),
        )
        .await;
    }
    let lock = FileBuildCampaignLock::new(&state_root);
    let held = lock
        .lock_campaign(&campaign_id("stale-locked"))
        .await
        .unwrap();
    assert_eq!(
        harness
            .coordinator
            .prune_expired_campaigns(now)
            .await
            .unwrap(),
        1
    );
    assert!(store
        .load(&campaign_id("stale-unlocked"))
        .await
        .unwrap()
        .is_none());
    assert!(store
        .load(&campaign_id("stale-locked"))
        .await
        .unwrap()
        .is_some());
    assert!(store
        .load(&campaign_id("active-campaign"))
        .await
        .unwrap()
        .is_some());
    drop(held);
    assert_eq!(
        harness
            .coordinator
            .prune_expired_campaigns(now)
            .await
            .unwrap(),
        1
    );
    assert!(store
        .load(&campaign_id("stale-locked"))
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn campaign_retention_runs_automatically_on_new_campaign_creation_only() {
    let temp = tempfile::tempdir().unwrap();
    let state_root = temp.path().join("state");
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let transport = TestTransport::new();
    let mut config = builder_config(2);
    config.campaign_retention_secs = 60;
    let harness = make_coordinator_with_config(
        &state_root,
        transfer.clone(),
        transport.clone(),
        None,
        config,
    );
    let graph = build_graph();
    let plan = retention_test_plan(&graph);
    let store = JsonBuildCampaignStore::new(&state_root);
    let now = from_unix_secs(2_000_000_000);
    let expired = now - chrono::Duration::seconds(120);
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "stale-auto",
        BuildCampaignPhase::Completed,
        Some(expired),
        Some(expired),
    )
    .await;
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "existing-active",
        BuildCampaignPhase::Running,
        Some(expired),
        Some(expired),
    )
    .await;

    // Resuming/loading an existing campaign does not trigger pruning.
    let resumed = harness
        .coordinator
        .start_campaign(
            Some(&campaign_id("existing-active")),
            &plan,
            &graph,
            true,
            now,
        )
        .await
        .unwrap();
    assert_eq!(resumed.phase, BuildCampaignPhase::Running);
    assert_eq!(resumed.resume.resume_count, 1);
    assert!(store
        .load(&campaign_id("stale-auto"))
        .await
        .unwrap()
        .is_some());

    // Creating a new campaign prunes expired terminal states and retains the
    // newly created current campaign id plus active campaigns.
    let new_id = campaign_id("new-campaign");
    let created = harness
        .coordinator
        .start_campaign(Some(&new_id), &plan, &graph, false, now)
        .await
        .unwrap();
    assert_eq!(created.phase, BuildCampaignPhase::Planned);
    assert!(store
        .load(&campaign_id("stale-auto"))
        .await
        .unwrap()
        .is_none());
    assert!(store.load(&new_id).await.unwrap().is_some());
    assert!(store
        .load(&campaign_id("existing-active"))
        .await
        .unwrap()
        .is_some());

    // A cleanup failure is logged and does not block starting the campaign.
    seed_retention_state(
        &store,
        &graph,
        &plan,
        "stale-before-failure",
        BuildCampaignPhase::Completed,
        Some(expired),
        Some(expired),
    )
    .await;
    std::fs::create_dir_all(store.directory()).unwrap();
    std::fs::write(store.directory().join("000-broken.json"), b"{ broken").unwrap();
    assert!(matches!(
        harness.coordinator.prune_expired_campaigns(now).await,
        Err(NodError::Build(BuildError::StateInconsistent(_)))
    ));
    let after_failure_id = campaign_id("after-failure");
    let after_failure = harness
        .coordinator
        .start_campaign(Some(&after_failure_id), &plan, &graph, false, now)
        .await
        .unwrap();
    assert_eq!(after_failure.phase, BuildCampaignPhase::Planned);
    assert!(store.load(&after_failure_id).await.unwrap().is_some());
    assert!(store
        .load(&campaign_id("stale-before-failure"))
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn builder_execute_lease_early_failure_releases_slot_and_quota() {
    let temp = tempfile::tempdir().unwrap();
    let transfer = Arc::new(TestTransfer::new(temp.path()));
    let coord = NodeKeypair::from_secret_bytes([1; 32]);
    let mut config = builder_config(2);
    config.coordinator_quotas = BTreeMap::from([(format!("node:{}", coord.node_id().to_hex()), 1)]);
    let builder = make_builder(
        temp.path().join("builder-early-fail").as_path(),
        transfer.clone(),
        config,
    )
    .await;
    let issued = from_unix_secs(1_700_000_000);
    let expires = from_unix_secs(1_700_000_060);
    let now_ts = from_unix_secs(1_700_000_010);
    let first = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-early-fail",
        "lease-early-fail",
        &["leaf"],
        1,
        1,
        issued,
        expires,
    );
    let ack = builder
        .worker
        .handle_lease(first.clone(), coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(ack.accepted && ack.queued);
    assert_eq!(builder.worker.active_slots().await, 1);

    // A transient graph-fetch failure makes execute_lease return early
    // without a step result. Before the fix this left the lease active and
    // permanently consumed the coordinator quota slot.
    transfer.set_fail_fetch_graph(true);
    let error = builder
        .worker
        .execute_lease(&first.lease_id, now_ts)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("simulated graph fetch failure"),
        "{error}"
    );
    let failures = builder
        .worker
        .fail_lease_execution(&first.lease_id, &error, now_ts)
        .await
        .unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].status, BuildStepResultStatus::Failed);
    assert_eq!(failures[0].lease_id.as_ref(), Some(&first.lease_id));
    failures[0].verify_signature().unwrap();
    assert_eq!(builder.worker.active_slots().await, 0);
    let snapshot = builder.worker.state_snapshot().await;
    assert_eq!(
        snapshot.lease(&first.lease_id).unwrap().status,
        BuilderLeaseStatus::Failed
    );
    assert_eq!(builder.worker.unacked_results().await.len(), 1);

    // The coordinator can immediately retry under the freed quota slot.
    transfer.set_fail_fetch_graph(false);
    let retry = signed_lease(
        &coord,
        &builder.keypair,
        "campaign-early-fail",
        "lease-early-fail-retry",
        &["leaf"],
        2,
        2,
        issued,
        expires,
    );
    let retry_ack = builder
        .worker
        .handle_lease(retry, coord.node_id(), now_ts)
        .await
        .unwrap();
    assert!(retry_ack.accepted && retry_ack.queued);
    assert_eq!(builder.worker.active_slots().await, 1);
}
