//! Build-system-agnostic distributed build domain: open adapter descriptors,
//! content-addressed graphs and actions, deterministic plans/hashes, pure
//! scheduler primitives, signed leases, campaign state and typed errors.
//!
//! No build-system-specific types, paths, commands or payload semantics live
//! in this module; adapters map their native identities behind the build
//! ports. Pure domain evaluation is enforced by adapters (never impure), and
//! adapters must explicitly declare rebuild verifiability rather than the core
//! inferring it from graph shape.

pub mod builder_state;
pub mod config;
pub mod descriptor;
pub mod error;
pub mod lease;
pub mod message;
pub mod model;
pub mod plan;
pub mod scheduler;
pub mod state;
pub mod verify;

pub use builder_state::{
    BuildBuilderState, BuilderAuthorityCursor, BuilderLeaseEntry, BuilderLeaseStatus,
    BuilderNonceEntry, BuilderResultRecord, CompletedResultDigest, LeaseAcceptOutcome,
    BUILD_BUILDER_STATE_SCHEMA_VERSION, MAX_BUILDER_LEASE_HISTORY, MAX_BUILDER_NONCE_HISTORY,
    MAX_BUILDER_RESULT_HISTORY,
};
pub use config::BuildConfig;
pub use descriptor::{
    ActionKind, ActionSchema, AuthorityId, BuildRebuildSupport, BuildRequirements,
    BuildSystemDescriptor, BuildSystemId, CampaignId, CandidateId, FeatureLabel, IsolationPolicy,
    LeaseId, NetworkPolicy, OutputName, PlatformLabel, RebuildVerifiability, ResourceHints, StepId,
    TargetSelector, VerificationMode, BUILD_DESCRIPTOR_SCHEMA_VERSION,
};
pub use error::{BuildError, BuildFailure};
pub use lease::{
    check_lease_supersedes, check_result_fencing, lease_validity, BuildLease, BuildLeaseIdentity,
    BuildLeaseStep, LeaseValidity, BUILD_LEASE_SCHEMA_VERSION,
};
pub use message::{
    BuildCancel, BuildClaim, BuildClaimStatus, BuildLeaseAck, BuildProgress, BuildProgressPhase,
    BuildStepResultAck, BUILD_MESSAGE_SCHEMA_VERSION, MAX_CANCEL_STEPS, MAX_CLAIM_LABELS,
};
pub use model::{
    ActionEnvelope, ArtifactRef, BuildAuthorityPolicy, BuildContentRef, BuildFallback, BuildGraph,
    BuildInput, BuildOutputEvidence, BuildOutputSpec, BuildPlanHash, BuildProvenance, BuildRequest,
    BuildRequestConstraints, BuildStep, BuildStepResult, BuildStepResultStatus, BuildUsage,
    CanonicalDigest, GraphDigest, OutputRef, SourcePin, VerificationRecord,
    BUILD_GRAPH_SCHEMA_VERSION,
};
pub use plan::{
    normalize_pool_selectors, BuildBatchingPolicy, BuildCandidate, BuildPlan, BuildPlanLimits,
    BuildTrustPolicy, DistributedBuildMode, BUILD_PLAN_SCHEMA_VERSION,
};
pub use scheduler::{
    batch_ready_steps, blocked_steps, cancel_campaign_state, dependency_state,
    evaluate_cached_outputs, expire_active_leases, lease_expiry_candidates, next_retry_attempt,
    ready_steps, requirement_group_key, retry_allowed, select_attempt_candidate, stable_seed,
    BuildBatch, CacheDecision, CachedOutputPresence, DependencyState,
};
pub use state::{
    BuildAttemptRecord, BuildAttemptStatus, BuildCampaignPhase, BuildCampaignState,
    BuildEventOutcome, BuildLeaseRecord, BuildLeaseRecordStatus, BuildResumeMetadata,
    BuildStateEvent, BuildStepState, BuildStepStatus, BUILD_CAMPAIGN_SCHEMA_VERSION,
};
pub use verify::{
    compare_rebuild_digests, digests_from_evidence, normalize_output_digests,
    require_verified_record, CanonicalOutputDigest,
};
