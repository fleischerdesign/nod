//! Distributed build SPI ports: planner, executor, verifier, adapter registry,
//! campaign state persistence, GC roots and minimal policy/events/usage hooks.
//!
//! None of these ports embed build-system specifics: adapters register a
//! descriptor and supply opaque action payload handling behind these traits.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::{ArtifactCancellation, ArtifactHash, ArtifactManifest, ArtifactSource};
use crate::build::builder_state::BuildBuilderState;
use crate::build::descriptor::{
    validate_open_metadata, ActionKind, AuthorityId, BuildSystemDescriptor, BuildSystemId,
    CampaignId, LeaseId, OutputName, StepId, VerificationMode,
};
use crate::build::error::{BuildError, BuildFailure};
use crate::build::lease::{BuildLease, BuildLeaseIdentity};
use crate::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildStepResultAck,
};
use crate::build::model::{
    validate_text, ArtifactRef, BuildContentRef, BuildGraph, BuildOutputEvidence, BuildPlanHash,
    BuildRequest, BuildStep, BuildStepResult, BuildUsage, GraphDigest, SourcePin,
    VerificationRecord,
};
use crate::build::scheduler::CachedOutputPresence;
use crate::build::state::BuildCampaignState;
use crate::build::verify::{compare_rebuild_digests, CanonicalOutputDigest};
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::ports::artifact::GcRootLease;
use crate::time::Timestamp;

/// Open policy action ids used by build policy hooks.
pub mod build_action {
    /// Plan/preview a distributed build graph.
    pub const PLAN: &str = "build.plan";
    /// Issue a build lease.
    pub const LEASE: &str = "build.lease";
    /// Request/claim a build lease (pull mode).
    pub const CLAIM: &str = "build.claim";
    /// Execute a build step locally.
    pub const EXECUTE: &str = "build.execute";
    /// Verify build outputs.
    pub const VERIFY: &str = "build.verify";
    /// Report a build step result.
    pub const RESULT: &str = "build.result";
    /// Cancel a build campaign/step.
    pub const CANCEL: &str = "build.cancel";
    /// Read campaign/builder build status.
    pub const STATUS: &str = "build.status";
}

/// Open adapter configuration passed to planner/executor/verifier.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPlannerConfig {
    /// Open adapter-owned configuration settings (validated by the adapter).
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
}

impl BuildPlannerConfig {
    /// Empty settings map.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds config with one setting.
    pub fn with_setting(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings.insert(key.into(), value.into());
        self
    }

    /// Validates bounded settings metadata.
    pub fn validate(&self) -> Result<(), BuildError> {
        validate_open_metadata(&self.settings)
    }
}

/// Result of a planner request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPlannerOutcome {
    /// Deterministic distributable graph.
    Distributable(Box<BuildGraph>),
    /// Graph is not distributable; deterministic single-builder fallback.
    NotDistributable {
        /// Bounded machine/human reason (never secrets).
        reason: String,
        /// Adapter-declared fallback marker.
        fallback: Box<crate::build::model::BuildFallback>,
    },
}

impl BuildPlannerOutcome {
    /// Convenience constructor for a distributable graph.
    pub fn distributable(graph: BuildGraph) -> Self {
        Self::Distributable(Box::new(graph))
    }

    /// Convenience constructor for a non-distributable fallback outcome.
    pub fn not_distributable(
        reason: impl Into<String>,
        fallback: crate::build::model::BuildFallback,
    ) -> Self {
        Self::NotDistributable {
            reason: reason.into(),
            fallback: Box::new(fallback),
        }
    }
}

/// Build-system planner port: deterministic graph extraction without builds.
#[async_trait]
pub trait BuildPlannerPort: Send + Sync {
    /// Plans a pinned source into a build graph or non-distributable fallback.
    async fn plan(
        &self,
        request: &BuildRequest,
        config: &BuildPlannerConfig,
    ) -> Result<BuildPlannerOutcome, NodError>;
}

/// Input content materialization descriptor attached to an execution request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildInputArtifactMaterialization {
    /// Expected content reference (generic artifact or store closure).
    pub reference: BuildContentRef,
    /// Signed artifact manifest, when already available (Artifact only).
    pub manifest: Option<ArtifactManifest>,
    /// Manifest hash to fetch, when no inline manifest is supplied (Artifact only).
    pub manifest_hash: Option<ArtifactHash>,
    /// Remote/local artifact source, when fetch is needed (Artifact only).
    pub source: Option<ArtifactSource>,
}

impl BuildInputArtifactMaterialization {
    /// Validates the materialization descriptors.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.reference.validate()?;
        match &self.reference {
            BuildContentRef::StoreClosure(_) => {
                if self.manifest.is_some() || self.manifest_hash.is_some() || self.source.is_some()
                {
                    return Err(BuildError::InputUntrusted(
                        "store closure input must not carry generic artifact manifest/source fields"
                            .into(),
                    ));
                }
                Ok(())
            }
            BuildContentRef::Artifact(artifact) => {
                if let Some(manifest) = &self.manifest {
                    manifest
                        .validate()
                        .map_err(|error| BuildError::InputUntrusted(error.to_string()))?;
                    if manifest.content_hash != artifact.content_hash {
                        return Err(BuildError::InputUntrusted(format!(
                            "input manifest content hash {} does not match artifact ref {}",
                            manifest.content_hash, artifact.content_hash
                        )));
                    }
                    if let Some(manifest_hash) = &self.manifest_hash {
                        let bytes = manifest.canonical_bytes().map_err(|error| {
                            BuildError::InputUntrusted(format!(
                                "cannot canonicalize input manifest: {error}"
                            ))
                        })?;
                        if ArtifactHash::of_bytes(&bytes) != *manifest_hash {
                            return Err(BuildError::InputUntrusted(
                                "input manifest hash does not match canonical inline manifest"
                                    .into(),
                            ));
                        }
                    }
                }
                if let Some(source) = &self.source {
                    source
                        .validate()
                        .map_err(|error| BuildError::InputUntrusted(error.to_string()))?;
                }
                Ok(())
            }
        }
    }
}

/// Request to execute one build step locally on a builder.
#[derive(Clone)]
pub struct BuildStepExecutionRequest {
    /// Step definition (opaque action payload included).
    pub step: BuildStep,
    /// Graph digest the step belongs to.
    pub graph_digest: GraphDigest,
    /// Plan hash the execution was authorized under, when any.
    pub plan_hash: Option<BuildPlanHash>,
    /// Campaign identifier, when any.
    pub campaign_id: Option<CampaignId>,
    /// Pinned source identity.
    pub source: SourcePin,
    /// Adapter id that must match the step action adapter.
    pub adapter_id: BuildSystemId,
    /// Required verification mode.
    pub verification: VerificationMode,
    /// Builder node identity.
    pub builder_node_id: NodeId,
    /// Lease identity/fencing tuple, when executed under a lease.
    pub lease: Option<BuildLeaseIdentity>,
    /// Attempt number starting at 1.
    pub attempt: u32,
    /// Effective timeout override in milliseconds (step requirement wins when set).
    pub timeout_ms: Option<u64>,
    /// Cooperative cancellation token.
    pub cancellation: ArtifactCancellation,
    /// Open adapter configuration.
    pub config: BuildPlannerConfig,
    /// Input artifact materialization descriptors (by content hash).
    pub input_artifacts: Vec<BuildInputArtifactMaterialization>,
}

impl std::fmt::Debug for BuildStepExecutionRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BuildStepExecutionRequest")
            .field("step_id", &self.step.id)
            .field("graph_digest", &self.graph_digest)
            .field("verification", &self.verification)
            .field("builder_node_id", &self.builder_node_id)
            .field("attempt", &self.attempt)
            .field("timeout_ms", &self.timeout_ms)
            .finish()
    }
}

impl BuildStepExecutionRequest {
    /// Validates request structure before any side effects.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.step.validate()?;
        if self.step.action.adapter_id != self.adapter_id {
            return Err(BuildError::AdapterUnsupported(format!(
                "step `{}` action adapter `{}` does not match request adapter `{}`",
                self.step.id, self.step.action.adapter_id, self.adapter_id
            )));
        }
        if self.attempt == 0 {
            return Err(BuildError::GraphInvalid(
                "execution attempt must be greater than zero".into(),
            ));
        }
        if self.timeout_ms == Some(0) || self.step.requirements.timeout_ms == Some(0) {
            return Err(BuildError::GraphInvalid(
                "execution timeout must be greater than zero".into(),
            ));
        }
        self.source.validate()?;
        if let Some(lease) = &self.lease {
            if lease.builder_node_id != self.builder_node_id {
                return Err(BuildError::LeaseConflict(
                    "execution builder id does not match lease builder id".into(),
                ));
            }
        }
        if self.verification == VerificationMode::ContentAddressed
            && self
                .step
                .outputs
                .iter()
                .any(|output| output.expected_identity.is_none())
        {
            return Err(BuildError::VerificationUnsupported(
                "content-addressed execution requires expected identities for every output".into(),
            ));
        }
        if self.verification == VerificationMode::RebuildVerify
            && self.step.requirements.rebuild_verifiability
                == crate::build::descriptor::RebuildVerifiability::NotSupported
        {
            return Err(BuildError::VerificationUnsupported(
                "rebuild-verify execution requires an explicitly rebuildable step".into(),
            ));
        }
        self.config.validate()?;
        for materialization in &self.input_artifacts {
            materialization.validate()?;
        }
        Ok(())
    }

    /// Effective timeout: step requirement overrides request/plan default.
    pub fn effective_timeout_ms(&self) -> Option<u64> {
        self.step.requirements.timeout_ms.or(self.timeout_ms)
    }
}

/// Build step executor port: executes one step locally and exports outputs.
#[async_trait]
pub trait BuildStepExecutorPort: Send + Sync {
    /// Executes the step locally under the request's verification/timeout
    /// policy and returns a signed terminal result (success or typed failure).
    async fn execute(
        &self,
        request: &BuildStepExecutionRequest,
    ) -> Result<BuildStepResult, NodError>;
}

/// Request to verify a produced step result under a verification mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildVerificationRequest {
    /// Step definition (action payload included).
    pub step: BuildStep,
    /// Graph digest.
    pub graph_digest: GraphDigest,
    /// Required verification mode.
    pub verification: VerificationMode,
    /// Step result/output evidence to verify.
    pub result: BuildStepResult,
    /// Open adapter configuration.
    pub config: BuildPlannerConfig,
}

impl BuildVerificationRequest {
    /// Validates structural request fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        self.step.validate()?;
        self.result.validate()?;
        if self.result.graph_digest != self.graph_digest {
            return Err(BuildError::PlanMismatch(
                "verification result graph digest does not match request".into(),
            ));
        }
        if self.result.step_id != self.step.id {
            return Err(BuildError::VerificationFailed(
                "verification result step id does not match step".into(),
            ));
        }
        self.config.validate()
    }
}

/// Request to compute canonical comparable output digests for a result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildCanonicalDigestRequest {
    /// Step definition (action payload included).
    pub step: BuildStep,
    /// Step result/output evidence.
    pub result: BuildStepResult,
    /// Open adapter configuration.
    pub config: BuildPlannerConfig,
}

/// Result of adapter verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildVerificationOutcome {
    /// Mode verified.
    pub mode: VerificationMode,
    /// Whether verification passed.
    pub verified: bool,
    /// Canonical output digests (used for rebuild comparison/storage).
    pub digests: Vec<CanonicalOutputDigest>,
    /// Optional bounded detail.
    pub detail: Option<String>,
}

/// Build step verifier port.
#[async_trait]
pub trait BuildStepVerifierPort: Send + Sync {
    /// Verifies outputs/evidence under the requested mode.
    async fn verify(
        &self,
        request: &BuildVerificationRequest,
    ) -> Result<BuildVerificationOutcome, NodError>;

    /// Computes canonical comparable output digests for a result.
    async fn canonical_digests(
        &self,
        request: &BuildCanonicalDigestRequest,
    ) -> Result<Vec<CanonicalOutputDigest>, NodError>;

    /// Pure local comparison primitive for independent rebuild verification.
    fn compare_rebuild_outputs(
        &self,
        first: &[CanonicalOutputDigest],
        second: &[CanonicalOutputDigest],
    ) -> Result<(), NodError> {
        compare_rebuild_digests(first, second).map_err(Into::into)
    }
}

/// Runtime-registered adapter bundle (descriptor + optional SPI ports).
pub trait BuildSystemAdapter: Send + Sync {
    /// Adapter descriptor (validated/normalized by the registry).
    fn descriptor(&self) -> BuildSystemDescriptor;

    /// Planner implementation, when the adapter can plan graphs.
    fn planner(&self) -> Option<Arc<dyn BuildPlannerPort>> {
        None
    }

    /// Local executor implementation, when the adapter can execute steps.
    fn executor(&self) -> Option<Arc<dyn BuildStepExecutorPort>> {
        None
    }

    /// Verifier implementation, when the adapter can verify outputs.
    fn verifier(&self) -> Option<Arc<dyn BuildStepVerifierPort>> {
        None
    }
}

/// Runtime adapter/descriptor registry port.
pub trait BuildAdapterRegistryPort: Send + Sync {
    /// Registers an adapter, refusing duplicates or invalid descriptors.
    fn register(&self, adapter: Arc<dyn BuildSystemAdapter>) -> Result<(), NodError>;

    /// Looks up a descriptor by adapter id.
    fn descriptor(&self, id: &BuildSystemId) -> Result<BuildSystemDescriptor, NodError>;

    /// Lists registered descriptors deterministically by adapter id.
    fn descriptors(&self) -> Result<Vec<BuildSystemDescriptor>, NodError>;

    /// Looks up a planner by adapter id.
    fn planner(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildPlannerPort>, NodError>;

    /// Looks up a local executor by adapter id.
    fn executor(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildStepExecutorPort>, NodError>;

    /// Looks up a verifier by adapter id.
    fn verifier(&self, id: &BuildSystemId) -> Result<Arc<dyn BuildStepVerifierPort>, NodError>;

    /// Looks up an optional adapter verifier, returning `None` when the
    /// adapter does not supply one (core verification still applies).
    fn verifier_optional(&self, id: &BuildSystemId) -> Option<Arc<dyn BuildStepVerifierPort>> {
        let _ = id;
        None
    }
}

/// Campaign state persistence port (schema-versioned, atomic).
#[async_trait]
pub trait BuildCampaignStatePort: Send + Sync {
    /// Loads one campaign state, or `None` when absent.
    async fn load(&self, campaign_id: &CampaignId) -> Result<Option<BuildCampaignState>, NodError>;

    /// Atomically persists one validated campaign state.
    async fn save(&self, state: &BuildCampaignState) -> Result<(), NodError>;

    /// Deletes one campaign state, returning whether it existed.
    async fn delete(&self, campaign_id: &CampaignId) -> Result<bool, NodError>;

    /// Lists persisted campaign ids deterministically.
    async fn list(&self) -> Result<Vec<CampaignId>, NodError>;
}

/// Builder private lease/fencing/result-replay state persistence port.
#[async_trait]
pub trait BuildBuilderStatePort: Send + Sync {
    /// Loads persisted builder state, or `None` when absent.
    async fn load(&self) -> Result<Option<BuildBuilderState>, NodError>;

    /// Atomically persists validated builder state write-ahead.
    async fn save(&self, state: &BuildBuilderState) -> Result<(), NodError>;
}

/// Opaque held per-campaign lock guard; dropping it releases the lock.
pub trait BuildCampaignLockGuard: Send + Sync {}

/// Per-campaign coordinator lock port (shared state).
#[async_trait]
pub trait BuildCampaignLockPort: Send + Sync {
    /// Acquires the exclusive per-campaign lock, failing typed when held.
    async fn lock_campaign(
        &self,
        campaign_id: &CampaignId,
    ) -> Result<Box<dyn BuildCampaignLockGuard>, NodError>;
}

/// Content transfer/presence and GC-root lifecycle port used by build workers
/// and coordinators. Generic artifacts cover opaque content/graph documents;
/// native store closures use `StorePathDistributionPort`.
#[async_trait]
pub trait BuildContentTransferPort: Send + Sync {
    /// Free bytes available for build storage preflight.
    async fn available_bytes(&self) -> Result<u64, NodError> {
        Ok(u64::MAX)
    }

    /// Whether content for `reference` is already present and verifiable.
    async fn has_reference(&self, reference: &BuildContentRef) -> Result<bool, NodError>;

    /// Fetches/materializes an input reference and returns bytes transferred.
    async fn materialize_reference(&self, reference: &BuildContentRef) -> Result<u64, NodError>;

    /// Verifies a reference's remote content/digest without trusting or
    /// importing an already-present local store path; returns the canonical
    /// output digest when the transport can verify it.
    async fn verify_reference_digest(
        &self,
        reference: &BuildContentRef,
    ) -> Result<Option<crate::build::model::CanonicalDigest>, NodError> {
        let _ = reference;
        Ok(None)
    }

    /// Publishes one produced output reference for transfer and verifies the
    /// serving publication, returning bytes published.
    async fn publish_output(&self, evidence: &BuildOutputEvidence) -> Result<u64, NodError>;

    /// Releases a serving publication for a reference once the coordinator
    /// acknowledged consumption or the producing attempt is terminal.
    async fn release_reference(&self, reference: &BuildContentRef) -> Result<(), NodError> {
        let _ = reference;
        Ok(())
    }

    /// Stores a content-addressed graph document, returning its artifact ref.
    async fn put_graph(&self, graph: &BuildGraph) -> Result<ArtifactRef, NodError>;

    /// Publishes/prepares one external input locator as a transferable
    /// reference (Nix store paths become store closures; opaque locators may
    /// use the generic artifact plane), or `None` when local-only/missing.
    async fn prepare_external_input(
        &self,
        locator: &str,
    ) -> Result<Option<BuildContentRef>, NodError> {
        let _ = locator;
        Ok(None)
    }

    /// Fetches a graph document by digest/reference.
    async fn fetch_graph(
        &self,
        digest: &GraphDigest,
        reference: Option<&ArtifactRef>,
    ) -> Result<BuildGraph, NodError>;

    /// Acquires GC-root links for campaign inputs/outputs.
    async fn acquire_gc_roots(
        &self,
        lease_id: &str,
        store_paths: &[String],
    ) -> Result<GcRootLease, NodError>;

    /// Releases GC-root links idempotently.
    async fn release_gc_roots(&self, lease: &GcRootLease) -> Result<(), NodError>;

    /// Whether every root link in `lease` still exists.
    async fn has_gc_roots(&self, lease: &GcRootLease) -> Result<bool, NodError>;

    /// Cache/presence query for one step's declared outputs.
    async fn cached_outputs(
        &self,
        step: &BuildStep,
        verification: VerificationMode,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        let _ = (step, verification);
        Ok(Vec::new())
    }

    /// Cache/presence query with the active plan trust policy and local node
    /// identity so signed cached-output provenance can be checked against the
    /// plan's trusted builder set.
    async fn cached_outputs_with_trust(
        &self,
        step: &BuildStep,
        verification: VerificationMode,
        trust: &crate::build::plan::BuildTrustPolicy,
        local_node_id: NodeId,
    ) -> Result<Vec<CachedOutputPresence>, NodError> {
        let _ = (trust, local_node_id);
        self.cached_outputs(step, verification).await
    }

    /// Whether this transfer can publish/fetch graph artifacts across nodes
    /// (requires the optional artifact plane).
    fn remote_transfer_available(&self) -> bool {
        true
    }
}

/// Signed build-graph-v2 message transport port (node protocol adapter).
///
/// Implementations resolve the remote node identity to its transport
/// connection and require negotiated `build-graph-v2`; no transport-specific
/// types leak into application code.
#[async_trait]
pub trait BuildTransportPort: Send + Sync {
    /// Pushes a signed lease and waits for the builder acknowledgement.
    async fn send_lease(
        &self,
        builder_node_id: NodeId,
        lease: &BuildLease,
    ) -> Result<BuildLeaseAck, NodError>;

    /// Sends coordinator cancellation (best-effort; no acknowledgement).
    async fn send_cancel(
        &self,
        builder_node_id: NodeId,
        cancel: &BuildCancel,
    ) -> Result<(), NodError>;

    /// Sends progress/heartbeat or lease renewal (best effort; the coordinator
    /// persists any granted expiry extension in campaign/lease state).
    async fn send_progress(
        &self,
        peer_node_id: NodeId,
        progress: &BuildProgress,
    ) -> Result<(), NodError>;

    /// Sends a signed terminal step result and waits for the coordinator ack.
    async fn send_step_result(
        &self,
        coordinator_node_id: NodeId,
        result: &BuildStepResult,
    ) -> Result<BuildStepResultAck, NodError>;

    /// Sends a builder pull-mode claim and returns an offered lease, if any.
    async fn send_claim(
        &self,
        coordinator_node_id: NodeId,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError>;

    /// Drains signed step results received by an in-process/test transport.
    /// Network transports deliver results through the protocol handler; the
    /// default returns no queued results.
    async fn take_step_results(
        &self,
        coordinator_node_id: NodeId,
    ) -> Result<Vec<BuildStepResult>, NodError> {
        let _ = coordinator_node_id;
        Ok(Vec::new())
    }

    /// Delivers a coordinator result acknowledgement back to the builder
    /// worker (in-process/test transports); network transports return the ack
    /// on the result stream directly.
    async fn deliver_result_ack(
        &self,
        builder_node_id: NodeId,
        ack: &BuildStepResultAck,
    ) -> Result<(), NodError> {
        let _ = (builder_node_id, ack);
        Ok(())
    }
}

/// Node-protocol handler port for incoming `build-graph-v2` messages.
///
/// Transport adapters verify framing/feature negotiation and authenticated
/// peer identity, then invoke these typed handlers. Handlers enforce
/// signature/binding/nonce/expiry/fencing/policy/state and return signed
/// acknowledgements or leases.
#[async_trait]
pub trait BuildProtocolHandlerPort: Send + Sync {
    /// Handles an incoming coordinator lease offer (builder side).
    async fn handle_build_lease(
        &self,
        lease: BuildLease,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildLeaseAck, NodError>;

    /// Handles an incoming builder claim (coordinator side), returning an
    /// offered lease when one is available.
    async fn handle_build_claim(
        &self,
        claim: BuildClaim,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<Option<BuildLease>, NodError>;

    /// Handles builder progress/renewal (coordinator side).
    async fn handle_build_progress(
        &self,
        progress: BuildProgress,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError>;

    /// Handles coordinator cancellation (builder side).
    async fn handle_build_cancel(
        &self,
        cancel: BuildCancel,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError>;

    /// Handles a signed terminal step result (coordinator side).
    async fn handle_build_step_result(
        &self,
        result: BuildStepResult,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<BuildStepResultAck, NodError>;

    /// Handles coordinator result acknowledgement (builder side).
    async fn handle_build_step_result_ack(
        &self,
        ack: BuildStepResultAck,
        peer_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError>;
}

/// Build policy decision for a hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildPolicyDecision {
    /// Allowed.
    Allow,
    /// Requires an approval bound to the plan hash.
    RequireApproval,
    /// Denied with a bounded detail.
    Deny {
        /// Denial detail (never secrets).
        detail: String,
    },
}

/// Context passed to a build policy hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildPolicyContext {
    /// Open action id (for example `build.plan`).
    pub action: String,
    /// Campaign id, when known.
    #[serde(default)]
    pub campaign_id: Option<CampaignId>,
    /// Plan hash, when known.
    #[serde(default)]
    pub plan_hash: Option<BuildPlanHash>,
    /// Adapter id, when known.
    #[serde(default)]
    pub adapter_id: Option<BuildSystemId>,
    /// Verification mode, when known.
    #[serde(default)]
    pub verification: Option<VerificationMode>,
    /// Authority context, when known.
    #[serde(default)]
    pub authority: Option<crate::build::model::BuildAuthorityPolicy>,
    /// Builder node id, when known.
    #[serde(default)]
    pub builder_node_id: Option<NodeId>,
    /// Optional authenticated actor/principal identifier.
    #[serde(default)]
    pub actor: Option<String>,
}

impl BuildPolicyContext {
    /// Validates bounded context fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        validate_text("policy action", &self.action, 128)?;
        if self.action.chars().any(|c| c.is_whitespace() || c == '\0') {
            return Err(BuildError::GraphInvalid(
                "policy action must not contain whitespace".into(),
            ));
        }
        if let Some(actor) = &self.actor {
            validate_text("policy actor", actor, 256)?;
        }
        if let Some(authority) = &self.authority {
            authority.validate()?;
        }
        Ok(())
    }
}

/// Policy/authorization hook port for build actions.
#[async_trait]
pub trait BuildPolicyPort: Send + Sync {
    /// Authorizes one build action/context.
    async fn authorize(
        &self,
        context: &BuildPolicyContext,
    ) -> Result<BuildPolicyDecision, NodError>;
}

/// Usage record for one build campaign/step/builder attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildUsageRecord {
    /// Campaign id.
    pub campaign_id: CampaignId,
    /// Step id, when step-scoped.
    #[serde(default)]
    pub step_id: Option<StepId>,
    /// Builder node id, when builder-scoped.
    #[serde(default)]
    pub builder_node_id: Option<NodeId>,
    /// Lease id, when lease-scoped.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
    /// Attempt number, when known.
    #[serde(default)]
    pub attempt: Option<u32>,
    /// Usage counters.
    pub usage: BuildUsage,
    /// Record time.
    pub recorded_at: Timestamp,
}

impl BuildUsageRecord {
    /// Validates bounded usage record fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.attempt == Some(0) {
            return Err(BuildError::StateInconsistent(
                "usage attempt must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Build usage/metering hook port.
pub trait BuildUsagePort: Send + Sync {
    /// Records idempotent build usage counters (adapter persistence owns keys).
    fn record_usage(&self, record: &BuildUsageRecord) -> Result<(), NodError>;
}

/// Lifecycle event emitted by build planning/execution/coordination hooks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildLifecycleEvent {
    /// Plan preview/assembly completed.
    PlanPreviewed {
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Graph digest.
        graph_digest: GraphDigest,
        /// Adapter id.
        adapter_id: BuildSystemId,
        /// Verification mode.
        verification: VerificationMode,
        /// Event time.
        at: Timestamp,
    },
    /// Deterministic fallback selected before building.
    PlanFallback {
        /// Adapter id.
        adapter_id: BuildSystemId,
        /// Bounded reason.
        reason: String,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign planned.
    CampaignPlanned {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Graph digest.
        graph_digest: GraphDigest,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign started.
    CampaignStarted {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign resumed.
    CampaignResumed {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Resume count.
        resume_count: u32,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign completed.
    CampaignCompleted {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign failed.
    CampaignFailed {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign cancelled.
    CampaignCancelled {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Plan hash.
        plan_hash: BuildPlanHash,
        /// Optional bounded detail.
        #[serde(default)]
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Lease issued.
    LeaseIssued {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Lease id.
        lease_id: LeaseId,
        /// Covered step ids.
        step_ids: Vec<StepId>,
        /// Builder node id.
        builder_node_id: NodeId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Lease accepted/queued by builder.
    LeaseAccepted {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Lease id.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Lease rejected by builder.
    LeaseRejected {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Lease id.
        lease_id: LeaseId,
        /// Optional bounded detail.
        #[serde(default)]
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Lease expired.
    LeaseExpired {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Lease id.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Lease cancelled.
    LeaseCancelled {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Lease id.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Step queued/pending.
    StepQueued {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step ready to lease.
    StepReady {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step assigned to a lease/builder.
    StepAssigned {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Lease id.
        lease_id: LeaseId,
        /// Builder node id.
        builder_node_id: NodeId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Step running.
    StepRunning {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Lease id.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Step skipped from verified cache.
    StepCached {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step outputs verified.
    StepVerified {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Verification record.
        verification: VerificationRecord,
        /// Event time.
        at: Timestamp,
    },
    /// Step failed.
    StepFailed {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Step retry scheduled.
    StepRetried {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Attempt number.
        attempt: u32,
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Step completed/done.
    StepCompleted {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Verification failure (outputs quarantined/rejected, never activated).
    VerificationFailed {
        /// Campaign id.
        campaign_id: CampaignId,
        /// Step id.
        step_id: StepId,
        /// Bounded detail.
        detail: String,
        /// Event time.
        at: Timestamp,
    },
    /// Policy denial.
    PolicyDenied {
        /// Action id.
        action: String,
        /// Bounded detail.
        detail: String,
        /// Event time.
        at: Timestamp,
    },
    /// Revocation/authority loss event.
    Revoked {
        /// Campaign id, when known.
        #[serde(default)]
        campaign_id: Option<CampaignId>,
        /// Affected node id, when known.
        #[serde(default)]
        node_id: Option<NodeId>,
        /// Bounded detail.
        detail: String,
        /// Event time.
        at: Timestamp,
    },
}

impl BuildLifecycleEvent {
    /// Validates bounded string fields on an event.
    pub fn validate(&self) -> Result<(), BuildError> {
        let check = |field: &str, value: &str, max: usize| {
            if value.len() > max || value.chars().any(char::is_control) {
                Err(BuildError::StateInconsistent(format!(
                    "{field} exceeds {max} characters or contains control characters"
                )))
            } else {
                Ok(())
            }
        };
        match self {
            BuildLifecycleEvent::PlanFallback { reason, .. } => check("reason", reason, 4096),
            BuildLifecycleEvent::CampaignCancelled {
                detail: Some(d), ..
            }
            | BuildLifecycleEvent::LeaseRejected {
                detail: Some(d), ..
            } => check("detail", d, 4096),
            BuildLifecycleEvent::VerificationFailed { detail, .. }
            | BuildLifecycleEvent::Revoked { detail, .. } => check("detail", detail, 4096),
            BuildLifecycleEvent::PolicyDenied { action, detail, .. } => {
                check("detail", detail, 4096)?;
                check("action", action, 128)
            }
            BuildLifecycleEvent::CampaignFailed { failure, .. }
            | BuildLifecycleEvent::StepFailed { failure, .. }
            | BuildLifecycleEvent::StepRetried { failure, .. } => failure.validate(),
            _ => Ok(()),
        }
    }
}

/// Build lifecycle event sink hook port.
pub trait BuildEventSinkPort: Send + Sync {
    /// Emits one build lifecycle event (sink owns persistence/sequencing).
    fn emit(&self, event: &BuildLifecycleEvent);
}

/// No-op event sink for callers that only need typed plumbing.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopBuildEventSink;

impl BuildEventSinkPort for NoopBuildEventSink {
    fn emit(&self, event: &BuildLifecycleEvent) {
        let _ = event;
    }
}

/// Re-exported open action kind helper for adapters.
pub fn adapter_action_matches(step: &BuildStep, kind: &ActionKind, version: u32) -> bool {
    &step.action.action_kind == kind && step.action.schema_version == version
}

/// Temporary helper asserting authority ids are bounded for hook consumers.
pub fn validate_authority_id(id: &AuthorityId) -> Result<(), BuildError> {
    validate_text("authority id", id.as_str(), 128)
}

/// Helper for adapters exporting one canonical digest per output name.
pub fn canonical_digest_for_output(
    output: OutputName,
    digest: crate::build::model::CanonicalDigest,
) -> CanonicalOutputDigest {
    CanonicalOutputDigest { output, digest }
}

/// Placeholder type alias to keep imports explicit; unused outside tests.
pub type BuildOutputName = OutputName;

#[cfg(test)]
mod tests {
    fn test_node_id(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    use super::*;
    use crate::build::descriptor::{
        ActionSchema, BuildRebuildSupport, BuildRequirements, OutputName, PlatformLabel,
    };
    use crate::build::error::BuildFailure;
    use crate::build::model::{ActionEnvelope, BuildOutputSpec, BuildStep};
    use crate::time::from_unix_secs;
    use std::collections::BTreeMap;

    fn step() -> BuildStep {
        BuildStep {
            id: StepId::parse("leaf").unwrap(),
            action: ActionEnvelope::new(
                BuildSystemId::parse("test").unwrap(),
                ActionKind::parse("test.action").unwrap(),
                1,
                b"payload".to_vec(),
            )
            .unwrap(),
            inputs: Vec::new(),
            depends_on: Vec::new(),
            outputs: vec![BuildOutputSpec {
                name: OutputName::parse("out").unwrap(),
                expected_identity: None,
                verification_hints: BTreeMap::new(),
            }],
            requirements: BuildRequirements::for_platform(PlatformLabel::parse("linux").unwrap()),
            metadata: BTreeMap::new(),
        }
    }

    #[test]
    fn planner_config_and_execution_request_validate_modes_and_bounds() {
        let config = BuildPlannerConfig::empty().with_setting("rebuild_verify_names", "a,b");
        config.validate().unwrap();
        let mut bad = BTreeMap::new();
        bad.insert("secret_key".into(), "x".into());
        assert!(BuildPlannerConfig { settings: bad }.validate().is_err());

        let request = BuildStepExecutionRequest {
            step: step(),
            graph_digest: GraphDigest::from_hex(&"a".repeat(64)).unwrap(),
            plan_hash: None,
            campaign_id: None,
            source: SourcePin::pinned("rev", None, None).unwrap(),
            adapter_id: BuildSystemId::parse("test").unwrap(),
            verification: VerificationMode::TrustedBuilder,
            builder_node_id: test_node_id(1),
            lease: None,
            attempt: 1,
            timeout_ms: Some(1000),
            cancellation: ArtifactCancellation::new(),
            config: config.clone(),
            input_artifacts: Vec::new(),
        };
        request.validate().unwrap();
        assert_eq!(request.effective_timeout_ms(), Some(1000));
        let mut bad = request.clone();
        bad.attempt = 0;
        assert!(bad.validate().is_err());
        let mut bad = request.clone();
        bad.adapter_id = BuildSystemId::parse("other").unwrap();
        assert!(matches!(
            bad.validate(),
            Err(BuildError::AdapterUnsupported(_))
        ));
        let mut bad = request.clone();
        bad.verification = VerificationMode::ContentAddressed;
        assert!(matches!(
            bad.validate(),
            Err(BuildError::VerificationUnsupported(_))
        ));
        let mut bad = request.clone();
        bad.verification = VerificationMode::RebuildVerify;
        assert!(matches!(
            bad.validate(),
            Err(BuildError::VerificationUnsupported(_))
        ));

        let descriptor = BuildSystemDescriptor {
            adapter_id: BuildSystemId::parse("test").unwrap(),
            adapter_version: "1".into(),
            descriptor_schema_version: 1,
            action_schemas: vec![ActionSchema {
                action_kind: ActionKind::parse("test.action").unwrap(),
                schema_version: 1,
            }],
            verification_modes: vec![VerificationMode::TrustedBuilder],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: Vec::new(),
            isolation: vec![crate::build::descriptor::IsolationPolicy::Sandboxed],
            network_policies: vec![crate::build::descriptor::NetworkPolicy::None],
            supports_distributed_graph: true,
            rebuild_support: BuildRebuildSupport::default(),
            metadata: BTreeMap::new(),
        };
        assert!(descriptor.normalized_validated().is_ok());
        assert!(adapter_action_matches(
            &step(),
            &ActionKind::parse("test.action").unwrap(),
            1
        ));
        assert!(!adapter_action_matches(
            &step(),
            &ActionKind::parse("test.action").unwrap(),
            2
        ));
    }

    #[test]
    fn hooks_events_and_usage_records_validate() {
        let policy = BuildPolicyContext {
            action: build_action::PLAN.into(),
            campaign_id: Some(CampaignId::parse("c-1").unwrap()),
            plan_hash: Some(BuildPlanHash::from_hex(&"a".repeat(64)).unwrap()),
            adapter_id: Some(BuildSystemId::parse("test").unwrap()),
            verification: Some(VerificationMode::TrustedBuilder),
            authority: None,
            builder_node_id: None,
            actor: Some("node:abc".into()),
        };
        policy.validate().unwrap();
        let mut bad = policy.clone();
        bad.action = "build plan".into();
        assert!(bad.validate().is_err());

        let at = from_unix_secs(1_700_000_000);
        let events = vec![
            BuildLifecycleEvent::PlanPreviewed {
                plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
                graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
                adapter_id: BuildSystemId::parse("test").unwrap(),
                verification: VerificationMode::TrustedBuilder,
                at,
            },
            BuildLifecycleEvent::PlanFallback {
                adapter_id: BuildSystemId::parse("test").unwrap(),
                reason: "not distributable".into(),
                at,
            },
            BuildLifecycleEvent::CampaignPlanned {
                campaign_id: CampaignId::parse("c-1").unwrap(),
                plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
                graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
                at,
            },
            BuildLifecycleEvent::StepFailed {
                campaign_id: CampaignId::parse("c-1").unwrap(),
                step_id: StepId::parse("leaf").unwrap(),
                failure: BuildFailure::from_error(&BuildError::OutputMismatch("x".into())),
                at,
            },
            BuildLifecycleEvent::PolicyDenied {
                action: build_action::EXECUTE.into(),
                detail: "denied".into(),
                at,
            },
        ];
        for event in &events {
            event.validate().unwrap();
            let json = serde_json::to_string(event).unwrap();
            let decoded: BuildLifecycleEvent = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, event);
        }
        let sink = NoopBuildEventSink;
        sink.emit(&events[0]);

        let usage = BuildUsageRecord {
            campaign_id: CampaignId::parse("c-1").unwrap(),
            step_id: Some(StepId::parse("leaf").unwrap()),
            builder_node_id: Some(test_node_id(1)),
            lease_id: Some(LeaseId::parse("lease-1").unwrap()),
            attempt: Some(1),
            usage: BuildUsage {
                bytes_in: 10,
                bytes_out: 20,
                outputs_count: 1,
                ..BuildUsage::default()
            },
            recorded_at: at,
        };
        usage.validate().unwrap();
        let mut bad = usage.clone();
        bad.attempt = Some(0);
        assert!(bad.validate().is_err());
        assert!(validate_authority_id(&AuthorityId::parse("authority-1").unwrap()).is_ok());
        let digest = CanonicalOutputDigest {
            output: OutputName::parse("out").unwrap(),
            digest: crate::build::model::CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap(),
        };
        assert_eq!(
            canonical_digest_for_output(OutputName::parse("out").unwrap(), digest.digest.clone()),
            digest
        );
        let _ = BuildVerificationOutcome {
            mode: VerificationMode::TrustedBuilder,
            verified: true,
            digests: vec![digest],
            detail: None,
        };
        let _ = compare_rebuild_digests(&[], &[]);
        let _ = (
            OutputName::parse("x").unwrap(),
            BuildOutputName::parse("y").unwrap(),
        );
    }
    #[test]
    fn content_ref_materialization_rejects_generic_fields_on_store_closures() {
        use crate::build::model::BuildContentRef;
        use crate::store_path::StoreClosureRef;
        let reference = StoreClosureRef {
            root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-out".into(),
            closure_digest: ArtifactHash::of_bytes(b"closure"),
            source_node_id: test_node_id(2),
            source_ticket: Some("nod-iroh:v1:ticket".into()),
        };
        let valid = BuildInputArtifactMaterialization {
            reference: BuildContentRef::StoreClosure(reference.clone()),
            manifest: None,
            manifest_hash: None,
            source: None,
        };
        valid.validate().unwrap();
        let manifest = ArtifactManifest {
            artifact_id: "artifact-1".into(),
            version: crate::artifact::ARTIFACT_MANIFEST_VERSION,
            kind: crate::artifact::ArtifactKind::generic(),
            content_hash: ArtifactHash::of_bytes(b"x"),
            size_bytes: 1,
            chunks: Vec::new(),
            serving_node_id: test_node_id(3),
            manifest_signature: None,
            created_at: from_unix_secs(1_700_000_000),
            metadata: BTreeMap::new(),
        };
        let with_manifest = BuildInputArtifactMaterialization {
            reference: BuildContentRef::StoreClosure(reference.clone()),
            manifest: Some(manifest.clone()),
            manifest_hash: None,
            source: None,
        };
        assert!(matches!(
            with_manifest.validate(),
            Err(BuildError::InputUntrusted(_))
        ));
        let with_source = BuildInputArtifactMaterialization {
            reference: BuildContentRef::StoreClosure(reference),
            manifest: None,
            manifest_hash: None,
            source: Some(ArtifactSource::new("iroh", "nod-iroh:v1:ticket").unwrap()),
        };
        assert!(matches!(
            with_source.validate(),
            Err(BuildError::InputUntrusted(_))
        ));
        let artifact = BuildInputArtifactMaterialization {
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"x"),
                size_bytes: 1,
                artifact_id: Some("artifact-1".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            manifest: None,
            manifest_hash: None,
            source: None,
        };
        artifact.validate().unwrap();
    }
}
