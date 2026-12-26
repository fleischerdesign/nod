//! Persisted, schema-versioned build campaign state and step state machine.
//!
//! Step transitions are atomic and monotonic with idempotent duplicate-event
//! handling. State carries the lease/assignment ledger (fencing tokens and
//! attempts), per-step outputs/evidence/verification, usage counters and
//! resume metadata. Timestamps are allowed in state but never enter plan or
//! graph hashes.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::{
    validate_open_metadata, AuthorityId, BuildSystemId, CampaignId, LeaseId, StepId,
};
use crate::build::error::{BuildError, BuildFailure};
use crate::build::lease::{BuildLeaseIdentity, LeaseValidity};
use crate::build::model::{
    BuildContentRef, BuildGraph, BuildOutputEvidence, BuildPlanHash, BuildProvenance,
    BuildStepResult, BuildStepResultStatus, BuildUsage, GraphDigest, SourcePin, VerificationRecord,
};
use crate::build::plan::BuildPlan;
use crate::build::verify::CanonicalOutputDigest;
use crate::identity::NodeId;
use crate::ports::artifact::GcRootLease;
use crate::time::Timestamp;

/// Supported persisted campaign schema version.
pub const BUILD_CAMPAIGN_SCHEMA_VERSION: u32 = 2;
/// Maximum lease/assignment history records retained in one campaign.
pub const MAX_CAMPAIGN_LEASE_RECORDS: usize = 100_000;
/// Maximum recorded attempts per step.
pub const MAX_STEP_ATTEMPTS: usize = 1024;
/// Maximum failure/error detail carried in campaign state.
pub const MAX_CAMPAIGN_FAILURE_CHARS: usize = 4096;

/// Campaign lifecycle phase.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildCampaignPhase {
    /// Plan created, no leases issued/building yet.
    #[default]
    Planned,
    /// Active scheduling/execution.
    Running,
    /// New leasing paused; running leases may drain.
    Paused,
    /// All required steps completed/verified.
    Completed,
    /// Campaign failed terminally.
    Failed,
    /// Campaign cancelled.
    Cancelled,
}

impl BuildCampaignPhase {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            BuildCampaignPhase::Planned => "planned",
            BuildCampaignPhase::Running => "running",
            BuildCampaignPhase::Paused => "paused",
            BuildCampaignPhase::Completed => "completed",
            BuildCampaignPhase::Failed => "failed",
            BuildCampaignPhase::Cancelled => "cancelled",
        }
    }

    /// Whether the campaign accepts new leases.
    pub fn accepts_new_leases(&self) -> bool {
        matches!(
            self,
            BuildCampaignPhase::Planned | BuildCampaignPhase::Running
        )
    }

    /// Whether the campaign is terminal.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            BuildCampaignPhase::Completed
                | BuildCampaignPhase::Failed
                | BuildCampaignPhase::Cancelled
        )
    }
}

/// Monotonic state of one step within a campaign.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildStepStatus {
    /// Waiting for upstream outputs/initial scheduling.
    Pending,
    /// Upstream outputs ready; eligible to lease.
    Ready,
    /// A lease was issued; builder has not started yet.
    Leased,
    /// Builder is executing the step.
    Running,
    /// Outputs were produced/exported and await verification.
    OutputAvailable,
    /// Outputs verified under the campaign verification mode.
    Verified,
    /// Verified output consumed by dependents/final distribution.
    Consumed,
    /// Step fully finished (consumed/distributed).
    Done,
    /// Step skipped because a verified cached output was present.
    SkippedCached,
    /// A failed/expired lease is awaiting a retry attempt.
    Retrying,
    /// Step is blocked by an upstream terminal failure/cancellation.
    Blocked,
    /// Step terminally failed (retries exhausted or non-retryable).
    Failed,
    /// Step cancelled.
    Cancelled,
}

impl BuildStepStatus {
    /// Canonical string form.
    pub fn as_str(&self) -> &'static str {
        match self {
            BuildStepStatus::Pending => "pending",
            BuildStepStatus::Ready => "ready",
            BuildStepStatus::Leased => "leased",
            BuildStepStatus::Running => "running",
            BuildStepStatus::OutputAvailable => "output_available",
            BuildStepStatus::Verified => "verified",
            BuildStepStatus::Consumed => "consumed",
            BuildStepStatus::Done => "done",
            BuildStepStatus::SkippedCached => "skipped_cached",
            BuildStepStatus::Retrying => "retrying",
            BuildStepStatus::Blocked => "blocked",
            BuildStepStatus::Failed => "failed",
            BuildStepStatus::Cancelled => "cancelled",
        }
    }

    /// Whether the step has verified/available outputs for dependents.
    pub fn outputs_ready(&self) -> bool {
        matches!(
            self,
            BuildStepStatus::Verified
                | BuildStepStatus::Consumed
                | BuildStepStatus::Done
                | BuildStepStatus::SkippedCached
        )
    }

    /// Whether the step is in a terminal state.
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            BuildStepStatus::Done
                | BuildStepStatus::SkippedCached
                | BuildStepStatus::Failed
                | BuildStepStatus::Cancelled
        )
    }

    /// Whether a lease/attempt is currently active.
    pub fn has_active_lease(&self) -> bool {
        matches!(
            self,
            BuildStepStatus::Leased | BuildStepStatus::Running | BuildStepStatus::OutputAvailable
        )
    }
}

/// Attempt status in the lease/assignment ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildAttemptStatus {
    /// Attempt/lease issued and running.
    Running,
    /// Attempt produced outputs successfully.
    Succeeded,
    /// Attempt failed with a typed failure.
    Failed,
    /// Attempt was cancelled.
    Cancelled,
    /// Attempt timed out.
    TimedOut,
    /// Attempt was rejected before execution.
    Rejected,
}

/// Lease ledger record status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildLeaseRecordStatus {
    /// Lease offered/issued.
    Issued,
    /// Builder acknowledged/queued the lease.
    Accepted,
    /// Lease finished successfully.
    Completed,
    /// Lease failed with a typed failure.
    Failed,
    /// Lease expired before completion.
    Expired,
    /// Lease was cancelled.
    Cancelled,
    /// Lease was rejected by the builder.
    Rejected,
}

impl BuildLeaseRecordStatus {
    /// Whether the lease is still active (can produce accepted results).
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            BuildLeaseRecordStatus::Issued | BuildLeaseRecordStatus::Accepted
        )
    }
}

/// One execution attempt for a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildAttemptRecord {
    /// Attempt number starting at 1.
    pub attempt: u32,
    /// Lease id for this attempt, when leased.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
    /// Fencing token for this attempt, when leased.
    #[serde(default)]
    pub fencing_token: Option<u64>,
    /// Assigned builder node, when leased.
    #[serde(default)]
    pub builder_node_id: Option<NodeId>,
    /// Attempt status.
    pub status: BuildAttemptStatus,
    /// Start time, when known.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Finish time, when known.
    #[serde(default)]
    pub finished_at: Option<Timestamp>,
    /// Typed failure for failed/timed-out/rejected attempts.
    #[serde(default)]
    pub failure: Option<BuildFailure>,
}

/// Lease/assignment ledger record with fencing tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeaseRecord {
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Step ids covered by the lease (batch order preserved).
    pub step_ids: Vec<StepId>,
    /// Coordinator node identity.
    pub coordinator_node_id: NodeId,
    /// Builder node identity.
    pub builder_node_id: NodeId,
    /// Authority identity.
    pub authority_id: AuthorityId,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Fencing token.
    pub fencing_token: u64,
    /// Ledger status.
    pub status: BuildLeaseRecordStatus,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
    /// Bounded detail/reason.
    #[serde(default)]
    pub detail: Option<String>,
}

impl BuildLeaseRecord {
    /// Whether this record covers `step_id`.
    pub fn covers(&self, step_id: &StepId) -> bool {
        self.step_ids.iter().any(|id| id == step_id)
    }

    /// Validates bounded fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.step_ids.is_empty() {
            return Err(BuildError::StateInconsistent(
                "lease ledger record must reference at least one step".into(),
            ));
        }
        if self.authority_epoch == 0 || self.authority_sequence == 0 || self.fencing_token == 0 {
            return Err(BuildError::StateInconsistent(
                "lease ledger epoch/sequence/fencing token must be greater than zero".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(BuildError::StateInconsistent(
                "lease ledger expires_at must be after issued_at".into(),
            ));
        }
        if let Some(detail) = &self.detail {
            validate_detail(detail)?;
        }
        Ok(())
    }
}

/// Phase of an independent rebuild verification record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RebuildVerifyPhase {
    /// First result accepted provisionally; awaiting an independent second
    /// builder attempt.
    AwaitingSecond,
    /// Independent second rebuild matched the first canonical digests.
    Matched,
    /// Independent second rebuild failed comparison/quarantine.
    Failed,
}

/// Persisted rebuild-verify comparison state for one step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RebuildVerifyRecord {
    /// Builder that produced the first accepted output.
    pub first_builder_node_id: NodeId,
    /// Attempt number of the first accepted output.
    pub first_attempt: u32,
    /// Lease id of the first accepted output, when leased.
    #[serde(default)]
    pub first_lease_id: Option<LeaseId>,
    /// Fencing token of the first accepted output, when leased.
    #[serde(default)]
    pub first_fencing_token: Option<u64>,
    /// First accepted output evidence.
    pub first_outputs: Vec<BuildOutputEvidence>,
    /// Canonical content/NAR digests verified for the first output.
    pub first_digests: Vec<CanonicalOutputDigest>,
    /// Independent second builder that confirmed the rebuild, when completed.
    #[serde(default)]
    pub second_builder_node_id: Option<NodeId>,
    /// Current phase.
    pub phase: RebuildVerifyPhase,
    /// Bounded detail (never secrets).
    #[serde(default)]
    pub detail: Option<String>,
}

impl RebuildVerifyRecord {
    /// Validates bounded fields and evidence/digests.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.first_attempt == 0 {
            return Err(BuildError::StateInconsistent(
                "rebuild-verify first_attempt must be greater than zero".into(),
            ));
        }
        if self.first_outputs.is_empty() || self.first_digests.is_empty() {
            return Err(BuildError::StateInconsistent(
                "rebuild-verify record requires first outputs and digests".into(),
            ));
        }
        let mut outputs = BTreeSet::new();
        for output in &self.first_outputs {
            output.validate()?;
            if !outputs.insert(output.output.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "rebuild-verify has duplicate first output `{}`",
                    output.output
                )));
            }
        }
        let mut digests = BTreeSet::new();
        for digest in &self.first_digests {
            if !digests.insert(digest.output.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "rebuild-verify has duplicate first digest for `{}`",
                    digest.output
                )));
            }
        }
        if let Some(detail) = &self.detail {
            validate_detail(detail)?;
        }
        Ok(())
    }
}

/// Per-step campaign state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStepState {
    /// Step identifier (must equal the map key).
    pub step_id: StepId,
    /// Current monotonic status.
    pub status: BuildStepStatus,
    /// Number of attempts issued so far.
    #[serde(default)]
    pub attempt: u32,
    /// Recorded attempts.
    #[serde(default)]
    pub attempts: Vec<BuildAttemptRecord>,
    /// Active lease identity/fencing tuple, when leased/running.
    #[serde(default)]
    pub active_lease: Option<BuildLeaseIdentity>,
    /// Verified/produced output evidence (one per output).
    #[serde(default)]
    pub outputs: Vec<BuildOutputEvidence>,
    /// Latest verification result.
    #[serde(default)]
    pub verification: Option<VerificationRecord>,
    /// Pending/complete independent rebuild-verification comparison state.
    #[serde(default)]
    pub rebuild_verify: Option<RebuildVerifyRecord>,
    /// Latest typed failure, when failed/retrying/blocked.
    #[serde(default)]
    pub failure: Option<BuildFailure>,
    /// Bounded skip/block detail.
    #[serde(default)]
    pub detail: Option<String>,
    /// Per-step usage counters.
    #[serde(default)]
    pub usage: BuildUsage,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

impl BuildStepState {
    /// Fresh pending step state.
    pub fn pending(step_id: StepId) -> Self {
        Self {
            step_id,
            status: BuildStepStatus::Pending,
            attempt: 0,
            attempts: Vec::new(),
            active_lease: None,
            outputs: Vec::new(),
            verification: None,
            rebuild_verify: None,
            failure: None,
            detail: None,
            usage: BuildUsage::default(),
            updated_at: None,
        }
    }

    /// Validates state fields, attempts and evidence.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.attempts.len() > MAX_STEP_ATTEMPTS {
            return Err(BuildError::StateInconsistent(format!(
                "step `{}` exceeds {MAX_STEP_ATTEMPTS} attempt records",
                self.step_id
            )));
        }
        let mut attempts = BTreeSet::new();
        for attempt in &self.attempts {
            if attempt.attempt == 0 || !attempts.insert(attempt.attempt) {
                return Err(BuildError::StateInconsistent(format!(
                    "step `{}` has duplicate/invalid attempt record",
                    self.step_id
                )));
            }
            if let Some(failure) = &attempt.failure {
                failure.validate()?;
            }
        }
        if let Some(lease) = &self.active_lease {
            if !self.status.has_active_lease() {
                return Err(BuildError::StateInconsistent(format!(
                    "step `{}` carries an active lease in status {}",
                    self.step_id,
                    self.status.as_str()
                )));
            }
            if lease.lease_id.as_str().is_empty() {
                return Err(BuildError::StateInconsistent(
                    "active lease identity has an empty lease id".into(),
                ));
            }
        } else if self.status.has_active_lease() {
            return Err(BuildError::StateInconsistent(format!(
                "step `{}` in status {} is missing active lease identity",
                self.step_id,
                self.status.as_str()
            )));
        }
        if let Some(failure) = &self.failure {
            failure.validate()?;
        }
        if let Some(detail) = &self.detail {
            validate_detail(detail)?;
        }
        let mut outputs = BTreeSet::new();
        for output in &self.outputs {
            output.validate()?;
            if !outputs.insert(output.output.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "step `{}` has duplicate output evidence `{}`",
                    self.step_id, output.output
                )));
            }
        }
        if let Some(verification) = &self.verification {
            verification.validate()?;
        }
        if let Some(rebuild) = &self.rebuild_verify {
            rebuild.validate()?;
            if !matches!(
                self.status,
                BuildStepStatus::Ready
                    | BuildStepStatus::Retrying
                    | BuildStepStatus::Leased
                    | BuildStepStatus::Running
                    | BuildStepStatus::OutputAvailable
                    | BuildStepStatus::Verified
                    | BuildStepStatus::Consumed
                    | BuildStepStatus::Done
                    | BuildStepStatus::Failed
                    | BuildStepStatus::Cancelled
            ) {
                return Err(BuildError::StateInconsistent(format!(
                    "step `{}` carries rebuild-verify state in status {}",
                    self.step_id,
                    self.status.as_str()
                )));
            }
        }
        Ok(())
    }
}

/// Resume metadata for crash/restart tracking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildResumeMetadata {
    /// Number of times the campaign was resumed.
    #[serde(default)]
    pub resume_count: u32,
    /// Highest fencing token issued so far.
    #[serde(default)]
    pub last_fencing_token: u64,
    /// Highest authority sequence issued so far.
    #[serde(default)]
    pub last_authority_sequence: u64,
}

/// Complete persisted build campaign state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCampaignState {
    /// State schema version (must be [`BUILD_CAMPAIGN_SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Plan hash bound to the campaign.
    pub plan_hash: BuildPlanHash,
    /// Graph digest bound to the campaign.
    pub graph_digest: GraphDigest,
    /// Pinned source identity.
    pub source: SourcePin,
    /// Adapter id.
    pub adapter_id: BuildSystemId,
    /// Adapter version label.
    pub adapter_version: String,
    /// Verification mode bound to the campaign plan.
    #[serde(default)]
    pub verification: crate::build::descriptor::VerificationMode,
    /// Authority identity.
    pub authority_id: AuthorityId,
    /// Current authority epoch.
    pub authority_epoch: u64,
    /// Current authority sequence.
    pub authority_sequence: u64,
    /// Campaign phase.
    pub phase: BuildCampaignPhase,
    /// Per-step state keyed by step id.
    pub steps: BTreeMap<StepId, BuildStepState>,
    /// Lease/assignment ledger.
    #[serde(default)]
    pub leases: Vec<BuildLeaseRecord>,
    /// Campaign usage counters.
    #[serde(default)]
    pub usage: BuildUsage,
    /// Terminal campaign failure, when failed.
    #[serde(default)]
    pub failure: Option<BuildFailure>,
    /// Campaign start time.
    #[serde(default)]
    pub started_at: Option<Timestamp>,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
    /// Resume metadata.
    #[serde(default)]
    pub resume: BuildResumeMetadata,
    /// Campaign GC-root leases acquired for inputs/outputs (released on
    /// completion, failure or cancellation).
    #[serde(default)]
    pub gc_root_leases: Vec<GcRootLease>,
}

/// Result of applying a state transition event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildEventOutcome {
    /// State changed.
    Applied,
    /// Event was an idempotent duplicate; state unchanged.
    Duplicate,
}

/// State transition event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub enum BuildStateEvent {
    /// Campaign started (Planned/Paused -> Running).
    CampaignStarted {
        /// Event time.
        at: Timestamp,
    },
    /// Campaign paused (Running -> Paused).
    CampaignPaused {
        /// Event time.
        at: Timestamp,
    },
    /// Campaign resumed (Paused -> Running).
    CampaignResumed {
        /// Event time.
        at: Timestamp,
    },
    /// Campaign completed (must have no non-terminal steps).
    CampaignCompleted {
        /// Event time.
        at: Timestamp,
    },
    /// Campaign terminally failed.
    CampaignFailed {
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Campaign cancelled; all non-terminal steps are cancelled.
    CampaignCancelled {
        /// Optional bounded reason.
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Step ready to lease.
    StepReady {
        /// Step identifier.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step blocked (for example upstream failure).
    StepBlocked {
        /// Step identifier.
        step_id: StepId,
        /// Optional detail.
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Lease issued for a step (Pending/Ready/Retrying/Blocked -> Leased).
    LeaseIssued {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Coordinator node id.
        coordinator_node_id: NodeId,
        /// Builder node id.
        builder_node_id: NodeId,
        /// Authority epoch.
        authority_epoch: u64,
        /// Authority sequence.
        authority_sequence: u64,
        /// Fencing token.
        fencing_token: u64,
        /// Lease expiry.
        expires_at: Timestamp,
        /// Event time.
        at: Timestamp,
    },
    /// Builder accepted/queued the lease.
    LeaseAccepted {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Builder rejected the lease before execution (admission/policy/offline).
    LeaseRejected {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Typed rejection failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Lease expired before completion (active step -> Retrying).
    LeaseExpired {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Lease cancelled (active step -> Retrying unless campaign cancelled).
    LeaseCancelled {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Optional detail.
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Builder started executing the step.
    StepRunning {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Event time.
        at: Timestamp,
    },
    /// Builder produced and exported outputs (idempotent duplicate results).
    StepOutputAvailable {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier.
        lease_id: LeaseId,
        /// Fencing token.
        fencing_token: u64,
        /// Output evidence.
        outputs: Vec<BuildOutputEvidence>,
        /// Usage reported by the attempt.
        usage: BuildUsage,
        /// Event time.
        at: Timestamp,
    },
    /// First rebuild-verifiable result accepted provisionally; the step is
    /// ready for an independent second-builder attempt.
    StepRebuildPending {
        /// Step identifier.
        step_id: StepId,
        /// First result builder node id.
        first_builder_node_id: NodeId,
        /// First result attempt number.
        first_attempt: u32,
        /// First result lease id, when leased.
        first_lease_id: Option<LeaseId>,
        /// First result fencing token, when leased.
        first_fencing_token: Option<u64>,
        /// First output evidence.
        outputs: Vec<BuildOutputEvidence>,
        /// Verified canonical content/NAR digests for the first outputs.
        digests: Vec<CanonicalOutputDigest>,
        /// Event time.
        at: Timestamp,
    },
    /// Both independent rebuild-verify attempts matched; outputs are verified.
    StepRebuildVerified {
        /// Step identifier.
        step_id: StepId,
        /// Canonical outputs retained from the first attempt.
        outputs: Vec<BuildOutputEvidence>,
        /// Independent second builder that matched the first output.
        second_builder_node_id: NodeId,
        /// Verification record (`rebuild-verify`, verified).
        verification: VerificationRecord,
        /// Event time.
        at: Timestamp,
    },
    /// Step outputs verified under the campaign mode.
    StepVerified {
        /// Step identifier.
        step_id: StepId,
        /// Verification record.
        verification: VerificationRecord,
        /// Event time.
        at: Timestamp,
    },
    /// Verified outputs consumed by dependents/final distribution.
    StepConsumed {
        /// Step identifier.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step fully done.
    StepDone {
        /// Step identifier.
        step_id: StepId,
        /// Event time.
        at: Timestamp,
    },
    /// Step skipped from a verified cached output.
    StepSkippedCached {
        /// Step identifier.
        step_id: StepId,
        /// Cached output evidence.
        outputs: Vec<BuildOutputEvidence>,
        /// Verification record.
        verification: VerificationRecord,
        /// Optional detail.
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
    /// Failed/expired attempt scheduled for retry.
    StepRetry {
        /// Step identifier.
        step_id: StepId,
        /// Lease identifier, when leased.
        lease_id: Option<LeaseId>,
        /// Fencing token, when leased.
        fencing_token: Option<u64>,
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Step terminally failed.
    StepFailed {
        /// Step identifier.
        step_id: StepId,
        /// Typed failure.
        failure: BuildFailure,
        /// Event time.
        at: Timestamp,
    },
    /// Step cancelled.
    StepCancelled {
        /// Step identifier.
        step_id: StepId,
        /// Optional detail.
        detail: Option<String>,
        /// Event time.
        at: Timestamp,
    },
}

impl BuildCampaignState {
    /// Creates campaign state from a validated plan/graph with all steps
    /// pending.
    pub fn from_plan(
        campaign_id: CampaignId,
        plan: &BuildPlan,
        graph: &BuildGraph,
        authority_epoch: u64,
        at: Timestamp,
    ) -> Result<Self, BuildError> {
        plan.verify_against_graph(graph)?;
        if authority_epoch == 0 {
            return Err(BuildError::StateInconsistent(
                "campaign authority_epoch must be greater than zero".into(),
            ));
        }
        let mut steps = BTreeMap::new();
        for step in &graph.steps {
            steps.insert(step.id.clone(), BuildStepState::pending(step.id.clone()));
        }
        let state = Self {
            schema_version: BUILD_CAMPAIGN_SCHEMA_VERSION,
            campaign_id,
            plan_hash: plan.plan_hash.clone(),
            graph_digest: graph.digest.clone(),
            source: plan.source.clone(),
            adapter_id: plan.adapter_id.clone(),
            adapter_version: plan.adapter_version.clone(),
            verification: plan.verification,
            authority_id: plan.authority.authority_id.clone(),
            authority_epoch,
            authority_sequence: 0,
            phase: BuildCampaignPhase::Planned,
            steps,
            leases: Vec::new(),
            usage: BuildUsage::default(),
            failure: None,
            started_at: None,
            updated_at: Some(at),
            resume: BuildResumeMetadata::default(),
            gc_root_leases: Vec::new(),
        };
        state.validate()?;
        Ok(state)
    }

    /// Validates schema, fields, step states, ledger consistency and bounds.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_CAMPAIGN_SCHEMA_VERSION {
            return Err(BuildError::StateInconsistent(format!(
                "unsupported build campaign schema version {}",
                self.schema_version
            )));
        }
        self.source.validate()?;
        if self.adapter_version.trim().is_empty()
            || self.adapter_version.len() > 128
            || self.adapter_version.chars().any(char::is_control)
        {
            return Err(BuildError::StateInconsistent(
                "campaign adapter_version is invalid".into(),
            ));
        }
        if self.authority_epoch == 0 {
            return Err(BuildError::StateInconsistent(
                "campaign authority_epoch must be greater than zero".into(),
            ));
        }
        if self.steps.is_empty() {
            return Err(BuildError::StateInconsistent(
                "campaign state has no steps".into(),
            ));
        }
        for (key, step) in &self.steps {
            if key != &step.step_id {
                return Err(BuildError::StateInconsistent(format!(
                    "campaign step map key `{key}` does not match step id `{}`",
                    step.step_id
                )));
            }
            step.validate()?;
        }
        if self.leases.len() > MAX_CAMPAIGN_LEASE_RECORDS {
            return Err(BuildError::StateInconsistent(format!(
                "campaign lease ledger exceeds {MAX_CAMPAIGN_LEASE_RECORDS} records"
            )));
        }
        let mut lease_ids = BTreeSet::new();
        let mut lease_by_id: BTreeMap<&str, &BuildLeaseRecord> = BTreeMap::new();
        for lease in &self.leases {
            lease.validate()?;
            if !lease_ids.insert(lease.lease_id.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "duplicate lease id `{}` in campaign ledger",
                    lease.lease_id
                )));
            }
            for step_id in &lease.step_ids {
                if !self.steps.contains_key(step_id) {
                    return Err(BuildError::StateInconsistent(format!(
                        "lease `{}` references unknown step `{step_id}`",
                        lease.lease_id
                    )));
                }
            }
            lease_by_id.insert(lease.lease_id.as_str(), lease);
        }
        for step in self.steps.values() {
            if let Some(active) = &step.active_lease {
                let Some(record) = lease_by_id.get(active.lease_id.as_str()) else {
                    return Err(BuildError::StateInconsistent(format!(
                        "step `{}` active lease `{}` is missing from ledger",
                        step.step_id, active.lease_id
                    )));
                };
                let completed_output_lease = step.status == BuildStepStatus::OutputAvailable
                    && record.status == BuildLeaseRecordStatus::Completed;
                if (!record.status.is_active() && !completed_output_lease)
                    || record.fencing_token != active.fencing_token
                    || record.authority_epoch != active.authority_epoch
                {
                    return Err(BuildError::StateInconsistent(format!(
                        "step `{}` active lease `{}` does not match an active ledger record",
                        step.step_id, active.lease_id
                    )));
                }
            }
        }
        if self.gc_root_leases.len() > 4096 {
            return Err(BuildError::StateInconsistent(
                "campaign state exceeds 4096 GC-root leases".into(),
            ));
        }
        for lease in &self.gc_root_leases {
            lease
                .validate()
                .map_err(|error| BuildError::StateInconsistent(error.to_string()))?;
        }
        if let Some(failure) = &self.failure {
            failure.validate()?;
        }
        if self.phase == BuildCampaignPhase::Failed && self.failure.is_none() {
            return Err(BuildError::StateInconsistent(
                "failed campaign must carry a failure".into(),
            ));
        }
        Ok(())
    }

    /// Verifies that a persisted campaign can resume against the supplied
    /// plan/graph (schema, plan hash, graph digest, source and adapter).
    pub fn verify_resume(&self, plan: &BuildPlan, graph: &BuildGraph) -> Result<(), BuildError> {
        self.validate()?;
        plan.verify_against_graph(graph)?;
        if self.plan_hash != plan.plan_hash {
            return Err(BuildError::ResumeMismatch(format!(
                "campaign plan hash {} does not match plan {}",
                self.plan_hash, plan.plan_hash
            )));
        }
        if self.graph_digest != graph.digest {
            return Err(BuildError::ResumeMismatch(
                "campaign graph digest does not match the supplied graph".into(),
            ));
        }
        if self.source != plan.source {
            return Err(BuildError::ResumeMismatch(
                "campaign source pin does not match the supplied plan".into(),
            ));
        }
        if self.adapter_id != plan.adapter_id || self.adapter_version != plan.adapter_version {
            return Err(BuildError::ResumeMismatch(
                "campaign adapter identity does not match the supplied plan".into(),
            ));
        }
        if self.verification != plan.verification {
            return Err(BuildError::ResumeMismatch(
                "campaign verification policy does not match the supplied plan".into(),
            ));
        }
        let graph_steps: BTreeSet<&str> = graph.steps.iter().map(|s| s.id.as_str()).collect();
        let state_steps: BTreeSet<&str> = self.steps.keys().map(StepId::as_str).collect();
        if graph_steps != state_steps {
            return Err(BuildError::StateInconsistent(
                "campaign state step set does not match the graph".into(),
            ));
        }
        Ok(())
    }

    /// Marks the campaign resumed, validates binding and increments metadata.
    pub fn resume(
        &mut self,
        plan: &BuildPlan,
        graph: &BuildGraph,
        at: Timestamp,
    ) -> Result<(), BuildError> {
        self.verify_resume(plan, graph)?;
        if self.phase.is_terminal() {
            return Err(BuildError::ResumeMismatch(
                "cannot resume a terminal campaign".into(),
            ));
        }
        self.resume.resume_count = self.resume.resume_count.saturating_add(1);
        if self.phase == BuildCampaignPhase::Paused {
            self.phase = BuildCampaignPhase::Running;
        }
        self.updated_at = Some(at);
        Ok(())
    }

    /// Applies one state transition event atomically with idempotent duplicate
    /// handling.
    pub fn apply_event(&mut self, event: BuildStateEvent) -> Result<BuildEventOutcome, BuildError> {
        match event {
            BuildStateEvent::CampaignStarted { at } => {
                if self.phase == BuildCampaignPhase::Running {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if !matches!(
                    self.phase,
                    BuildCampaignPhase::Planned | BuildCampaignPhase::Paused
                ) {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot start campaign from phase {}",
                        self.phase.as_str()
                    )));
                }
                self.phase = BuildCampaignPhase::Running;
                if self.started_at.is_none() {
                    self.started_at = Some(at);
                }
                self.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::CampaignPaused { at } => {
                if self.phase == BuildCampaignPhase::Paused {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if self.phase != BuildCampaignPhase::Running {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot pause campaign from phase {}",
                        self.phase.as_str()
                    )));
                }
                self.phase = BuildCampaignPhase::Paused;
                self.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::CampaignResumed { at } => {
                if self.phase == BuildCampaignPhase::Paused {
                    self.phase = BuildCampaignPhase::Running;
                    self.updated_at = Some(at);
                    return Ok(BuildEventOutcome::Applied);
                }
                if self.phase == BuildCampaignPhase::Running {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                Err(BuildError::StateInconsistent(format!(
                    "cannot resume campaign from phase {}",
                    self.phase.as_str()
                )))
            }
            BuildStateEvent::CampaignCompleted { at } => {
                if self.phase == BuildCampaignPhase::Completed {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if self.phase.is_terminal() {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot complete campaign from phase {}",
                        self.phase.as_str()
                    )));
                }
                if self
                    .steps
                    .values()
                    .any(|step| !step.status.is_terminal() && step.status != BuildStepStatus::Done)
                {
                    return Err(BuildError::StateInconsistent(
                        "cannot complete campaign while steps are non-terminal".into(),
                    ));
                }
                if self.steps.values().any(|step| {
                    matches!(
                        step.status,
                        BuildStepStatus::Failed | BuildStepStatus::Cancelled
                    )
                }) {
                    return Err(BuildError::StateInconsistent(
                        "cannot complete campaign with failed/cancelled steps".into(),
                    ));
                }
                self.phase = BuildCampaignPhase::Completed;
                self.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::CampaignFailed { failure, at } => {
                failure.validate()?;
                if self.phase == BuildCampaignPhase::Failed {
                    if self.failure.as_ref() == Some(&failure) {
                        return Ok(BuildEventOutcome::Duplicate);
                    }
                    return Err(BuildError::StateInconsistent(
                        "campaign already failed with a different failure".into(),
                    ));
                }
                if self.phase.is_terminal() {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot fail campaign from phase {}",
                        self.phase.as_str()
                    )));
                }
                self.phase = BuildCampaignPhase::Failed;
                self.failure = Some(failure);
                self.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::CampaignCancelled { detail, at } => {
                if let Some(detail) = &detail {
                    validate_detail(detail)?;
                }
                if self.phase == BuildCampaignPhase::Cancelled {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if self.phase == BuildCampaignPhase::Completed {
                    return Err(BuildError::StateInconsistent(
                        "cannot cancel a completed campaign".into(),
                    ));
                }
                self.phase = BuildCampaignPhase::Cancelled;
                let mut failure = BuildFailure::from_error(&BuildError::Cancelled(
                    detail
                        .clone()
                        .unwrap_or_else(|| "campaign cancelled".into()),
                ));
                if detail.is_some() {
                    failure.detail = detail.clone().unwrap_or_default();
                }
                for step in self.steps.values_mut() {
                    if !step.status.is_terminal() {
                        step.status = BuildStepStatus::Cancelled;
                        step.active_lease = None;
                        step.failure = Some(failure.clone());
                        step.updated_at = Some(at);
                    }
                }
                for lease in &mut self.leases {
                    if lease.status.is_active() {
                        lease.status = BuildLeaseRecordStatus::Cancelled;
                        lease.updated_at = Some(at);
                    }
                }
                self.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            event => {
                let at = event_at(&event)?;
                self.apply_step_event(event, at)
            }
        }
    }

    fn apply_step_event(
        &mut self,
        event: BuildStateEvent,
        at: Timestamp,
    ) -> Result<BuildEventOutcome, BuildError> {
        match event {
            BuildStateEvent::StepReady { step_id, .. } => {
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Ready => Ok(BuildEventOutcome::Duplicate),
                    BuildStepStatus::Pending
                    | BuildStepStatus::Retrying
                    | BuildStepStatus::Blocked => {
                        step.status = BuildStepStatus::Ready;
                        step.detail = None;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot mark step `{step_id}` ready from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepBlocked {
                step_id, detail, ..
            } => {
                if let Some(detail) = &detail {
                    validate_detail(detail)?;
                }
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Blocked => Ok(BuildEventOutcome::Duplicate),
                    BuildStepStatus::Pending
                    | BuildStepStatus::Ready
                    | BuildStepStatus::Retrying => {
                        step.status = BuildStepStatus::Blocked;
                        step.detail = detail;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot block step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::LeaseIssued {
                step_id,
                lease_id,
                coordinator_node_id,
                builder_node_id,
                authority_epoch,
                authority_sequence,
                fencing_token,
                expires_at,
                ..
            } => self.lease_issued(
                step_id,
                lease_id,
                coordinator_node_id,
                builder_node_id,
                authority_epoch,
                authority_sequence,
                fencing_token,
                expires_at,
                at,
            ),
            BuildStateEvent::LeaseAccepted {
                step_id,
                lease_id,
                fencing_token,
                ..
            } => {
                let record = self.lease_record_mut(&lease_id)?.ok_or_else(|| {
                    BuildError::LeaseConflict(format!("unknown lease `{lease_id}`"))
                })?;
                if record.fencing_token != fencing_token {
                    return Err(BuildError::StaleFencing(format!(
                        "lease `{lease_id}` accepted with stale fencing token {fencing_token}"
                    )));
                }
                if !record.covers(&step_id) {
                    return Err(BuildError::LeaseConflict(format!(
                        "lease `{lease_id}` does not cover step `{step_id}`"
                    )));
                }
                match record.status {
                    BuildLeaseRecordStatus::Accepted => Ok(BuildEventOutcome::Duplicate),
                    BuildLeaseRecordStatus::Issued => {
                        record.status = BuildLeaseRecordStatus::Accepted;
                        record.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::LeaseConflict(format!(
                        "lease `{lease_id}` cannot be accepted from status {other:?}"
                    ))),
                }
            }
            BuildStateEvent::LeaseRejected {
                step_id,
                lease_id,
                fencing_token,
                failure,
                ..
            } => {
                failure.validate()?;
                let record = self.lease_record(&lease_id).cloned().ok_or_else(|| {
                    BuildError::LeaseConflict(format!("unknown lease `{lease_id}`"))
                })?;
                if record.fencing_token != fencing_token {
                    return Err(BuildError::StaleFencing(format!(
                        "lease `{lease_id}` rejected with stale fencing token"
                    )));
                }
                if !record.covers(&step_id) {
                    return Err(BuildError::LeaseConflict(format!(
                        "lease `{lease_id}` does not cover step `{step_id}`"
                    )));
                }
                if record.status == BuildLeaseRecordStatus::Rejected {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if !record.status.is_active() {
                    return Err(BuildError::LeaseConflict(format!(
                        "lease `{lease_id}` is not active"
                    )));
                }
                let step = self.step_mut(&step_id)?;
                if !step.active_lease.as_ref().is_some_and(|active| {
                    active.lease_id == lease_id && active.fencing_token == fencing_token
                }) {
                    return Err(BuildError::StaleFencing(format!(
                        "lease rejection for step `{step_id}` does not match active lease"
                    )));
                }
                if let Some(record) = self.lease_record_mut(&lease_id)? {
                    record.status = BuildLeaseRecordStatus::Rejected;
                    record.detail = Some(failure.detail.clone());
                    record.updated_at = Some(at);
                }
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::Retrying;
                step.active_lease = None;
                step.failure = Some(failure.clone());
                step.updated_at = Some(at);
                if let Some(attempt) = step.attempts.last_mut() {
                    attempt.status = BuildAttemptStatus::Rejected;
                    attempt.failure = Some(failure);
                    attempt.finished_at = Some(at);
                }
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::LeaseExpired {
                step_id,
                lease_id,
                fencing_token,
                ..
            } => self.lease_lost(
                &step_id,
                &lease_id,
                fencing_token,
                at,
                BuildLeaseRecordStatus::Expired,
                BuildError::LeaseExpired("lease expired".into()),
                None,
            ),
            BuildStateEvent::LeaseCancelled {
                step_id,
                lease_id,
                fencing_token,
                detail,
                ..
            } => {
                if let Some(detail) = &detail {
                    validate_detail(detail)?;
                }
                self.lease_lost(
                    &step_id,
                    &lease_id,
                    fencing_token,
                    at,
                    BuildLeaseRecordStatus::Cancelled,
                    BuildError::Cancelled("lease cancelled".into()),
                    detail,
                )
            }
            BuildStateEvent::StepRunning {
                step_id,
                lease_id,
                fencing_token,
                ..
            } => {
                let (status, active) = {
                    let step = self.steps.get(&step_id).ok_or_else(|| {
                        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
                    })?;
                    (step.status, step.active_lease.clone())
                };
                if status == BuildStepStatus::Running {
                    if active.is_some_and(|lease| {
                        lease.lease_id == lease_id && lease.fencing_token == fencing_token
                    }) {
                        return Ok(BuildEventOutcome::Duplicate);
                    }
                    return Err(BuildError::StaleFencing(format!(
                        "step `{step_id}` already running under another lease"
                    )));
                }
                if status != BuildStepStatus::Leased {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot mark step `{step_id}` running from status {}",
                        status.as_str()
                    )));
                }
                let active = active.ok_or_else(|| {
                    BuildError::StateInconsistent(format!(
                        "step `{step_id}` has no active lease to run"
                    ))
                })?;
                if active.lease_id != lease_id || active.fencing_token != fencing_token {
                    return Err(BuildError::StaleFencing(format!(
                        "step `{step_id}` running event does not match active lease `{}`",
                        active.lease_id
                    )));
                }
                self.check_active_lease_record(&lease_id, fencing_token)?;
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::Running;
                step.updated_at = Some(at);
                if let Some(attempt) = step.attempts.last_mut() {
                    attempt.started_at = Some(at);
                }
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::StepOutputAvailable {
                step_id,
                lease_id,
                fencing_token,
                mut outputs,
                usage,
                ..
            } => {
                for output in &mut outputs {
                    output.normalize();
                    output.validate()?;
                }
                outputs.sort_by(|left, right| left.output.cmp(&right.output));
                let (status, active, existing_outputs) = {
                    let step = self.steps.get(&step_id).ok_or_else(|| {
                        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
                    })?;
                    (step.status, step.active_lease.clone(), step.outputs.clone())
                };
                if matches!(
                    status,
                    BuildStepStatus::OutputAvailable
                        | BuildStepStatus::Verified
                        | BuildStepStatus::Consumed
                        | BuildStepStatus::Done
                ) {
                    let completed_lease_matches =
                        self.lease_record(&lease_id).is_some_and(|record| {
                            record.fencing_token == fencing_token
                                && record.status == BuildLeaseRecordStatus::Completed
                        });
                    let same_lease = active.as_ref().is_some_and(|lease| {
                        lease.lease_id == lease_id && lease.fencing_token == fencing_token
                    }) || completed_lease_matches;
                    if same_lease && existing_outputs == outputs {
                        return Ok(BuildEventOutcome::Duplicate);
                    }
                    if self
                        .lease_record(&lease_id)
                        .is_some_and(|record| record.fencing_token != fencing_token)
                    {
                        return Err(BuildError::StaleFencing(format!(
                            "output result for step `{step_id}` carries stale fencing token"
                        )));
                    }
                    return Err(BuildError::OutputConflict(format!(
                        "step `{step_id}` already has conflicting output evidence"
                    )));
                }
                if status != BuildStepStatus::Running && status != BuildStepStatus::Leased {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot record outputs for step `{step_id}` from status {}",
                        status.as_str()
                    )));
                }
                let active = active.ok_or_else(|| {
                    BuildError::StateInconsistent(format!(
                        "step `{step_id}` has no active lease for outputs"
                    ))
                })?;
                if active.lease_id != lease_id || active.fencing_token != fencing_token {
                    return Err(BuildError::StaleFencing(format!(
                        "output result for step `{step_id}` does not match active lease"
                    )));
                }
                self.check_active_lease_record(&lease_id, fencing_token)?;
                let covered_steps = self
                    .lease_record(&lease_id)
                    .map(|record| record.step_ids.clone())
                    .unwrap_or_default();
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::OutputAvailable;
                step.outputs = outputs;
                step.usage.add(&usage);
                step.updated_at = Some(at);
                if let Some(attempt) = step.attempts.last_mut() {
                    attempt.status = BuildAttemptStatus::Succeeded;
                    attempt.finished_at = Some(at);
                }
                let all_recorded = covered_steps.iter().all(|covered| {
                    self.steps.get(covered).is_some_and(|step| {
                        matches!(
                            step.status,
                            BuildStepStatus::OutputAvailable
                                | BuildStepStatus::Verified
                                | BuildStepStatus::Consumed
                                | BuildStepStatus::Done
                                | BuildStepStatus::SkippedCached
                        )
                    })
                });
                if all_recorded {
                    if let Some(record) = self.lease_record_mut(&lease_id)? {
                        record.status = BuildLeaseRecordStatus::Completed;
                        record.updated_at = Some(at);
                    }
                }
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::StepRebuildPending {
                step_id,
                first_builder_node_id,
                first_attempt,
                first_lease_id,
                first_fencing_token,
                mut outputs,
                mut digests,
                ..
            } => {
                for output in &mut outputs {
                    output.normalize();
                    output.validate()?;
                }
                outputs.sort_by(|left, right| left.output.cmp(&right.output));
                digests.sort_by(|left, right| left.output.cmp(&right.output));
                if outputs.is_empty() || digests.is_empty() {
                    return Err(BuildError::StateInconsistent(
                        "rebuild-verify pending event requires outputs and digests".into(),
                    ));
                }
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Ready
                    | BuildStepStatus::Retrying
                    | BuildStepStatus::Leased
                    | BuildStepStatus::Running => {
                        if let Some(existing) = &step.rebuild_verify {
                            if existing.first_builder_node_id == first_builder_node_id
                                && existing.first_attempt == first_attempt
                                && existing.first_outputs == outputs
                                && existing.first_digests == digests
                            {
                                return Ok(BuildEventOutcome::Duplicate);
                            }
                            return Err(BuildError::StateInconsistent(format!(
                                "step `{step_id}` already has a different rebuild-verify record"
                            )));
                        }
                        let record = RebuildVerifyRecord {
                            first_builder_node_id,
                            first_attempt,
                            first_lease_id,
                            first_fencing_token,
                            first_outputs: outputs,
                            first_digests: digests,
                            second_builder_node_id: None,
                            phase: RebuildVerifyPhase::AwaitingSecond,
                            detail: Some(
                                "first result accepted; awaiting independent second rebuild".into(),
                            ),
                        };
                        record.validate()?;
                        step.rebuild_verify = Some(record);
                        step.outputs.clear();
                        step.status = BuildStepStatus::Ready;
                        step.active_lease = None;
                        step.detail =
                            Some("rebuild-verify: awaiting independent second builder".into());
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    BuildStepStatus::OutputAvailable => {
                        if let Some(existing) = &step.rebuild_verify {
                            if existing.first_builder_node_id == first_builder_node_id
                                && existing.first_attempt == first_attempt
                                && existing.first_outputs == outputs
                                && existing.first_digests == digests
                            {
                                return Ok(BuildEventOutcome::Duplicate);
                            }
                            return Err(BuildError::StateInconsistent(format!(
                                "step `{step_id}` already has a different rebuild-verify record"
                            )));
                        }
                        let record = RebuildVerifyRecord {
                            first_builder_node_id,
                            first_attempt,
                            first_lease_id,
                            first_fencing_token,
                            first_outputs: outputs,
                            first_digests: digests,
                            second_builder_node_id: None,
                            phase: RebuildVerifyPhase::AwaitingSecond,
                            detail: Some(
                                "first result accepted; awaiting independent second rebuild".into(),
                            ),
                        };
                        record.validate()?;
                        step.rebuild_verify = Some(record);
                        step.outputs.clear();
                        step.status = BuildStepStatus::Ready;
                        step.active_lease = None;
                        step.detail =
                            Some("rebuild-verify: awaiting independent second builder".into());
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot record rebuild-pending step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepRebuildVerified {
                step_id,
                mut outputs,
                second_builder_node_id,
                verification,
                ..
            } => {
                verification.validate()?;
                if !verification.verified
                    || verification.mode
                        != crate::build::descriptor::VerificationMode::RebuildVerify
                {
                    return Err(BuildError::VerificationFailed(
                        "rebuild-verify success requires a verified rebuild-verify record".into(),
                    ));
                }
                for output in &mut outputs {
                    output.normalize();
                    output.validate()?;
                }
                outputs.sort_by(|left, right| left.output.cmp(&right.output));
                let step = self.step_mut(&step_id)?;
                let record = step.rebuild_verify.as_ref().ok_or_else(|| {
                    BuildError::StateInconsistent(format!(
                        "step `{step_id}` has no rebuild-verify record to complete"
                    ))
                })?;
                match step.status {
                    BuildStepStatus::Verified
                    | BuildStepStatus::Consumed
                    | BuildStepStatus::Done => {
                        if step.outputs == outputs
                            && step.verification.as_ref() == Some(&verification)
                        {
                            Ok(BuildEventOutcome::Duplicate)
                        } else {
                            Err(BuildError::StateInconsistent(format!(
                                "step `{step_id}` already verified with different rebuild outputs"
                            )))
                        }
                    }
                    BuildStepStatus::OutputAvailable => {
                        if second_builder_node_id == record.first_builder_node_id {
                            return Err(BuildError::VerificationFailed(
                                "rebuild-verify second builder must differ from the first".into(),
                            ));
                        }
                        let mut record = record.clone();
                        record.phase = RebuildVerifyPhase::Matched;
                        record.second_builder_node_id = Some(second_builder_node_id);
                        record.detail = None;
                        step.rebuild_verify = Some(record);
                        step.outputs = outputs;
                        step.verification = Some(verification);
                        step.status = BuildStepStatus::Verified;
                        step.active_lease = None;
                        step.detail = None;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot verify rebuild step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepVerified {
                step_id,
                verification,
                ..
            } => {
                verification.validate()?;
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Verified
                    | BuildStepStatus::Consumed
                    | BuildStepStatus::Done => {
                        if step.verification.as_ref() == Some(&verification) {
                            Ok(BuildEventOutcome::Duplicate)
                        } else {
                            Err(BuildError::StateInconsistent(format!(
                                "step `{step_id}` already verified with a different record"
                            )))
                        }
                    }
                    BuildStepStatus::OutputAvailable => {
                        if !verification.verified {
                            return Err(BuildError::VerificationFailed(
                                verification
                                    .detail
                                    .clone()
                                    .unwrap_or_else(|| "verification failed".into()),
                            ));
                        }
                        step.status = BuildStepStatus::Verified;
                        step.verification = Some(verification);
                        step.active_lease = None;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot verify step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepConsumed { step_id, .. } => {
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Consumed | BuildStepStatus::Done => {
                        Ok(BuildEventOutcome::Duplicate)
                    }
                    BuildStepStatus::Verified => {
                        step.status = BuildStepStatus::Consumed;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot consume step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepDone { step_id, .. } => {
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::Done => Ok(BuildEventOutcome::Duplicate),
                    BuildStepStatus::Verified | BuildStepStatus::Consumed => {
                        step.status = BuildStepStatus::Done;
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot complete step `{step_id}` from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepSkippedCached {
                step_id,
                mut outputs,
                verification,
                detail,
                ..
            } => {
                verification.validate()?;
                if let Some(detail) = &detail {
                    validate_detail(detail)?;
                }
                for output in &mut outputs {
                    output.normalize();
                    output.validate()?;
                }
                outputs.sort_by(|left, right| left.output.cmp(&right.output));
                let step = self.step_mut(&step_id)?;
                match step.status {
                    BuildStepStatus::SkippedCached => {
                        if step.outputs == outputs {
                            Ok(BuildEventOutcome::Duplicate)
                        } else {
                            Err(BuildError::OutputConflict(format!(
                                "step `{step_id}` cached outputs differ from recorded outputs"
                            )))
                        }
                    }
                    BuildStepStatus::Pending
                    | BuildStepStatus::Ready
                    | BuildStepStatus::Retrying
                    | BuildStepStatus::Blocked => {
                        if !verification.verified {
                            return Err(BuildError::VerificationFailed(
                                "cached output verification failed".into(),
                            ));
                        }
                        step.status = BuildStepStatus::SkippedCached;
                        step.outputs = outputs;
                        step.verification = Some(verification);
                        step.detail = detail;
                        step.usage.cache_hits = step.usage.cache_hits.saturating_add(1);
                        step.updated_at = Some(at);
                        Ok(BuildEventOutcome::Applied)
                    }
                    other => Err(BuildError::StateInconsistent(format!(
                        "cannot mark step `{step_id}` cached from status {}",
                        other.as_str()
                    ))),
                }
            }
            BuildStateEvent::StepRetry {
                step_id,
                lease_id,
                fencing_token,
                failure,
                ..
            } => {
                failure.validate()?;
                let (status, existing_failure, active) = {
                    let step = self.steps.get(&step_id).ok_or_else(|| {
                        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
                    })?;
                    (step.status, step.failure.clone(), step.active_lease.clone())
                };
                if status == BuildStepStatus::Retrying {
                    if existing_failure.as_ref() == Some(&failure) {
                        return Ok(BuildEventOutcome::Duplicate);
                    }
                    return Err(BuildError::StateInconsistent(format!(
                        "step `{step_id}` already retrying with a different failure"
                    )));
                }
                if !matches!(
                    status,
                    BuildStepStatus::Leased
                        | BuildStepStatus::Running
                        | BuildStepStatus::OutputAvailable
                        | BuildStepStatus::Ready
                ) {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot retry step `{step_id}` from status {}",
                        status.as_str()
                    )));
                }
                if let Some(active) = &active {
                    if let Some(lease_id) = &lease_id {
                        if &active.lease_id != lease_id {
                            return Err(BuildError::StaleFencing(format!(
                                "retry for step `{step_id}` references another active lease"
                            )));
                        }
                    }
                    if let Some(token) = fencing_token {
                        if active.fencing_token != token {
                            return Err(BuildError::StaleFencing(format!(
                                "retry for step `{step_id}` carries stale fencing token"
                            )));
                        }
                    }
                }
                if let Some(lease_id) = &lease_id {
                    if let Some(record) = self.lease_record_mut(lease_id)? {
                        if record.status.is_active() {
                            record.status = BuildLeaseRecordStatus::Failed;
                            record.detail = Some(failure.detail.clone());
                            record.updated_at = Some(at);
                        }
                    }
                }
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::Retrying;
                step.active_lease = None;
                step.failure = Some(failure.clone());
                step.updated_at = Some(at);
                if let Some(attempt) = step.attempts.last_mut() {
                    attempt.status = match failure.code.as_str() {
                        "build.cancelled" => BuildAttemptStatus::Cancelled,
                        "build.timeout" => BuildAttemptStatus::TimedOut,
                        _ => BuildAttemptStatus::Failed,
                    };
                    attempt.failure = Some(failure);
                    attempt.finished_at = Some(at);
                }
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::StepFailed {
                step_id, failure, ..
            } => {
                failure.validate()?;
                let (status, existing_failure, active) = {
                    let step = self.steps.get(&step_id).ok_or_else(|| {
                        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
                    })?;
                    (step.status, step.failure.clone(), step.active_lease.clone())
                };
                if status == BuildStepStatus::Failed {
                    if existing_failure.as_ref() == Some(&failure) {
                        return Ok(BuildEventOutcome::Duplicate);
                    }
                    return Err(BuildError::StateInconsistent(format!(
                        "step `{step_id}` already failed with a different failure"
                    )));
                }
                if status.is_terminal() {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot fail step `{step_id}` from terminal status {}",
                        status.as_str()
                    )));
                }
                if let Some(active) = &active {
                    let lease_id = active.lease_id.clone();
                    if let Some(record) = self.lease_record_mut(&lease_id)? {
                        if record.status.is_active() {
                            record.status = BuildLeaseRecordStatus::Failed;
                            record.detail = Some(failure.detail.clone());
                            record.updated_at = Some(at);
                        }
                    }
                }
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::Failed;
                step.active_lease = None;
                step.failure = Some(failure.clone());
                step.updated_at = Some(at);
                if let Some(attempt) = step.attempts.last_mut() {
                    attempt.status = BuildAttemptStatus::Failed;
                    attempt.failure = Some(failure);
                    attempt.finished_at = Some(at);
                }
                Ok(BuildEventOutcome::Applied)
            }
            BuildStateEvent::StepCancelled {
                step_id, detail, ..
            } => {
                if let Some(detail) = &detail {
                    validate_detail(detail)?;
                }
                let (status, active) = {
                    let step = self.steps.get(&step_id).ok_or_else(|| {
                        BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
                    })?;
                    (step.status, step.active_lease.clone())
                };
                if status == BuildStepStatus::Cancelled {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                if matches!(status, BuildStepStatus::Done | BuildStepStatus::Failed) {
                    return Err(BuildError::StateInconsistent(format!(
                        "cannot cancel step `{step_id}` from terminal status {}",
                        status.as_str()
                    )));
                }
                if let Some(active) = &active {
                    let lease_id = active.lease_id.clone();
                    if let Some(record) = self.lease_record_mut(&lease_id)? {
                        if record.status.is_active() {
                            record.status = BuildLeaseRecordStatus::Cancelled;
                            record.updated_at = Some(at);
                        }
                    }
                }
                let failure = BuildFailure::from_error(&BuildError::Cancelled(
                    detail.clone().unwrap_or_else(|| "step cancelled".into()),
                ));
                let step = self.step_mut(&step_id)?;
                step.status = BuildStepStatus::Cancelled;
                step.active_lease = None;
                step.detail = detail;
                step.failure = Some(failure);
                step.updated_at = Some(at);
                Ok(BuildEventOutcome::Applied)
            }
            _ => Err(BuildError::StateInconsistent(
                "campaign event routed to step transition".into(),
            )),
        }
    }

    /// Records one lease covering a batch of steps atomically.
    #[allow(clippy::too_many_arguments)]
    pub fn issue_lease_batch(
        &mut self,
        lease_id: LeaseId,
        step_ids: Vec<StepId>,
        coordinator_node_id: NodeId,
        builder_node_id: NodeId,
        authority_epoch: u64,
        authority_sequence: u64,
        fencing_token: u64,
        expires_at: Timestamp,
        at: Timestamp,
    ) -> Result<BuildEventOutcome, BuildError> {
        if step_ids.is_empty() {
            return Err(BuildError::LeaseConflict(
                "lease batch must reference at least one step".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for step in &step_ids {
            if !seen.insert(step.as_str()) {
                return Err(BuildError::LeaseConflict(format!(
                    "lease batch references duplicate step `{step}`"
                )));
            }
        }
        if authority_epoch < self.authority_epoch {
            return Err(BuildError::AuthorityLost(format!(
                "lease `{lease_id}` has stale authority epoch {authority_epoch}"
            )));
        }
        if self.phase.is_terminal() || !self.phase.accepts_new_leases() {
            return Err(BuildError::StateInconsistent(format!(
                "cannot issue lease in campaign phase {}",
                self.phase.as_str()
            )));
        }
        if authority_epoch == self.authority_epoch
            && (authority_sequence <= self.authority_sequence
                || fencing_token <= self.resume.last_fencing_token)
        {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` does not advance sequence/fencing token"
            )));
        }
        if let Some(existing) = self
            .leases
            .iter()
            .find(|record| record.lease_id == lease_id)
        {
            let same = existing.fencing_token == fencing_token
                && existing.authority_epoch == authority_epoch
                && existing.authority_sequence == authority_sequence
                && existing.step_ids.len() == step_ids.len()
                && step_ids.iter().all(|id| existing.step_ids.contains(id));
            return if same {
                Ok(BuildEventOutcome::Duplicate)
            } else {
                Err(BuildError::LeaseConflict(format!(
                    "lease id `{lease_id}` already exists with different fields"
                )))
            };
        }
        if self.leases.len() >= MAX_CAMPAIGN_LEASE_RECORDS {
            return Err(BuildError::StateInconsistent(
                "campaign lease ledger is full".into(),
            ));
        }
        if expires_at <= at {
            return Err(BuildError::LeaseConflict(
                "lease expires_at must be after issue time".into(),
            ));
        }
        let mut attempts = Vec::with_capacity(step_ids.len());
        for step_id in &step_ids {
            let step = self.steps.get(step_id).ok_or_else(|| {
                BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
            })?;
            if step.status.has_active_lease() {
                return Err(BuildError::LeaseConflict(format!(
                    "step `{step_id}` already has an active lease"
                )));
            }
            if !matches!(
                step.status,
                BuildStepStatus::Pending
                    | BuildStepStatus::Ready
                    | BuildStepStatus::Retrying
                    | BuildStepStatus::Blocked
            ) {
                return Err(BuildError::StateInconsistent(format!(
                    "cannot lease step `{step_id}` from status {}",
                    step.status.as_str()
                )));
            }
            attempts.push(step.attempt.saturating_add(1));
        }
        if authority_epoch > self.authority_epoch {
            self.authority_epoch = authority_epoch;
            self.authority_sequence = 0;
            self.resume.last_authority_sequence = 0;
        }
        self.authority_sequence = authority_sequence;
        self.resume.last_fencing_token = fencing_token;
        self.resume.last_authority_sequence = authority_sequence;
        self.leases.push(BuildLeaseRecord {
            lease_id: lease_id.clone(),
            step_ids: step_ids.clone(),
            coordinator_node_id,
            builder_node_id,
            authority_id: self.authority_id.clone(),
            authority_epoch,
            authority_sequence,
            fencing_token,
            status: BuildLeaseRecordStatus::Issued,
            issued_at: at,
            expires_at,
            updated_at: Some(at),
            detail: None,
        });
        self.updated_at = Some(at);
        for (index, step_id) in step_ids.into_iter().enumerate() {
            let identity = BuildLeaseIdentity {
                lease_id: lease_id.clone(),
                authority_id: self.authority_id.clone(),
                authority_epoch,
                authority_sequence,
                fencing_token,
                builder_node_id,
            };
            let attempt_number = attempts[index];
            let step = self.step_mut(&step_id)?;
            step.attempt = attempt_number;
            step.status = BuildStepStatus::Leased;
            step.active_lease = Some(identity);
            step.detail = None;
            step.updated_at = Some(at);
            step.attempts.push(BuildAttemptRecord {
                attempt: attempt_number,
                lease_id: Some(lease_id.clone()),
                fencing_token: Some(fencing_token),
                builder_node_id: Some(builder_node_id),
                status: BuildAttemptStatus::Running,
                started_at: None,
                finished_at: None,
                failure: None,
            });
        }
        Ok(BuildEventOutcome::Applied)
    }

    /// Extends an active lease expiry within the maximum lifetime bound.
    pub fn extend_lease(
        &mut self,
        lease_id: &LeaseId,
        fencing_token: u64,
        new_expires_at: Timestamp,
        max_ttl_secs: u64,
        now: Timestamp,
    ) -> Result<Timestamp, BuildError> {
        let max_ttl = i64::try_from(max_ttl_secs).unwrap_or(i64::MAX);
        let record = self
            .leases
            .iter_mut()
            .find(|record| &record.lease_id == lease_id)
            .ok_or_else(|| BuildError::LeaseConflict(format!("unknown lease `{lease_id}`")))?;
        if record.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` fencing token mismatch"
            )));
        }
        if !record.status.is_active() {
            return Err(BuildError::LeaseConflict(format!(
                "lease `{lease_id}` is not active"
            )));
        }
        let max_expiry = record.issued_at + chrono::Duration::seconds(max_ttl);
        if new_expires_at > max_expiry {
            return Err(BuildError::LeaseConflict(format!(
                "lease `{lease_id}` extension exceeds maximum ttl {max_ttl_secs}s"
            )));
        }
        if new_expires_at <= record.expires_at {
            return Err(BuildError::LeaseConflict(
                "lease extension must extend expiry".into(),
            ));
        }
        record.expires_at = new_expires_at;
        record.updated_at = Some(now);
        self.updated_at = Some(now);
        Ok(new_expires_at)
    }

    /// Records a GC-root lease for campaign cleanup (idempotent by lease id).
    pub fn record_gc_root_lease(&mut self, lease: GcRootLease) -> Result<(), BuildError> {
        lease
            .validate()
            .map_err(|error| BuildError::StateInconsistent(error.to_string()))?;
        if let Some(existing) = self
            .gc_root_leases
            .iter()
            .find(|existing| existing.lease_id == lease.lease_id)
        {
            if existing == &lease {
                return Ok(());
            }
            return Err(BuildError::StateInconsistent(format!(
                "conflicting GC-root lease `{}`",
                lease.lease_id
            )));
        }
        self.gc_root_leases.push(lease);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn lease_issued(
        &mut self,
        step_id: StepId,
        lease_id: LeaseId,
        coordinator_node_id: NodeId,
        builder_node_id: NodeId,
        authority_epoch: u64,
        authority_sequence: u64,
        fencing_token: u64,
        expires_at: Timestamp,
        at: Timestamp,
    ) -> Result<BuildEventOutcome, BuildError> {
        if authority_epoch < self.authority_epoch {
            return Err(BuildError::AuthorityLost(format!(
                "lease `{lease_id}` has stale authority epoch {authority_epoch}"
            )));
        }
        if self.phase.is_terminal() || !self.phase.accepts_new_leases() {
            return Err(BuildError::StateInconsistent(format!(
                "cannot issue lease in campaign phase {}",
                self.phase.as_str()
            )));
        }
        if authority_epoch == self.authority_epoch
            && (authority_sequence <= self.authority_sequence
                || fencing_token <= self.resume.last_fencing_token)
        {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` does not advance sequence/fencing token"
            )));
        }
        // Existing duplicate lease record -> idempotent if same fields.
        if let Some(existing) = self
            .leases
            .iter()
            .find(|record| record.lease_id == lease_id)
        {
            let same = existing.fencing_token == fencing_token
                && existing.authority_epoch == authority_epoch
                && existing.authority_sequence == authority_sequence
                && existing.covers(&step_id);
            if same {
                return Ok(BuildEventOutcome::Duplicate);
            }
            return Err(BuildError::LeaseConflict(format!(
                "lease id `{lease_id}` already exists with different fields"
            )));
        }
        if self.leases.len() >= MAX_CAMPAIGN_LEASE_RECORDS {
            return Err(BuildError::StateInconsistent(
                "campaign lease ledger is full".into(),
            ));
        }
        let (step_status, step_attempt) = {
            let step = self.steps.get(&step_id).ok_or_else(|| {
                BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
            })?;
            (step.status, step.attempt)
        };
        if step_status.has_active_lease() {
            return Err(BuildError::LeaseConflict(format!(
                "step `{step_id}` already has an active lease"
            )));
        }
        if !matches!(
            step_status,
            BuildStepStatus::Pending
                | BuildStepStatus::Ready
                | BuildStepStatus::Retrying
                | BuildStepStatus::Blocked
        ) {
            return Err(BuildError::StateInconsistent(format!(
                "cannot lease step `{step_id}` from status {}",
                step_status.as_str()
            )));
        }
        if expires_at <= at {
            return Err(BuildError::LeaseConflict(
                "lease expires_at must be after issue time".into(),
            ));
        }
        if authority_epoch > self.authority_epoch {
            self.authority_epoch = authority_epoch;
            self.authority_sequence = 0;
            self.resume.last_authority_sequence = 0;
        }
        self.authority_sequence = authority_sequence;
        self.resume.last_fencing_token = fencing_token;
        self.resume.last_authority_sequence = authority_sequence;
        let identity = BuildLeaseIdentity {
            lease_id: lease_id.clone(),
            authority_id: self.authority_id.clone(),
            authority_epoch,
            authority_sequence,
            fencing_token,
            builder_node_id,
        };
        let attempt_number = step_attempt.saturating_add(1);
        self.leases.push(BuildLeaseRecord {
            lease_id: lease_id.clone(),
            step_ids: vec![step_id.clone()],
            coordinator_node_id,
            builder_node_id,
            authority_id: self.authority_id.clone(),
            authority_epoch,
            authority_sequence,
            fencing_token,
            status: BuildLeaseRecordStatus::Issued,
            issued_at: at,
            expires_at,
            updated_at: Some(at),
            detail: None,
        });
        self.updated_at = Some(at);
        let step = self.step_mut(&step_id)?;
        step.attempt = attempt_number;
        step.status = BuildStepStatus::Leased;
        step.active_lease = Some(identity);
        step.detail = None;
        step.updated_at = Some(at);
        step.attempts.push(BuildAttemptRecord {
            attempt: attempt_number,
            lease_id: Some(lease_id),
            fencing_token: Some(fencing_token),
            builder_node_id: Some(builder_node_id),
            status: BuildAttemptStatus::Running,
            started_at: None,
            finished_at: None,
            failure: None,
        });
        Ok(BuildEventOutcome::Applied)
    }

    #[allow(clippy::too_many_arguments)]
    fn lease_lost(
        &mut self,
        step_id: &StepId,
        lease_id: &LeaseId,
        fencing_token: u64,
        at: Timestamp,
        record_status: BuildLeaseRecordStatus,
        error: BuildError,
        detail: Option<String>,
    ) -> Result<BuildEventOutcome, BuildError> {
        let (step_status, active) = {
            let step = self.steps.get(step_id).ok_or_else(|| {
                BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
            })?;
            (step.status, step.active_lease.clone())
        };
        if let Some(active) = &active {
            if &active.lease_id != lease_id || active.fencing_token != fencing_token {
                return Err(BuildError::StaleFencing(format!(
                    "lease loss for step `{step_id}` does not match active lease"
                )));
            }
        }
        let record = self
            .lease_record(lease_id)
            .ok_or_else(|| BuildError::LeaseConflict(format!("unknown lease `{lease_id}`")))?;
        if record.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` fencing token mismatch"
            )));
        }
        if !record.covers(step_id) {
            return Err(BuildError::LeaseConflict(format!(
                "lease `{lease_id}` does not cover step `{step_id}`"
            )));
        }
        if record.status == record_status
            && step_status == BuildStepStatus::Retrying
            && active.is_none()
        {
            return Ok(BuildEventOutcome::Duplicate);
        }
        if !record.status.is_active() && record.status != record_status {
            return Err(BuildError::LeaseConflict(format!(
                "lease `{lease_id}` is not active"
            )));
        }
        if active.is_none() {
            return Err(BuildError::StateInconsistent(format!(
                "step `{step_id}` has no active lease to expire/cancel"
            )));
        }
        if record.status.is_active() {
            if let Some(record) = self.lease_record_mut(lease_id)? {
                record.status = record_status;
                record.detail = Some(error.detail().to_string());
                record.updated_at = Some(at);
            }
        }
        let step = self.step_mut(step_id)?;
        if !step.status.is_terminal() {
            let failure = BuildFailure::from_error(&error);
            step.status = BuildStepStatus::Retrying;
            step.active_lease = None;
            step.failure = Some(failure.clone());
            step.detail = detail;
            step.updated_at = Some(at);
            if let Some(attempt) = step.attempts.last_mut() {
                attempt.status = match record_status {
                    BuildLeaseRecordStatus::Expired => BuildAttemptStatus::TimedOut,
                    BuildLeaseRecordStatus::Cancelled => BuildAttemptStatus::Cancelled,
                    _ => BuildAttemptStatus::Failed,
                };
                attempt.failure = Some(failure);
                attempt.finished_at = Some(at);
            }
        }
        Ok(BuildEventOutcome::Applied)
    }

    fn check_active_lease_record(
        &self,
        lease_id: &LeaseId,
        fencing_token: u64,
    ) -> Result<(), BuildError> {
        let record = self
            .lease_record(lease_id)
            .ok_or_else(|| BuildError::LeaseConflict(format!("unknown lease `{lease_id}`")))?;
        if !record.status.is_active() {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` is no longer active"
            )));
        }
        if record.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "lease `{lease_id}` fencing token mismatch"
            )));
        }
        Ok(())
    }

    fn step_mut(&mut self, step_id: &StepId) -> Result<&mut BuildStepState, BuildError> {
        self.steps.get_mut(step_id).ok_or_else(|| {
            BuildError::StateInconsistent(format!("unknown campaign step `{step_id}`"))
        })
    }

    fn lease_record(&self, lease_id: &LeaseId) -> Option<&BuildLeaseRecord> {
        self.leases
            .iter()
            .find(|record| &record.lease_id == lease_id)
    }

    fn lease_record_mut(
        &mut self,
        lease_id: &LeaseId,
    ) -> Result<Option<&mut BuildLeaseRecord>, BuildError> {
        Ok(self
            .leases
            .iter_mut()
            .find(|record| &record.lease_id == lease_id))
    }

    /// Records a builder step result idempotently, enforcing fencing and
    /// monotonic state transitions.
    pub fn apply_step_result(
        &mut self,
        result: &BuildStepResult,
        at: Timestamp,
    ) -> Result<BuildEventOutcome, BuildError> {
        result.validate()?;
        if result.graph_digest != self.graph_digest {
            return Err(BuildError::PlanMismatch(
                "step result graph digest does not match campaign".into(),
            ));
        }
        if let Some(campaign_id) = &result.campaign_id {
            if campaign_id != &self.campaign_id {
                return Err(BuildError::StateInconsistent(
                    "step result campaign id does not match campaign".into(),
                ));
            }
        }
        if let Some(authority) = &result.authority_id {
            if authority != &self.authority_id {
                return Err(BuildError::AuthorityLost(format!(
                    "step result authority `{authority}` does not match campaign authority `{}`",
                    self.authority_id
                )));
            }
        }
        if let Some(epoch) = result.authority_epoch {
            if epoch < self.authority_epoch {
                return Err(BuildError::StaleFencing(format!(
                    "step result carries stale authority epoch {epoch} (campaign epoch {})",
                    self.authority_epoch
                )));
            }
            if epoch > self.authority_epoch {
                return Err(BuildError::AuthorityLost(format!(
                    "step result authority epoch {epoch} is ahead of campaign epoch {}",
                    self.authority_epoch
                )));
            }
        }
        let step_id = result.step_id.clone();
        let step = self
            .steps
            .get(&step_id)
            .ok_or_else(|| BuildError::StateInconsistent(format!("unknown step `{step_id}`")))?
            .clone();
        if let Some(active) = &step.active_lease {
            if result.builder_node_id != active.builder_node_id {
                return Err(BuildError::LeaseConflict(format!(
                    "step result builder does not match active lease builder for step `{step_id}`"
                )));
            }
            if let Some(authority) = &result.authority_id {
                if authority != &active.authority_id {
                    return Err(BuildError::AuthorityLost(format!(
                        "step result authority `{authority}` does not match active authority `{}`",
                        active.authority_id
                    )));
                }
            }
            if let Some(epoch) = result.authority_epoch {
                if epoch < active.authority_epoch {
                    return Err(BuildError::StaleFencing(format!(
                        "step result carries stale authority epoch {epoch}"
                    )));
                }
                if epoch > active.authority_epoch {
                    return Err(BuildError::AuthorityLost(format!(
                        "step result authority epoch {epoch} differs from active epoch {}",
                        active.authority_epoch
                    )));
                }
            }
            if let Some(sequence) = result.authority_sequence {
                if sequence != active.authority_sequence {
                    return Err(BuildError::StaleFencing(format!(
                        "step result authority sequence {sequence} does not match active sequence {}",
                        active.authority_sequence
                    )));
                }
            }
        }
        match result.status {
            BuildStepResultStatus::Succeeded => {
                let lease_id = result.lease_id.clone().ok_or_else(|| {
                    BuildError::StateInconsistent(
                        "successful step result requires a lease_id".into(),
                    )
                })?;
                let fencing_token = result.fencing_token.ok_or_else(|| {
                    BuildError::StateInconsistent(
                        "successful step result requires a fencing_token".into(),
                    )
                })?;
                let completed_lease_matches = self.leases.iter().any(|record| {
                    record.lease_id == lease_id
                        && record.fencing_token == fencing_token
                        && record.status == BuildLeaseRecordStatus::Completed
                });
                let same_active = step.active_lease.as_ref().is_some_and(|active| {
                    active.lease_id == lease_id && active.fencing_token == fencing_token
                });
                if (same_active || completed_lease_matches)
                    && matches!(
                        step.status,
                        BuildStepStatus::OutputAvailable
                            | BuildStepStatus::Verified
                            | BuildStepStatus::Consumed
                            | BuildStepStatus::Done
                    )
                    && step.outputs == result.outputs
                {
                    return Ok(BuildEventOutcome::Duplicate);
                }
                let output_count = result.outputs.len();
                let usage = result.usage.clone();
                let outcome = self.apply_event(BuildStateEvent::StepOutputAvailable {
                    step_id: step_id.clone(),
                    lease_id,
                    fencing_token,
                    outputs: result.outputs.clone(),
                    usage,
                    at,
                })?;
                let _ = output_count;
                Ok(outcome)
            }
            BuildStepResultStatus::Failed
            | BuildStepResultStatus::Cancelled
            | BuildStepResultStatus::TimedOut => {
                let failure = result.failure.clone().ok_or_else(|| {
                    BuildError::StateInconsistent(
                        "failed step result must carry a typed failure".into(),
                    )
                })?;
                failure.validate()?;
                let error = failure.to_error()?;
                match result.status {
                    BuildStepResultStatus::Cancelled => {
                        self.apply_event(BuildStateEvent::StepCancelled {
                            step_id,
                            detail: failure.detail.clone().into(),
                            at,
                        })
                    }
                    _ => self
                        .apply_event(BuildStateEvent::StepRetry {
                            step_id: step_id.clone(),
                            lease_id: result.lease_id.clone(),
                            fencing_token: result.fencing_token,
                            failure: failure.clone(),
                            at,
                        })
                        .or_else(|retry_error| {
                            if matches!(retry_error, BuildError::StateInconsistent(_)) {
                                self.apply_event(BuildStateEvent::StepFailed {
                                    step_id,
                                    failure,
                                    at,
                                })
                            } else {
                                let _ = &error;
                                Err(retry_error)
                            }
                        }),
                }
            }
        }
    }

    /// Expires all active leases whose expiry (plus skew) passed, moving
    /// affected steps to `Retrying` and returning the affected lease ids.
    pub fn expire_leases(
        &mut self,
        now: Timestamp,
        skew_secs: i64,
    ) -> Result<Vec<LeaseId>, BuildError> {
        let skew = chrono::Duration::seconds(skew_secs.max(0));
        let expired: Vec<(LeaseId, Vec<StepId>, u64)> = self
            .leases
            .iter()
            .filter(|record| record.status.is_active() && now > record.expires_at + skew)
            .map(|record| {
                (
                    record.lease_id.clone(),
                    record.step_ids.clone(),
                    record.fencing_token,
                )
            })
            .collect();
        let mut expired_ids = Vec::new();
        for (lease_id, step_ids, fencing_token) in expired {
            for step_id in step_ids {
                let step = self.step_mut(&step_id)?;
                if step
                    .active_lease
                    .as_ref()
                    .is_some_and(|lease| lease.lease_id == lease_id)
                {
                    self.apply_event(BuildStateEvent::LeaseExpired {
                        step_id,
                        lease_id: lease_id.clone(),
                        fencing_token,
                        at: now,
                    })?;
                }
            }
            expired_ids.push(lease_id);
        }
        Ok(expired_ids)
    }

    /// Reports whether a lease record is valid at `now` using its window.
    pub fn lease_record_validity(
        &self,
        lease_id: &LeaseId,
        now: Timestamp,
        skew_secs: i64,
    ) -> Result<LeaseValidity, BuildError> {
        let record = self
            .lease_record(lease_id)
            .ok_or_else(|| BuildError::LeaseConflict(format!("unknown lease `{lease_id}`")))?;
        let dummy_window = BuildLeaseWindow {
            issued_at: record.issued_at,
            expires_at: record.expires_at,
        };
        Ok(dummy_window.validity(now, skew_secs))
    }

    /// Total number of steps in the campaign.
    pub fn step_count(&self) -> usize {
        self.steps.len()
    }

    /// Returns step statuses grouped deterministically for status output.
    pub fn status_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for step in self.steps.values() {
            *counts
                .entry(step.status.as_str().to_string())
                .or_insert(0usize) += 1;
        }
        counts
    }
}

struct BuildLeaseWindow {
    issued_at: Timestamp,
    expires_at: Timestamp,
}

impl BuildLeaseWindow {
    fn validity(&self, now: Timestamp, skew_secs: i64) -> LeaseValidity {
        let skew = chrono::Duration::seconds(skew_secs.max(0));
        if now < self.issued_at - skew {
            LeaseValidity::NotYetValid
        } else if now > self.expires_at + skew {
            LeaseValidity::Expired
        } else {
            LeaseValidity::Valid
        }
    }
}

fn event_at(event: &BuildStateEvent) -> Result<Timestamp, BuildError> {
    let at = match event {
        BuildStateEvent::StepReady { at, .. }
        | BuildStateEvent::StepBlocked { at, .. }
        | BuildStateEvent::LeaseIssued { at, .. }
        | BuildStateEvent::LeaseAccepted { at, .. }
        | BuildStateEvent::LeaseRejected { at, .. }
        | BuildStateEvent::LeaseExpired { at, .. }
        | BuildStateEvent::LeaseCancelled { at, .. }
        | BuildStateEvent::StepRunning { at, .. }
        | BuildStateEvent::StepOutputAvailable { at, .. }
        | BuildStateEvent::StepRebuildPending { at, .. }
        | BuildStateEvent::StepRebuildVerified { at, .. }
        | BuildStateEvent::StepVerified { at, .. }
        | BuildStateEvent::StepConsumed { at, .. }
        | BuildStateEvent::StepDone { at, .. }
        | BuildStateEvent::StepSkippedCached { at, .. }
        | BuildStateEvent::StepRetry { at, .. }
        | BuildStateEvent::StepFailed { at, .. }
        | BuildStateEvent::StepCancelled { at, .. } => *at,
        _ => {
            return Err(BuildError::StateInconsistent(
                "event is not a step transition".into(),
            ))
        }
    };
    Ok(at)
}

fn validate_detail(detail: &str) -> Result<(), BuildError> {
    if detail.len() > MAX_CAMPAIGN_FAILURE_CHARS || detail.chars().any(char::is_control) {
        return Err(BuildError::StateInconsistent(format!(
            "state detail exceeds {MAX_CAMPAIGN_FAILURE_CHARS} characters or contains control characters"
        )));
    }
    Ok(())
}

/// Returns status counts for campaign state (helper used in tests/status).
pub fn campaign_status_counts(state: &BuildCampaignState) -> BTreeMap<String, usize> {
    state.status_counts()
}

/// Creates a synthetic evidence record for cache-hit state tests/adapters
/// without coupling core to a build system.
pub fn cached_output_evidence(
    output: String,
    provenance: BuildProvenance,
    digest: crate::build::model::CanonicalDigest,
    reference: BuildContentRef,
    verification: VerificationRecord,
) -> Result<BuildOutputEvidence, BuildError> {
    let output = crate::build::descriptor::OutputName::parse(&output)?;
    let evidence = BuildOutputEvidence {
        output,
        reference,
        canonical_digest: digest,
        provenance,
        verification,
        builder_signature: None,
    };
    evidence.validate()?;
    Ok(evidence)
}

/// Validates an opaque metadata map in campaign state.
pub fn validate_campaign_metadata(metadata: &BTreeMap<String, String>) -> Result<(), BuildError> {
    validate_open_metadata(metadata)
}

#[cfg(test)]
mod tests {
    fn test_node_id(seed: u8) -> NodeId {
        crate::identity::NodeKeypair::from_secret_bytes([seed; 32]).node_id()
    }

    use super::*;
    use crate::build::descriptor::{
        ActionKind, BuildRequirements, OutputName, PlatformLabel, RebuildVerifiability,
        VerificationMode,
    };
    use crate::build::model::{ActionEnvelope, BuildOutputSpec, BuildStep, OutputRef};
    use crate::build::plan::{BuildPlan, BuildPlanLimits, BuildTrustPolicy};
    use crate::time::from_unix_secs;

    fn base_graph_and_plan() -> (BuildGraph, BuildPlan) {
        let adapter = BuildSystemId::parse("test").unwrap();
        let source = SourcePin::pinned("rev-1", None, Some("/src".into())).unwrap();
        let leaf = BuildStep {
            id: StepId::parse("leaf").unwrap(),
            action: ActionEnvelope::new(
                adapter.clone(),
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
        let graph = BuildGraph::new(
            source.clone(),
            adapter.clone(),
            "1",
            1,
            vec![leaf],
            vec![OutputRef {
                step_id: StepId::parse("leaf").unwrap(),
                output: OutputName::parse("out").unwrap(),
            }],
            BTreeMap::new(),
            None,
        )
        .unwrap();
        let plan = BuildPlan::new(
            source,
            adapter,
            "1",
            1,
            graph.digest.clone(),
            graph.targets.clone(),
            VerificationMode::TrustedBuilder,
            Vec::new(),
            Vec::new(),
            BuildTrustPolicy::default(),
            crate::build::model::BuildAuthorityPolicy {
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                scope: Vec::new(),
                tenant: None,
                trust_domain: None,
            },
            BuildPlanLimits::default(),
            BTreeMap::new(),
        )
        .unwrap();
        (graph, plan)
    }

    fn campaign() -> (BuildCampaignState, BuildPlan, BuildGraph) {
        let (graph, plan) = base_graph_and_plan();
        let state = BuildCampaignState::from_plan(
            CampaignId::parse("campaign-1").unwrap(),
            &plan,
            &graph,
            1,
            from_unix_secs(1_700_000_000),
        )
        .unwrap();
        (state, plan, graph)
    }

    fn evidence(output: &str, builder: NodeId) -> BuildOutputEvidence {
        let digest = crate::build::model::CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
        let content = crate::artifact::ArtifactHash::of_bytes(b"out");
        BuildOutputEvidence {
            output: OutputName::parse(output).unwrap(),
            reference: BuildContentRef::Artifact(crate::build::model::ArtifactRef {
                content_hash: content,
                size_bytes: 3,
                artifact_id: Some("artifact-out".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: digest.clone(),
            provenance: BuildProvenance {
                step_id: StepId::parse("leaf").unwrap(),
                graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
                builder_node_id: builder,
                adapter_id: BuildSystemId::parse("test").unwrap(),
                action_digest: crate::artifact::ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                lease_id: Some(LeaseId::parse("lease-1").unwrap()),
                fencing_token: Some(1),
            },
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        }
    }

    fn issue_lease(state: &mut BuildCampaignState, at: Timestamp) {
        state
            .apply_event(BuildStateEvent::CampaignStarted { at })
            .unwrap();
        state
            .apply_event(BuildStateEvent::StepReady {
                step_id: StepId::parse("leaf").unwrap(),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                expires_at: at + chrono::Duration::seconds(60),
                at,
            })
            .unwrap();
    }

    #[test]
    fn full_step_state_machine_is_monotonic_and_idempotent() {
        let (mut state, _, _) = campaign();
        let at = from_unix_secs(1_700_000_001);
        state.validate().unwrap();
        issue_lease(&mut state, at);
        assert_eq!(
            state
                .apply_event(BuildStateEvent::LeaseAccepted {
                    step_id: StepId::parse("leaf").unwrap(),
                    lease_id: LeaseId::parse("lease-1").unwrap(),
                    fencing_token: 1,
                    at,
                })
                .unwrap(),
            BuildEventOutcome::Applied
        );
        // Duplicate accepted is idempotent.
        assert_eq!(
            state
                .apply_event(BuildStateEvent::LeaseAccepted {
                    step_id: StepId::parse("leaf").unwrap(),
                    lease_id: LeaseId::parse("lease-1").unwrap(),
                    fencing_token: 1,
                    at,
                })
                .unwrap(),
            BuildEventOutcome::Duplicate
        );
        state
            .apply_event(BuildStateEvent::StepRunning {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                fencing_token: 1,
                at,
            })
            .unwrap();
        let builder = test_node_id(2);
        let outputs = vec![evidence("out", builder)];
        state
            .apply_event(BuildStateEvent::StepOutputAvailable {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                fencing_token: 1,
                outputs: outputs.clone(),
                usage: BuildUsage {
                    outputs_count: 1,
                    ..BuildUsage::default()
                },
                at,
            })
            .unwrap();
        state.validate().unwrap();
        assert_eq!(
            state
                .apply_event(BuildStateEvent::StepOutputAvailable {
                    step_id: StepId::parse("leaf").unwrap(),
                    lease_id: LeaseId::parse("lease-1").unwrap(),
                    fencing_token: 1,
                    outputs: outputs.clone(),
                    usage: BuildUsage::default(),
                    at,
                })
                .unwrap(),
            BuildEventOutcome::Duplicate,
            "duplicate result is idempotent"
        );
        // Stale fencing token is rejected.
        assert!(matches!(
            state.apply_event(BuildStateEvent::StepOutputAvailable {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                fencing_token: 99,
                outputs: outputs.clone(),
                usage: BuildUsage::default(),
                at,
            }),
            Err(BuildError::StaleFencing(_)) | Err(BuildError::OutputConflict(_))
        ));
        state
            .apply_event(BuildStateEvent::StepVerified {
                step_id: StepId::parse("leaf").unwrap(),
                verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::StepConsumed {
                step_id: StepId::parse("leaf").unwrap(),
                at,
            })
            .unwrap();
        state
            .apply_event(BuildStateEvent::StepDone {
                step_id: StepId::parse("leaf").unwrap(),
                at,
            })
            .unwrap();
        // Backwards transition is rejected.
        assert!(matches!(
            state.apply_event(BuildStateEvent::StepRunning {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                fencing_token: 1,
                at,
            }),
            Err(BuildError::StateInconsistent(_))
        ));
        state
            .apply_event(BuildStateEvent::CampaignCompleted {
                at: at + chrono::Duration::seconds(1),
            })
            .unwrap();
        state.validate().unwrap();
        assert_eq!(state.phase, BuildCampaignPhase::Completed);
    }

    #[test]
    fn lease_expiry_cancel_retry_and_fencing_supersede() {
        let (mut state, _, _) = campaign();
        let at = from_unix_secs(1_700_000_001);
        issue_lease(&mut state, at);
        // New lease cannot reuse old sequence/token.
        state
            .apply_event(BuildStateEvent::StepRetry {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: Some(LeaseId::parse("lease-1").unwrap()),
                fencing_token: Some(1),
                failure: BuildFailure::from_error(&BuildError::Timeout("x".into())),
                at,
            })
            .unwrap();
        assert!(matches!(
            state.apply_event(BuildStateEvent::LeaseIssued {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-2").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                expires_at: at + chrono::Duration::seconds(60),
                at,
            }),
            Err(BuildError::StaleFencing(_))
        ));
        state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-2").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 2,
                fencing_token: 2,
                expires_at: at + chrono::Duration::seconds(60),
                at,
            })
            .unwrap();
        // Expiry on time advance.
        let expired = state
            .expire_leases(at + chrono::Duration::seconds(121), 60)
            .unwrap();
        assert_eq!(expired.len(), 1);
        assert_eq!(
            state.steps[&StepId::parse("leaf").unwrap()].status,
            BuildStepStatus::Retrying
        );
        assert!(state.steps[&StepId::parse("leaf").unwrap()]
            .active_lease
            .is_none());
        let _ = state.apply_event(BuildStateEvent::StepReady {
            step_id: StepId::parse("leaf").unwrap(),
            at,
        });
        // Campaign cancel marks non-terminal steps cancelled.
        state
            .apply_event(BuildStateEvent::CampaignCancelled {
                detail: Some("operator".into()),
                at,
            })
            .unwrap();
        assert_eq!(state.phase, BuildCampaignPhase::Cancelled);
        assert_eq!(
            state.steps[&StepId::parse("leaf").unwrap()].status,
            BuildStepStatus::Cancelled
        );
        // Duplicate cancel is idempotent; late lease is rejected.
        assert_eq!(
            state
                .apply_event(BuildStateEvent::CampaignCancelled { detail: None, at })
                .unwrap(),
            BuildEventOutcome::Duplicate
        );
        assert!(state
            .apply_event(BuildStateEvent::LeaseIssued {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-3").unwrap(),
                coordinator_node_id: test_node_id(1),
                builder_node_id: test_node_id(2),
                authority_epoch: 1,
                authority_sequence: 3,
                fencing_token: 3,
                expires_at: at + chrono::Duration::seconds(60),
                at,
            })
            .is_err());
    }

    #[test]
    fn cached_skip_blocked_failed_and_stale_epoch_results() {
        let (mut state, _, _) = campaign();
        let at = from_unix_secs(1_700_000_001);
        let builder = test_node_id(2);
        let outputs = vec![evidence("out", builder)];
        let verification = VerificationRecord::verified(VerificationMode::TrustedBuilder);
        state
            .apply_event(BuildStateEvent::StepSkippedCached {
                step_id: StepId::parse("leaf").unwrap(),
                outputs: outputs.clone(),
                verification: verification.clone(),
                detail: Some("cache hit".into()),
                at,
            })
            .unwrap();
        assert_eq!(
            state.steps[&StepId::parse("leaf").unwrap()]
                .usage
                .cache_hits,
            1
        );
        assert_eq!(
            state
                .apply_event(BuildStateEvent::StepSkippedCached {
                    step_id: StepId::parse("leaf").unwrap(),
                    outputs: outputs.clone(),
                    verification,
                    detail: None,
                    at,
                })
                .unwrap(),
            BuildEventOutcome::Duplicate
        );
        let (mut state, _, _) = campaign();
        state
            .apply_event(BuildStateEvent::StepBlocked {
                step_id: StepId::parse("leaf").unwrap(),
                detail: Some("upstream failed".into()),
                at,
            })
            .unwrap();
        assert_eq!(
            state.steps[&StepId::parse("leaf").unwrap()].status,
            BuildStepStatus::Blocked
        );
        let failed = BuildFailure::from_error(&BuildError::OutputMismatch("bad".into()));
        state
            .apply_event(BuildStateEvent::StepFailed {
                step_id: StepId::parse("leaf").unwrap(),
                failure: failed.clone(),
                at,
            })
            .unwrap();
        assert_eq!(
            state.steps[&StepId::parse("leaf").unwrap()].status,
            BuildStepStatus::Failed
        );

        // apply_step_result rejects wrong graph, stale lease or duplicate conflict.
        let (mut state, _, graph) = campaign();
        let result = BuildStepResult::succeeded(
            graph.digest.clone(),
            StepId::parse("leaf").unwrap(),
            1,
            builder,
            outputs.clone(),
            BuildUsage::default(),
        );
        assert!(matches!(
            state.apply_step_result(&result, at),
            Err(BuildError::StateInconsistent(_))
        ));
        issue_lease(&mut state, at);
        let mut result = result;
        result.lease_id = Some(LeaseId::parse("lease-1").unwrap());
        result.fencing_token = Some(1);
        state
            .apply_event(BuildStateEvent::StepRunning {
                step_id: StepId::parse("leaf").unwrap(),
                lease_id: LeaseId::parse("lease-1").unwrap(),
                fencing_token: 1,
                at,
            })
            .unwrap();
        state.apply_step_result(&result, at).unwrap();
        assert_eq!(
            state.apply_step_result(&result, at).unwrap(),
            BuildEventOutcome::Duplicate
        );
        let mut wrong = result.clone();
        wrong.graph_digest = GraphDigest::from_hex(&"f".repeat(64)).unwrap();
        assert!(matches!(
            state.apply_step_result(&wrong, at),
            Err(BuildError::PlanMismatch(_))
        ));
        let mut stale_epoch = result;
        stale_epoch.fencing_token = Some(2);
        assert!(matches!(
            state.apply_step_result(&stale_epoch, at),
            Err(BuildError::StaleFencing(_)) | Err(BuildError::OutputConflict(_))
        ));
    }

    #[test]
    fn resume_binding_rejects_changed_plan_and_corrupt_state() {
        let (mut state, plan, graph) = campaign();
        let at = from_unix_secs(1_700_000_010);
        state.resume(&plan, &graph, at).unwrap();
        assert_eq!(state.resume.resume_count, 1);
        assert_eq!(state.updated_at, Some(at));

        let mut changed_source = graph.clone();
        changed_source.source.revision = "rev-2".into();
        changed_source.normalize();
        changed_source.digest = changed_source.compute_digest().unwrap();
        assert!(matches!(
            state.verify_resume(&plan, &changed_source),
            Err(BuildError::PlanMismatch(_)) | Err(BuildError::ResumeMismatch(_))
        ));

        let mut bad_schema = state.clone();
        bad_schema.schema_version = 99;
        assert!(matches!(
            bad_schema.validate(),
            Err(BuildError::StateInconsistent(_))
        ));
        let mut bad_step = state.clone();
        bad_step
            .steps
            .get_mut(&StepId::parse("leaf").unwrap())
            .unwrap()
            .status = BuildStepStatus::Leased;
        assert!(matches!(
            bad_step.validate(),
            Err(BuildError::StateInconsistent(_))
        ));
        let mut bad_ledger = state.clone();
        bad_ledger.leases.push(BuildLeaseRecord {
            lease_id: LeaseId::parse("lease-orphan").unwrap(),
            step_ids: vec![StepId::parse("missing").unwrap()],
            coordinator_node_id: test_node_id(1),
            builder_node_id: test_node_id(2),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            status: BuildLeaseRecordStatus::Issued,
            issued_at: at,
            expires_at: at + chrono::Duration::seconds(10),
            updated_at: None,
            detail: None,
        });
        assert!(matches!(
            bad_ledger.validate(),
            Err(BuildError::StateInconsistent(_))
        ));
        // Serialization round-trips state and schema stays versioned.
        let bytes = serde_json::to_vec(&state).unwrap();
        let decoded: BuildCampaignState = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(decoded, state);
        assert!(matches!(
            serde_json::from_str::<BuildCampaignState>(
                &String::from_utf8(bytes)
                    .unwrap()
                    .replace("\"schema_version\":2", "\"schema_version\":1")
            )
            .map_err(|_| BuildError::StateInconsistent("x".into()))
            .and_then(|state| state.validate()),
            Err(BuildError::StateInconsistent(_))
        ));
        assert!(crate::build::state::campaign_status_counts(&state).contains_key("pending"));
        assert_eq!(state.step_count(), 1);
        let _ = RebuildVerifiability::NotSupported;
        let _ = PlatformLabel::parse("linux").unwrap();
    }
}

#[cfg(test)]
mod d3_rebuild_verify_state_tests {
    use super::*;
    use crate::build::model::{
        BuildContentRef, BuildOutputEvidence, BuildProvenance, CanonicalDigest, VerificationRecord,
    };
    use crate::build::verify::CanonicalOutputDigest;
    use crate::identity::NodeKeypair;
    use crate::time::from_unix_secs;

    fn evidence(builder: NodeId, digest: CanonicalDigest) -> BuildOutputEvidence {
        BuildOutputEvidence {
            output: crate::build::descriptor::OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(crate::build::model::ArtifactRef {
                content_hash: crate::artifact::ArtifactHash::of_bytes(b"out"),
                size_bytes: 3,
                artifact_id: Some("a".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: digest.clone(),
            provenance: BuildProvenance {
                step_id: crate::build::descriptor::StepId::parse("leaf").unwrap(),
                graph_digest: GraphDigest::from_hex(&"a".repeat(64)).unwrap(),
                builder_node_id: builder,
                adapter_id: BuildSystemId::parse("test").unwrap(),
                action_digest: crate::artifact::ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                lease_id: Some(LeaseId::parse("l1").unwrap()),
                fencing_token: Some(1),
            },
            verification: VerificationRecord::pending(
                crate::build::descriptor::VerificationMode::RebuildVerify,
                "awaiting",
            ),
            builder_signature: None,
        }
    }

    #[test]
    fn rebuild_pending_requires_second_builder_and_verified_record() {
        let first = NodeKeypair::from_secret_bytes([1; 32]).node_id();
        let second = NodeKeypair::from_secret_bytes([2; 32]).node_id();
        let digest = CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap();
        let at = from_unix_secs(1_700_000_000);
        let outputs = vec![evidence(first, digest.clone())];
        let digests = vec![CanonicalOutputDigest {
            output: crate::build::descriptor::OutputName::parse("out").unwrap(),
            digest: digest.clone(),
        }];
        let record = RebuildVerifyRecord {
            first_builder_node_id: first,
            first_attempt: 1,
            first_lease_id: Some(LeaseId::parse("l1").unwrap()),
            first_fencing_token: Some(1),
            first_outputs: outputs,
            first_digests: digests,
            second_builder_node_id: Some(second),
            phase: RebuildVerifyPhase::Matched,
            detail: None,
        };
        record.validate().unwrap();
        assert_ne!(record.first_builder_node_id, second);
        let mut bad = record.clone();
        bad.first_outputs.clear();
        assert!(bad.validate().is_err());
        let bad = record;
        bad.validate().unwrap();
        let _ = at;
    }
}
