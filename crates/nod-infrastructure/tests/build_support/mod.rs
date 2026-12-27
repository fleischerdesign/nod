//! Shared non-Nix distributed-build test harness used by D4 hardening,
//! agnosticism-proof and benchmark tests. Deterministic, in-process, bounded
//! temp dirs; no external services or Nix commands.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use sha2::{Digest, Sha256};

use nod_application::build::{DistributedBuildPlanRequest, InMemoryBuildAdapterRegistry};
use nod_application::build_campaign::{BuildCampaignCoordinator, BuildCampaignCoordinatorConfig};
use nod_application::build_worker::{
    BuildBuilderWorker, BuildBuilderWorkerConfig, BuildNodeBinding,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::AuditEntry;
use nod_domain::build::descriptor::{
    ActionKind, ActionSchema, AuthorityId, BuildRebuildSupport, BuildRequirements, BuildSystemId,
    CampaignId, CandidateId, FeatureLabel, IsolationPolicy, LeaseId, NetworkPolicy, OutputName,
    PlatformLabel, RebuildVerifiability, StepId, TargetSelector, VerificationMode,
};
use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
use nod_domain::build::message::{BuildCancel, BuildClaim, BuildProgress, BuildStepResultAck};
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
use nod_domain::build::{BuildConfig, BuildError, BuildSystemDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeId, NodeKeypair, Nonce};
use nod_domain::ports::artifact::GcRootLease;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::build::{
    BuildContentTransferPort, BuildEventSinkPort, BuildLifecycleEvent, BuildPlannerConfig,
    BuildPlannerOutcome, BuildPlannerPort, BuildPolicyContext, BuildPolicyDecision,
    BuildPolicyPort, BuildStepExecutionRequest, BuildStepExecutorPort, BuildStepVerifierPort,
    BuildSystemAdapter, BuildTransportPort, BuildUsagePort, BuildUsageRecord,
    BuildVerificationOutcome, BuildVerificationRequest,
};
use nod_domain::store_path::{
    validate_nix_store_path, StoreClosureRef, StorePathError, StorePullReport,
};
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::build::FileBuildCampaignLock;
use nod_infrastructure::build::{
    JsonBuildCampaignStore, LocalBuildArtifactTransfer, PrivateBuildBuilderStateStore,
};

/// Test adapter id (never a vendor/build-system name).
pub const ADAPTER_ID: &str = "test";

pub fn test_adapter_id() -> BuildSystemId {
    BuildSystemId::parse(ADAPTER_ID).unwrap()
}

pub fn step_payload(step: &str) -> Vec<u8> {
    format!("payload:{step}").into_bytes()
}

pub fn output_digest(payload: &[u8]) -> CanonicalDigest {
    CanonicalDigest::blake3_content(&ArtifactHash::of_bytes(payload))
}

pub fn store_locator(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect();
    format!("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-{sanitized}")
}

pub fn descriptor() -> BuildSystemDescriptor {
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

pub fn output_spec(name: &str, expected: CanonicalDigest) -> BuildOutputSpec {
    BuildOutputSpec {
        name: OutputName::parse(name).unwrap(),
        expected_identity: Some(expected),
        verification_hints: BTreeMap::new(),
    }
}

pub fn source_pin() -> SourcePin {
    SourcePin::pinned("rev-1", None, Some("test://pinned".into())).unwrap()
}

pub fn step_from_payload(id: &str, payload: Vec<u8>, deps: &[&str]) -> BuildStep {
    let adapter = test_adapter_id();
    let inputs = deps
        .iter()
        .map(|dep| BuildInput::StepOutput {
            step_id: StepId::parse(dep).unwrap(),
            output: OutputName::parse("out").unwrap(),
        })
        .collect::<Vec<_>>();
    let mut step = BuildStep {
        id: StepId::parse(id).unwrap(),
        action: ActionEnvelope::new(
            adapter,
            ActionKind::parse("test.action").unwrap(),
            1,
            payload.clone(),
        )
        .unwrap(),
        inputs,
        depends_on: deps.iter().map(|dep| StepId::parse(dep).unwrap()).collect(),
        outputs: vec![output_spec("out", output_digest(&payload))],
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
    };
    step.normalize();
    step
}

pub fn build_graph() -> BuildGraph {
    let steps = vec![
        step_from_payload("leaf-a", step_payload("leaf-a"), &[]),
        step_from_payload("leaf-b", step_payload("leaf-b"), &[]),
        step_from_payload("parent", step_payload("parent"), &["leaf-a", "leaf-b"]),
    ];
    BuildGraph::new(
        source_pin(),
        test_adapter_id(),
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

/// Wide N-leaf graph plus one root step (N + 1 steps).
pub fn wide_graph(leaves: usize) -> BuildGraph {
    let mut steps = Vec::with_capacity(leaves + 1);
    let mut dep_ids = Vec::with_capacity(leaves);
    for index in 0..leaves {
        let id = format!("leaf-{index}");
        dep_ids.push(id.clone());
        steps.push(step_from_payload(&id, step_payload(&id), &[]));
    }
    let dep_refs: Vec<&str> = dep_ids.iter().map(String::as_str).collect();
    steps.push(step_from_payload("root", step_payload("root"), &dep_refs));
    BuildGraph::new(
        source_pin(),
        test_adapter_id(),
        "1",
        1,
        steps,
        vec![OutputRef {
            step_id: StepId::parse("root").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

/// Deep serial chain of `count` steps.
pub fn chain_graph(count: usize) -> BuildGraph {
    let mut steps = Vec::with_capacity(count);
    for index in 0..count {
        let id = format!("step-{index}");
        let deps: Vec<String> = if index == 0 {
            Vec::new()
        } else {
            vec![format!("step-{}", index - 1)]
        };
        let dep_refs: Vec<&str> = deps.iter().map(String::as_str).collect();
        steps.push(step_from_payload(&id, step_payload(&id), &dep_refs));
    }
    let root = format!("step-{}", count.saturating_sub(1));
    BuildGraph::new(
        source_pin(),
        test_adapter_id(),
        "1",
        1,
        steps,
        vec![OutputRef {
            step_id: StepId::parse(&root).unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

pub fn rebuild_graph() -> BuildGraph {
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

pub fn graph_with_artifact_input(artifact: ArtifactRef) -> BuildGraph {
    let mut step = step_from_payload("input-user", step_payload("input-user"), &[]);
    step.inputs.push(BuildInput::Artifact(artifact));
    step.normalize();
    BuildGraph::new(
        source_pin(),
        test_adapter_id(),
        "1",
        1,
        vec![step],
        vec![OutputRef {
            step_id: StepId::parse("input-user").unwrap(),
            output: OutputName::parse("out").unwrap(),
        }],
        BTreeMap::new(),
        None,
    )
    .unwrap()
}

pub fn candidate(id: &str, node_id: NodeId, max_slots: u32) -> BuildCandidate {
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

pub fn build_plan(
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

pub fn builder_config(slots: u32) -> BuildConfig {
    BuildConfig {
        adapters: vec![test_adapter_id()],
        slots,
        min_free_bytes: 0,
        step_timeout_secs: 60,
        ..BuildConfig::default()
    }
}

pub fn campaign_id(name: &str) -> CampaignId {
    CampaignId::parse(name).unwrap()
}

#[derive(Default)]
pub struct RecordingEvents(pub Mutex<Vec<BuildLifecycleEvent>>);

impl BuildEventSinkPort for RecordingEvents {
    fn emit(&self, event: &BuildLifecycleEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

#[derive(Default)]
pub struct RecordingUsage(pub Mutex<Vec<BuildUsageRecord>>);

impl BuildUsagePort for RecordingUsage {
    fn record_usage(&self, record: &BuildUsageRecord) -> Result<(), NodError> {
        self.0.lock().unwrap().push(record.clone());
        Ok(())
    }
}

#[derive(Default)]
pub struct RecordingAudit(pub Mutex<Vec<AuditEntry>>);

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
        Ok(self.0.lock().unwrap().clone())
    }
}

/// Shared fault/behaviour controls for the non-Nix test adapter.
pub struct AdapterControls {
    pub fail_steps: Mutex<BTreeSet<String>>,
    pub wrong_digest_steps: Mutex<BTreeSet<String>>,
    pub bad_signature_steps: Mutex<BTreeSet<String>>,
    pub verifier_fail: AtomicBool,
    pub emit_native_locator: AtomicBool,
    pub emit_store_closure: AtomicBool,
    pub acquire_gc_roots: AtomicBool,
}

impl Default for AdapterControls {
    fn default() -> Self {
        Self {
            fail_steps: Mutex::new(BTreeSet::new()),
            wrong_digest_steps: Mutex::new(BTreeSet::new()),
            bad_signature_steps: Mutex::new(BTreeSet::new()),
            verifier_fail: AtomicBool::new(false),
            emit_native_locator: AtomicBool::new(true),
            emit_store_closure: AtomicBool::new(false),
            acquire_gc_roots: AtomicBool::new(false),
        }
    }
}

pub fn fake_closure_digest(root: &str) -> String {
    ArtifactHash::of_bytes(format!("fake-closure:{root}").as_bytes()).to_hex()
}

pub fn fake_store_canonical_digest(root: &str, digest: &str) -> CanonicalDigest {
    let hash = ArtifactHash::of_bytes(format!("fake-nar:{root}:{digest}").as_bytes()).to_hex();
    CanonicalDigest::sha256_hex(&hash).expect("synthetic canonical digest is valid hex")
}

/// Shared in-memory store-closure network for tests.
pub struct FakeStoreNetwork {
    nodes: Mutex<BTreeMap<NodeId, BTreeMap<String, String>>>,
    pub publishes: AtomicUsize,
    pub pulls: AtomicUsize,
    pub materializes: AtomicUsize,
    pub verifies: AtomicUsize,
    pub bytes_pulled: AtomicUsize,
}

impl FakeStoreNetwork {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            nodes: Mutex::new(BTreeMap::new()),
            publishes: AtomicUsize::new(0),
            pulls: AtomicUsize::new(0),
            materializes: AtomicUsize::new(0),
            verifies: AtomicUsize::new(0),
            bytes_pulled: AtomicUsize::new(0),
        })
    }

    pub fn register_local(&self, node: NodeId, root: &str) {
        self.nodes
            .lock()
            .unwrap()
            .entry(node)
            .or_default()
            .insert(root.to_string(), fake_closure_digest(root));
    }

    pub fn has_local(&self, node: NodeId, root: &str) -> bool {
        self.nodes
            .lock()
            .unwrap()
            .get(&node)
            .is_some_and(|entries| entries.contains_key(root))
    }

    pub fn remove_local(&self, node: NodeId, root: &str) {
        if let Some(entries) = self.nodes.lock().unwrap().get_mut(&node) {
            entries.remove(root);
        }
    }

    fn local_digest(&self, node: NodeId, root: &str) -> Option<String> {
        self.nodes
            .lock()
            .unwrap()
            .get(&node)
            .and_then(|entries| entries.get(root))
            .cloned()
    }

    fn store(&self, node: NodeId, root: &str, digest: &str) {
        self.nodes
            .lock()
            .unwrap()
            .entry(node)
            .or_default()
            .insert(root.to_string(), digest.to_string());
    }

    fn pull_from(
        &self,
        target: NodeId,
        sources: &[nod_domain::store_path::request::StorePathSource],
        root: &str,
        expected_digest: Option<&str>,
        count_pull: bool,
    ) -> Result<StorePullReport, StorePathError> {
        if let Some(existing) = self.local_digest(target, root) {
            if expected_digest.is_none_or(|expected| expected == existing) {
                return Ok(StorePullReport {
                    root: root.to_string(),
                    closure_digest: ArtifactHash::parse_hex(&existing).unwrap(),
                    source_node_id: None,
                    paths_total: 1,
                    paths_missing: 0,
                    paths_imported: 0,
                    paths_already_present: 1,
                    bytes_missing: 0,
                    bytes_downloaded: 0,
                    chunks_downloaded: 0,
                    chunks_reused: 0,
                    gc_root: None,
                    idempotent_replay: false,
                });
            }
        }
        for source in sources {
            let Some(digest) = self.local_digest(source.node_id, root) else {
                continue;
            };
            if let Some(expected) = expected_digest {
                if digest != expected {
                    continue;
                }
            }
            self.store(target, root, &digest);
            if count_pull {
                self.pulls.fetch_add(1, Ordering::SeqCst);
            } else {
                self.materializes.fetch_add(1, Ordering::SeqCst);
            }
            self.bytes_pulled.fetch_add(128, Ordering::SeqCst);
            return Ok(StorePullReport {
                root: root.to_string(),
                closure_digest: ArtifactHash::parse_hex(&digest).unwrap(),
                source_node_id: Some(source.node_id),
                paths_total: 1,
                paths_missing: 1,
                paths_imported: 1,
                paths_already_present: 0,
                bytes_missing: 128,
                bytes_downloaded: 128,
                chunks_downloaded: 1,
                chunks_reused: 0,
                gc_root: None,
                idempotent_replay: false,
            });
        }
        Err(StorePathError::Closure(format!(
            "no fake store source has closure {root}"
        )))
    }
}

/// Fault-injecting artifact transfer wrapper around the local shared store.
pub struct TestTransfer {
    pub inner: LocalBuildArtifactTransfer,
    pub roots: Mutex<BTreeMap<String, GcRootLease>>,
    pub acquired: AtomicUsize,
    pub released: AtomicUsize,
    pub acquire_failures: AtomicUsize,
    pub release_failures: AtomicUsize,
    pub fetch_failures: AtomicUsize,
    pub publish_failures: AtomicUsize,
    pub available: AtomicU64,
    pub fail_acquire: AtomicBool,
    pub fail_release: AtomicBool,
    pub fail_fetch: AtomicBool,
    pub fail_publish: AtomicBool,
    pub released_references: AtomicUsize,
    pub cache: Mutex<BTreeMap<String, Vec<CachedOutputPresence>>>,
    pub store_network: Option<Arc<FakeStoreNetwork>>,
    pub store_node_id: Option<NodeId>,
}

impl TestTransfer {
    pub fn new(root: &Path) -> Self {
        Self {
            inner: LocalBuildArtifactTransfer::new(root.join("shared").join("build-artifacts")),
            roots: Mutex::new(BTreeMap::new()),
            acquired: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            acquire_failures: AtomicUsize::new(0),
            release_failures: AtomicUsize::new(0),
            fetch_failures: AtomicUsize::new(0),
            publish_failures: AtomicUsize::new(0),
            available: AtomicU64::new(u64::MAX),
            fail_acquire: AtomicBool::new(false),
            fail_release: AtomicBool::new(false),
            fail_fetch: AtomicBool::new(false),
            fail_publish: AtomicBool::new(false),
            released_references: AtomicUsize::new(0),
            cache: Mutex::new(BTreeMap::new()),
            store_network: None,
            store_node_id: None,
        }
    }

    /// Enables an in-memory store-closure network node for this transfer.
    pub fn with_fake_store(mut self, node_id: NodeId, network: Arc<FakeStoreNetwork>) -> Self {
        self.store_node_id = Some(node_id);
        self.store_network = Some(network);
        self
    }

    fn store_network(&self) -> Result<(&Arc<FakeStoreNetwork>, NodeId), NodError> {
        match (&self.store_network, self.store_node_id) {
            (Some(network), Some(node_id)) => Ok((network, node_id)),
            _ => Err(NodError::store_path(
                "store.unavailable",
                "test transfer has no fake store-closure network",
            )),
        }
    }

    pub fn publish_fake_store_closure(&self, root: &str) -> Result<StoreClosureRef, NodError> {
        validate_nix_store_path(root)
            .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
        let (network, node_id) = self.store_network()?;
        network.register_local(node_id, root);
        let digest = fake_closure_digest(root);
        Ok(StoreClosureRef {
            root: root.to_string(),
            closure_digest: ArtifactHash::parse_hex(&digest).unwrap(),
            source_node_id: node_id,
            source_ticket: Some(format!("nod-iroh:v1:fake-{}", &node_id.to_hex()[..16])),
        })
    }

    pub fn fake_store_canonical_digest(
        &self,
        reference: &StoreClosureRef,
    ) -> Result<CanonicalDigest, NodError> {
        let (network, _) = self.store_network()?;
        let digest = network
            .local_digest(reference.source_node_id, &reference.root)
            .ok_or_else(|| {
                NodError::store_path("store.not_found", "fake store closure is not published")
            })?;
        Ok(fake_store_canonical_digest(&reference.root, &digest))
    }

    pub async fn put_output(&self, bytes: &[u8]) -> ArtifactRef {
        self.inner.put_blob(bytes).await.unwrap()
    }

    pub fn set_cached(&self, step_id: &str, presence: Vec<CachedOutputPresence>) {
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
        if self.fail_fetch.load(Ordering::SeqCst) {
            return Ok(false);
        }
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                let (network, node_id) = self.store_network()?;
                Ok(network.local_digest(node_id, &closure.root)
                    == Some(closure.closure_digest.to_hex()))
            }
            BuildContentRef::Artifact(_) => self.inner.has_reference(reference).await,
        }
    }

    async fn materialize_reference(&self, reference: &BuildContentRef) -> Result<u64, NodError> {
        if self.fail_fetch.load(Ordering::SeqCst) {
            self.fetch_failures.fetch_add(1, Ordering::SeqCst);
            return Err(NodError::build(BuildError::InputUntrusted(
                "injected input trust/materialization failure".into(),
            )));
        }
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                let (network, node_id) = self.store_network()?;
                let sources = closure
                    .source_ticket
                    .as_deref()
                    .map(|ticket| {
                        vec![nod_domain::store_path::request::StorePathSource {
                            node_id: closure.source_node_id,
                            ticket: ticket.to_string(),
                        }]
                    })
                    .unwrap_or_default();
                let report = network
                    .pull_from(
                        node_id,
                        &sources,
                        &closure.root,
                        Some(&closure.closure_digest.to_hex()),
                        false,
                    )
                    .map_err(|error| NodError::store_path(error.code(), error.to_string()))?;
                Ok(report.bytes_downloaded)
            }
            BuildContentRef::Artifact(_) => self.inner.materialize_reference(reference).await,
        }
    }

    async fn verify_reference_digest(
        &self,
        reference: &BuildContentRef,
    ) -> Result<Option<CanonicalDigest>, NodError> {
        match reference {
            BuildContentRef::StoreClosure(closure) => {
                let (network, _) = self.store_network()?;
                network.verifies.fetch_add(1, Ordering::SeqCst);
                let digest = network
                    .local_digest(closure.source_node_id, &closure.root)
                    .ok_or_else(|| {
                        NodError::store_path(
                            "store.not_found",
                            format!("fake source has no closure {}", closure.root),
                        )
                    })?;
                if digest != closure.closure_digest.to_hex() {
                    return Err(NodError::store_path(
                        "store.closure.mismatch",
                        "fake source closure digest mismatch",
                    ));
                }
                Ok(Some(fake_store_canonical_digest(&closure.root, &digest)))
            }
            BuildContentRef::Artifact(_) => self.inner.verify_reference_digest(reference).await,
        }
    }

    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError> {
        if self.fail_publish.load(Ordering::SeqCst) {
            self.publish_failures.fetch_add(1, Ordering::SeqCst);
            return Err(NodError::build(BuildError::OutputCorrupt(
                "injected output publish failure".into(),
            )));
        }
        if let BuildContentRef::StoreClosure(closure) = &evidence.reference {
            evidence.validate().map_err(NodError::build)?;
            evidence.verify_signature().map_err(|error| {
                NodError::build(BuildError::VerificationFailed(error.to_string()))
            })?;
            let (network, node_id) = self.store_network()?;
            network.register_local(node_id, &closure.root);
            network.publishes.fetch_add(1, Ordering::SeqCst);
            if closure.source_node_id != node_id {
                return Err(NodError::build(BuildError::OutputCorrupt(
                    "test store closure output signer mismatch".into(),
                )));
            }
            if network.local_digest(node_id, &closure.root) != Some(closure.closure_digest.to_hex())
            {
                return Err(NodError::build(BuildError::OutputCorrupt(
                    "test store closure output digest mismatch".into(),
                )));
            }
            return Ok(128);
        }
        self.inner.publish_output(evidence).await
    }

    async fn release_reference(&self, reference: &BuildContentRef) -> Result<(), NodError> {
        self.released_references.fetch_add(1, Ordering::SeqCst);
        self.inner.release_reference(reference).await
    }

    async fn put_graph(&self, graph: &BuildGraph) -> Result<ArtifactRef, NodError> {
        self.inner.put_graph(graph).await
    }

    async fn prepare_external_input(
        &self,
        locator: &str,
    ) -> Result<Option<BuildContentRef>, NodError> {
        if locator.starts_with("/nix/store/") {
            if let Ok((network, node_id)) = self.store_network() {
                if network.has_local(node_id, locator) {
                    let reference = self.publish_fake_store_closure(locator)?;
                    return Ok(Some(BuildContentRef::StoreClosure(reference)));
                }
                return Ok(None);
            }
        }
        self.inner.prepare_external_input(locator).await
    }

    async fn fetch_graph(
        &self,
        digest: &nod_domain::build::GraphDigest,
        reference: Option<&ArtifactRef>,
    ) -> Result<BuildGraph, NodError> {
        self.inner.fetch_graph(digest, reference).await
    }

    async fn acquire_gc_roots(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError> {
        if self.fail_acquire.load(Ordering::SeqCst) {
            self.acquire_failures.fetch_add(1, Ordering::SeqCst);
            return Err(NodError::artifact(
                "artifact.gc_root",
                "injected GC-root acquire failure",
            ));
        }
        let lease = self.inner.acquire_gc_roots(lease_id, store_paths).await?;
        self.roots
            .lock()
            .unwrap()
            .insert(lease_id.to_string(), lease.clone());
        self.acquired.fetch_add(1, Ordering::SeqCst);
        Ok(lease)
    }

    async fn release_gc_roots(&self, lease: &GcRootLease) -> Result<(), NodError> {
        if self.fail_release.load(Ordering::SeqCst) {
            self.release_failures.fetch_add(1, Ordering::SeqCst);
            return Err(NodError::artifact(
                "artifact.gc_root",
                "injected GC-root release failure",
            ));
        }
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

pub struct TestExecutor {
    pub keypair: Arc<NodeKeypair>,
    pub transfer: Arc<TestTransfer>,
    pub controls: Arc<AdapterControls>,
    pub executed: Arc<Mutex<Vec<StepId>>>,
    pub calls: Arc<AtomicUsize>,
}

impl TestExecutor {
    fn stamp(
        &self,
        request: &BuildStepExecutionRequest,
        mut result: BuildStepResult,
        now: Timestamp,
    ) -> Result<BuildStepResult, NodError> {
        result.campaign_id = request.campaign_id.clone();
        result.plan_hash = request.plan_hash.clone();
        result.lease_id = request.lease.as_ref().map(|lease| lease.lease_id.clone());
        result.fencing_token = request.lease.as_ref().map(|lease| lease.fencing_token);
        if let Some(identity) = &request.lease {
            result.authority_id = Some(identity.authority_id.clone());
            result.authority_epoch = Some(identity.authority_epoch);
            result.authority_sequence = Some(identity.authority_sequence);
        }
        result.completed_at = now;
        result.builder_signature = None;
        result.sign(&self.keypair)?;
        Ok(result)
    }
}

#[async_trait]
impl BuildStepExecutorPort for TestExecutor {
    async fn execute(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<BuildStepResult, NodError> {
        request.validate()?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        let now = from_unix_secs(1_700_000_100);
        if request.cancellation.is_cancelled() {
            let result = BuildStepResult::failed(
                request.graph_digest.clone(),
                request.step.id.clone(),
                request.attempt,
                self.keypair.node_id(),
                BuildStepResultStatus::Cancelled,
                &BuildError::Cancelled("test executor cancelled".into()),
                BuildUsage::default(),
            );
            return self.stamp(request, result, now);
        }
        if self
            .controls
            .fail_steps
            .lock()
            .unwrap()
            .contains(request.step.id.as_str())
        {
            let result = BuildStepResult::failed(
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
            return self.stamp(request, result, now);
        }
        let payload = request.step.action.payload.clone();
        let store_mode = self.controls.emit_store_closure.load(Ordering::SeqCst);
        let wrong_digest = self
            .controls
            .wrong_digest_steps
            .lock()
            .unwrap()
            .contains(request.step.id.as_str());
        let bad_signature = self
            .controls
            .bad_signature_steps
            .lock()
            .unwrap()
            .contains(request.step.id.as_str());
        let action_digest = request.step.action.action_digest()?;
        let mut evidences = Vec::new();
        let mut total_size = 0u64;
        if store_mode {
            for spec in &request.step.outputs {
                let root = store_locator(&format!("{}-{}", request.step.id, spec.name));
                let closure = self.transfer.publish_fake_store_closure(&root)?;
                let canonical = if wrong_digest {
                    output_digest(b"tampered")
                } else {
                    self.transfer.fake_store_canonical_digest(&closure)?
                };
                let mut evidence = BuildOutputEvidence {
                    output: spec.name.clone(),
                    reference: BuildContentRef::StoreClosure(closure),
                    canonical_digest: canonical,
                    provenance: BuildProvenance {
                        step_id: request.step.id.clone(),
                        graph_digest: request.graph_digest.clone(),
                        builder_node_id: self.keypair.node_id(),
                        adapter_id: test_adapter_id(),
                        action_digest,
                        input_digests: Vec::new(),
                        lease_id: request.lease.as_ref().map(|lease| lease.lease_id.clone()),
                        fencing_token: request.lease.as_ref().map(|lease| lease.fencing_token),
                    },
                    verification: VerificationRecord::verified(request.verification),
                    builder_signature: None,
                };
                evidence.sign(&self.keypair)?;
                if bad_signature {
                    evidence.provenance.action_digest = ArtifactHash::of_bytes(b"tampered-action");
                }
                evidences.push(evidence);
                total_size = total_size.saturating_add(128);
            }
        } else {
            let artifact = self.transfer.put_output(&payload).await;
            let digest = if wrong_digest {
                output_digest(b"tampered")
            } else {
                output_digest(&payload)
            };
            let locator = if self.controls.emit_native_locator.load(Ordering::SeqCst) {
                Some(store_locator(request.step.id.as_str()))
            } else {
                None
            };
            let size_bytes = artifact.size_bytes;
            total_size = size_bytes;
            let mut evidence = BuildOutputEvidence {
                output: request.step.outputs[0].name.clone(),
                reference: BuildContentRef::Artifact(ArtifactRef {
                    content_hash: artifact.content_hash,
                    size_bytes,
                    artifact_id: Some(format!("artifact-{}", request.step.id)),
                    native_locator: locator,
                    manifest_hash: None,
                    source_ticket: None,
                    signatures: Vec::new(),
                }),
                canonical_digest: digest,
                provenance: BuildProvenance {
                    step_id: request.step.id.clone(),
                    graph_digest: request.graph_digest.clone(),
                    builder_node_id: self.keypair.node_id(),
                    adapter_id: test_adapter_id(),
                    action_digest,
                    input_digests: Vec::new(),
                    lease_id: request.lease.as_ref().map(|lease| lease.lease_id.clone()),
                    fencing_token: request.lease.as_ref().map(|lease| lease.fencing_token),
                },
                verification: VerificationRecord::verified(request.verification),
                builder_signature: None,
            };
            evidence.sign(&self.keypair)?;
            if bad_signature {
                evidence.provenance.action_digest = ArtifactHash::of_bytes(b"tampered-action");
            }
            evidences.push(evidence);
        }
        let usage = BuildUsage {
            bytes_in: 0,
            bytes_out: total_size,
            outputs_size_bytes: total_size,
            outputs_count: evidences.len() as u32,
            wall_time_ms: 1,
            attempts: 1,
            cache_hits: 0,
        };
        let mut result = BuildStepResult::succeeded(
            request.graph_digest.clone(),
            request.step.id.clone(),
            request.attempt,
            self.keypair.node_id(),
            evidences,
            usage,
        );
        if self.controls.acquire_gc_roots.load(Ordering::SeqCst) {
            for evidence in &result.outputs {
                if let Some(closure) = evidence.reference.as_store_closure() {
                    let lease_id = format!(
                        "{}-{}-{}",
                        request.step.id, evidence.output, request.attempt
                    );
                    let lease = self
                        .transfer
                        .acquire_gc_roots(&lease_id, std::slice::from_ref(&closure.root))
                        .await?;
                    result.gc_root_leases.push(lease);
                }
            }
        }
        let result = self.stamp(request, result, now)?;
        self.executed.lock().unwrap().push(request.step.id.clone());
        Ok(result)
    }
}

pub struct TestVerifier {
    pub controls: Arc<AdapterControls>,
}

#[async_trait]
impl BuildStepVerifierPort for TestVerifier {
    async fn verify(
        &self,
        request: &BuildVerificationRequest,
    ) -> Result<BuildVerificationOutcome, NodError> {
        request.validate()?;
        if self.controls.verifier_fail.load(Ordering::SeqCst) {
            return Err(NodError::build(BuildError::VerificationFailed(
                "injected verifier failure".into(),
            )));
        }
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
        request: &nod_domain::ports::build::BuildCanonicalDigestRequest,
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

pub struct TestPlanner;

#[async_trait]
impl BuildPlannerPort for TestPlanner {
    async fn plan(
        &self,
        request: &BuildRequest,
        _config: &BuildPlannerConfig,
    ) -> Result<BuildPlannerOutcome, NodError> {
        if request.adapter_id != test_adapter_id() {
            return Err(NodError::build(BuildError::AdapterUnsupported(
                "test planner only handles the test adapter".into(),
            )));
        }
        let target = request.targets.first().ok_or_else(|| {
            NodError::build(BuildError::GraphInvalid("missing target selector".into()))
        })?;
        let graph = match target.as_str() {
            "graph" | "all" | "parent" => build_graph(),
            "one" => BuildGraph::new(
                source_pin(),
                test_adapter_id(),
                "1",
                1,
                vec![step_from_payload("leaf-a", step_payload("leaf-a"), &[])],
                vec![OutputRef {
                    step_id: StepId::parse("leaf-a").unwrap(),
                    output: OutputName::parse("out").unwrap(),
                }],
                BTreeMap::new(),
                None,
            )
            .unwrap(),
            other => {
                return Err(NodError::build(BuildError::NotDistributable(format!(
                    "unknown test target `{other}`"
                ))))
            }
        };
        Ok(BuildPlannerOutcome::distributable(graph))
    }
}

pub struct TestAdapter {
    pub controls: Arc<AdapterControls>,
    pub executor: Option<Arc<dyn BuildStepExecutorPort>>,
    pub planner: bool,
}

impl BuildSystemAdapter for TestAdapter {
    fn descriptor(&self) -> BuildSystemDescriptor {
        descriptor()
    }

    fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
        self.planner
            .then(|| Arc::new(TestPlanner) as Arc<dyn BuildPlannerPort>)
    }

    fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
        self.executor.clone()
    }

    fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
        Some(Arc::new(TestVerifier {
            controls: self.controls.clone(),
        }))
    }
}

pub fn adapter_for_builder(
    keypair: Arc<NodeKeypair>,
    transfer: Arc<TestTransfer>,
    controls: Arc<AdapterControls>,
) -> Arc<dyn BuildSystemAdapter> {
    let executed = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let executor = Arc::new(TestExecutor {
        keypair,
        transfer,
        controls: controls.clone(),
        executed,
        calls,
    });
    Arc::new(TestAdapter {
        controls,
        executor: Some(executor as Arc<dyn BuildStepExecutorPort>),
        planner: false,
    })
}

pub fn adapter_for_coordinator(controls: Arc<AdapterControls>) -> Arc<dyn BuildSystemAdapter> {
    Arc::new(TestAdapter {
        controls,
        executor: None,
        planner: false,
    })
}

pub fn adapter_with_planner(controls: Arc<AdapterControls>) -> Arc<dyn BuildSystemAdapter> {
    Arc::new(TestAdapter {
        controls,
        executor: None,
        planner: true,
    })
}

impl TestAdapter {
    pub fn builder_with_executor(
        keypair: Arc<NodeKeypair>,
        transfer: Arc<TestTransfer>,
        controls: Arc<AdapterControls>,
        executed: Arc<Mutex<Vec<StepId>>>,
        calls: Arc<AtomicUsize>,
    ) -> Arc<dyn BuildSystemAdapter> {
        let executor = Arc::new(TestExecutor {
            keypair,
            transfer,
            controls: controls.clone(),
            executed,
            calls,
        });
        Arc::new(TestAdapter {
            controls,
            executor: Some(executor as Arc<dyn BuildStepExecutorPort>),
            planner: false,
        })
    }
}

pub struct BuilderNode {
    pub keypair: Arc<NodeKeypair>,
    pub worker: Arc<BuildBuilderWorker>,
    pub store: Arc<PrivateBuildBuilderStateStore>,
    pub controls: Arc<AdapterControls>,
    pub events: Arc<RecordingEvents>,
    pub usage: Arc<RecordingUsage>,
    pub audit: Arc<RecordingAudit>,
    pub executed: Arc<Mutex<Vec<StepId>>>,
    pub calls: Arc<AtomicUsize>,
}

pub async fn make_builder(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    config: BuildConfig,
) -> BuilderNode {
    let controls = Arc::new(AdapterControls::default());
    make_builder_with(state_root, transfer, config, None, controls).await
}

pub async fn make_builder_with(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    config: BuildConfig,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    controls: Arc<AdapterControls>,
) -> BuilderNode {
    let seed: [u8; 32] = Sha256::digest(state_root.to_string_lossy().as_bytes()).into();
    let keypair = Arc::new(NodeKeypair::from_secret_bytes(seed));
    let executed = Arc::new(Mutex::new(Vec::new()));
    let calls = Arc::new(AtomicUsize::new(0));
    let adapter = TestAdapter::builder_with_executor(
        keypair.clone(),
        transfer.clone(),
        controls.clone(),
        executed.clone(),
        calls.clone(),
    );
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
        controls,
        events,
        usage,
        audit,
        executed,
        calls,
    }
}

pub struct CoordinatorHarness {
    pub coordinator: Arc<BuildCampaignCoordinator>,
    pub events: Arc<RecordingEvents>,
    pub usage: Arc<RecordingUsage>,
    pub audit: Arc<RecordingAudit>,
}

pub fn make_coordinator(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    transport: Arc<TestTransport>,
) -> CoordinatorHarness {
    let controls = Arc::new(AdapterControls::default());
    make_coordinator_with(state_root, transfer, transport, None, controls)
}

pub fn make_coordinator_with(
    state_root: &Path,
    transfer: Arc<TestTransfer>,
    transport: Arc<TestTransport>,
    policy: Option<Arc<dyn BuildPolicyPort>>,
    controls: Arc<AdapterControls>,
) -> CoordinatorHarness {
    let keypair = Arc::new(NodeKeypair::from_secret_bytes([1; 32]));
    transport.set_coordinator(keypair.node_id());
    let adapter = adapter_for_coordinator(controls);
    let registry = Arc::new(InMemoryBuildAdapterRegistry::with_adapters([adapter]).unwrap());
    let events = Arc::new(RecordingEvents::default());
    let usage = Arc::new(RecordingUsage::default());
    let audit = Arc::new(RecordingAudit::default());
    let coordinator = Arc::new(BuildCampaignCoordinator::new(
        BuildCampaignCoordinatorConfig {
            keypair,
            config: builder_config(4),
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

/// In-process transport between coordinator and builder workers with
/// deterministic offline/hold/duplicate/failure injection and full cleanup.
pub struct TestTransport {
    pub coordinator_id: Mutex<Option<NodeId>>,
    pub builders: Mutex<BTreeMap<NodeId, Arc<BuildBuilderWorker>>>,
    pub offline: Mutex<BTreeSet<NodeId>>,
    pub results: Mutex<VecDeque<BuildStepResult>>,
    pub held: Mutex<Vec<BuildStepResult>>,
    pub cancels: Mutex<Vec<BuildCancel>>,
    pub progresses: Mutex<Vec<BuildProgress>>,
    pub hold_results: AtomicBool,
    pub execute_on_send: AtomicBool,
    pub duplicate_next_result: AtomicBool,
    pub fail_cancel: AtomicBool,
    pub fail_progress: AtomicBool,
    pub fail_ack_delivery: AtomicBool,
}

impl TestTransport {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            coordinator_id: Mutex::new(None),
            builders: Mutex::new(BTreeMap::new()),
            offline: Mutex::new(BTreeSet::new()),
            results: Mutex::new(VecDeque::new()),
            held: Mutex::new(Vec::new()),
            cancels: Mutex::new(Vec::new()),
            progresses: Mutex::new(Vec::new()),
            hold_results: AtomicBool::new(false),
            execute_on_send: AtomicBool::new(true),
            duplicate_next_result: AtomicBool::new(false),
            fail_cancel: AtomicBool::new(false),
            fail_progress: AtomicBool::new(false),
            fail_ack_delivery: AtomicBool::new(false),
        })
    }

    pub fn register(&self, node_id: NodeId, worker: Arc<BuildBuilderWorker>) {
        self.builders.lock().unwrap().insert(node_id, worker);
    }

    pub fn set_coordinator(&self, node_id: NodeId) {
        *self.coordinator_id.lock().unwrap() = Some(node_id);
    }

    pub fn set_offline(&self, node_id: NodeId) {
        self.offline.lock().unwrap().insert(node_id);
    }

    pub fn set_online(&self, node_id: NodeId) {
        self.offline.lock().unwrap().remove(&node_id);
    }

    pub fn hold_results(&self, hold: bool) {
        self.hold_results.store(hold, Ordering::SeqCst);
    }

    pub fn set_execute_on_send(&self, execute: bool) {
        self.execute_on_send.store(execute, Ordering::SeqCst);
    }

    pub fn duplicate_next_result(&self) {
        self.duplicate_next_result.store(true, Ordering::SeqCst);
    }

    pub fn release_held(&self) -> usize {
        let mut held = self.held.lock().unwrap();
        let count = held.len();
        let mut results = self.results.lock().unwrap();
        results.extend(held.drain(..));
        count
    }

    pub fn queue_result(&self, result: BuildStepResult) {
        let mut results = self.results.lock().unwrap();
        if self.duplicate_next_result.swap(false, Ordering::SeqCst) {
            results.push_back(result.clone());
        }
        results.push_back(result);
    }

    pub fn cancel_count(&self) -> usize {
        self.cancels.lock().unwrap().len()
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
        if ack.accepted && self.execute_on_send.load(Ordering::SeqCst) {
            let results = worker.execute_lease(&lease.lease_id, at).await?;
            if self.hold_results.load(Ordering::SeqCst) {
                self.held.lock().unwrap().extend(results);
            } else {
                for result in results {
                    self.queue_result(result);
                }
            }
        }
        Ok(ack)
    }

    async fn send_cancel(
        &self,
        builder_node_id: NodeId,
        cancel: &BuildCancel,
    ) -> Result<(), NodError> {
        if self.fail_cancel.load(Ordering::SeqCst) {
            return Err(NodError::transport(
                "transport.unavailable",
                "injected cancel delivery failure",
            ));
        }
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
        progress: &BuildProgress,
    ) -> Result<(), NodError> {
        if self.fail_progress.load(Ordering::SeqCst) {
            return Err(NodError::transport(
                "transport.unavailable",
                "injected progress failure",
            ));
        }
        self.progresses.lock().unwrap().push(progress.clone());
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
            "test transport does not deliver builder results directly",
        ))
    }

    async fn send_claim(
        &self,
        coordinator_node_id: NodeId,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError> {
        let _ = (coordinator_node_id, claim);
        Ok(None)
    }

    async fn take_step_results(
        &self,
        _coordinator_node_id: NodeId,
    ) -> Result<Vec<BuildStepResult>, NodError> {
        if self.hold_results.load(Ordering::SeqCst) {
            return Ok(Vec::new());
        }
        Ok(self.results.lock().unwrap().drain(..).collect())
    }

    async fn deliver_result_ack(
        &self,
        builder_node_id: NodeId,
        ack: &BuildStepResultAck,
    ) -> Result<(), NodError> {
        if self.fail_ack_delivery.load(Ordering::SeqCst) {
            return Err(NodError::transport(
                "transport.unavailable",
                "injected result ack delivery failure",
            ));
        }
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

/// Mutable policy hook for policy-denial/reload tests.
#[derive(Default)]
pub struct TestPolicy {
    pub deny: Mutex<BTreeSet<String>>,
    pub require_approval: Mutex<BTreeSet<String>>,
    pub contexts: Mutex<Vec<BuildPolicyContext>>,
}

impl TestPolicy {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn deny(&self, action: &str) {
        self.deny.lock().unwrap().insert(action.to_string());
    }

    pub fn allow(&self, action: &str) {
        self.deny.lock().unwrap().remove(action);
        self.require_approval.lock().unwrap().remove(action);
    }

    pub fn require_approval(&self, action: &str) {
        self.require_approval
            .lock()
            .unwrap()
            .insert(action.to_string());
    }
}

#[async_trait]
impl BuildPolicyPort for TestPolicy {
    async fn authorize(
        &self,
        context: &BuildPolicyContext,
    ) -> Result<BuildPolicyDecision, NodError> {
        self.contexts.lock().unwrap().push(context.clone());
        if self
            .require_approval
            .lock()
            .unwrap()
            .contains(&context.action)
        {
            return Ok(BuildPolicyDecision::RequireApproval);
        }
        if self.deny.lock().unwrap().contains(&context.action) {
            return Ok(BuildPolicyDecision::Deny {
                detail: format!("policy denied action {}", context.action),
            });
        }
        Ok(BuildPolicyDecision::Allow)
    }
}

/// Builds a planner request for the test adapter (used by the agnosticism proof).
pub fn plan_request(target: &str, candidates: Vec<BuildCandidate>) -> DistributedBuildPlanRequest {
    DistributedBuildPlanRequest {
        request: BuildRequest {
            adapter_id: test_adapter_id(),
            source: source_pin(),
            targets: vec![TargetSelector::parse(target).unwrap()],
            verification: Some(VerificationMode::TrustedBuilder),
            constraints: BuildRequestConstraints::default(),
            authority: None,
            campaign_id: None,
            metadata: BTreeMap::new(),
        },
        mode: DistributedBuildMode::Required,
        verification: VerificationMode::TrustedBuilder,
        planner_config: BuildPlannerConfig::empty(),
        pool_selectors: vec!["tag:builder".into()],
        candidates,
        trust: BuildTrustPolicy {
            trusted_builder_node_ids: vec![NodeKeypair::from_secret_bytes([1; 32]).node_id()],
            ..BuildTrustPolicy::default()
        },
        authority: BuildAuthorityPolicy {
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            scope: vec!["scope-a".into()],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
        },
        limits: BuildPlanLimits::default(),
        metadata: BTreeMap::new(),
    }
}

/// Creates a signed lease directly for worker/restart tests.
#[allow(clippy::too_many_arguments)]
pub fn signed_lease(
    coordinator: &NodeKeypair,
    builder: &NodeKeypair,
    campaign: &str,
    lease_id: &str,
    steps: &[&str],
    epoch: u64,
    sequence: u64,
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
        coordinator_node_id: coordinator.node_id(),
        builder_node_id: builder.node_id(),
        authority_id: AuthorityId::parse("authority-1").unwrap(),
        authority_epoch: epoch,
        authority_sequence: sequence,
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
    lease.sign(coordinator).unwrap();
    lease
}
