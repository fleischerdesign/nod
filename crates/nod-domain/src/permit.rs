//! Target-side signed GitOps pull permits, acknowledgements and private permit
//! execution state.
//!
//! A permit is signed by the rollout authority and authorizes one target to
//! pull and activate (or roll back) a specific closure. The wire message,
//! target-side verification and the persisted queue all share these value
//! objects; no secret material is carried in a permit.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactHash;
use crate::boot_assessment::BootAssessmentStatus;
use crate::canonical::canonical_json_without_fields;
use crate::errors::NodError;
use crate::health::{HealthFinding, HealthVerdict};
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::local_rollback::{LocalRollbackOutcome, LocalRollbackStatusView};
use crate::node_config::GitOpsPullAction;
use crate::store_path::validate_nix_store_path;
use crate::time::Timestamp;
use crate::trust::MAX_CLOCK_SKEW_SECS;

/// Schema version of the persisted target pull-permit state.
pub const PULL_PERMIT_STATE_SCHEMA_VERSION: u32 = 2;
/// Maximum store-path sources accepted in one permit.
pub const MAX_PERMIT_STORE_SOURCES: usize = 8;
/// Default lifetime of a signed permit in seconds.
pub const DEFAULT_PULL_PERMIT_TTL_SECS: i64 = 300;
/// Bounded executed permit id history kept in target state.
pub const MAX_EXECUTED_PERMIT_IDS: usize = 512;
/// Bounded execution result history kept in target state.
pub const MAX_PERMIT_RESULTS: usize = 256;

/// One ordered store-path source a target may pull a closure from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StoreClosureSource {
    /// Node id that publishes/serves the closure.
    pub node_id: NodeId,
    /// Public Iroh endpoint ticket for the source node (public node id and
    /// addressing metadata; never a secret key or credential).
    pub source_ticket: String,
}

impl StoreClosureSource {
    /// Validates bound fields.
    pub fn validate_fields(&self) -> Result<(), NodError> {
        if self.source_ticket.trim().is_empty()
            || self.source_ticket.trim() != self.source_ticket
            || self.source_ticket.len() > 8192
            || self.source_ticket.chars().any(char::is_control)
        {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "permit store source_ticket must be 1..=8192 trimmed characters without control characters",
            ));
        }
        Ok(())
    }
}

/// Signed target-side pull execution permit (`gitops-permit-v2`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsPermit {
    /// Unique permit id.
    pub permit_id: String,
    /// Deterministic GitOps plan hash the permit belongs to.
    pub plan_hash: String,
    /// Source revision the rollout reconciles.
    pub revision: String,
    /// Target host the permit is bound to.
    pub target_host: String,
    /// Action the target may perform.
    pub action: GitOpsPullAction,
    /// Verified expected closure store path (required for non-rollback).
    pub expected_closure: String,
    /// Pinned verified closure digest (required for activation actions).
    #[serde(default)]
    pub expected_closure_digest: String,
    /// Ordered store-path sources the target may pull from.
    #[serde(default)]
    pub store_sources: Vec<StoreClosureSource>,
    /// Customer release authorization attached to a customer-held permit
    /// (`release-authorization-v1`); omitted when absent so existing
    /// `gitops-permit-v2` signing bytes are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_authorization: Option<crate::release_authorization::ReleaseAuthorization>,
    /// Rollout authority epoch.
    pub authority_epoch: u64,
    /// Monotonic per-target permit sequence.
    pub sequence: u64,
    /// Tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Fresh nonce preventing replay.
    pub nonce: Nonce,
    /// Signing authority node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl GitOpsPermit {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, NodError> {
        canonical_json_without_fields(self, &["signature"]).map_err(|error| {
            NodError::gitops(
                "gitops.permit_invalid",
                format!("cannot canonicalize permit: {error}"),
            )
        })
    }

    /// Validates structural fields and bounded values.
    pub fn validate_fields(&self) -> Result<(), NodError> {
        validate_permit_text("permit_id", &self.permit_id)?;
        validate_permit_text("plan_hash", &self.plan_hash)?;
        validate_permit_text("revision", &self.revision)?;
        validate_permit_text("target_host", &self.target_host)?;
        if self.authority_epoch == 0 {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "permit authority_epoch must be greater than zero",
            ));
        }
        if self.sequence == 0 {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "permit sequence must be greater than zero",
            ));
        }
        if self.action == GitOpsPullAction::Rollback {
            if !self.expected_closure.is_empty() {
                validate_nix_store_path(&self.expected_closure).map_err(|error| {
                    NodError::gitops("gitops.permit_invalid", error.to_string())
                })?;
            }
            if !self.expected_closure_digest.is_empty() {
                validate_closure_digest(&self.expected_closure_digest)?;
            }
        } else {
            if self.expected_closure.is_empty() {
                return Err(NodError::gitops(
                    "gitops.permit_invalid",
                    "permit expected_closure is required for activation actions",
                ));
            }
            validate_nix_store_path(&self.expected_closure)
                .map_err(|error| NodError::gitops("gitops.permit_invalid", error.to_string()))?;
            if self.expected_closure_digest.is_empty() {
                return Err(NodError::gitops(
                    "gitops.permit_invalid",
                    "permit expected_closure_digest is required for activation actions",
                ));
            }
            validate_closure_digest(&self.expected_closure_digest)?;
        }
        if self.store_sources.len() > MAX_PERMIT_STORE_SOURCES {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                format!("permit store_sources exceeds {MAX_PERMIT_STORE_SOURCES} entries"),
            ));
        }
        if self.action != GitOpsPullAction::Rollback && self.store_sources.is_empty() {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "permit requires at least one store source for activation actions",
            ));
        }
        for source in &self.store_sources {
            source.validate_fields()?;
        }
        if let Some(tenant) = &self.tenant {
            validate_permit_text("tenant", tenant)?;
        }
        if let Some(domain) = &self.trust_domain {
            validate_permit_text("trust_domain", domain)?;
        }
        if self.expires_at <= self.issued_at {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "permit expires_at must be after issued_at",
            ));
        }
        Ok(())
    }

    /// Signs the permit with the authority keypair.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), NodError> {
        if self.signer != keypair.node_id() {
            return Err(NodError::gitops(
                "gitops.permit_signer",
                "permit signer does not match the signing keypair",
            ));
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = keypair.sign(&bytes);
        Ok(())
    }

    /// Verifies structure, signature and validity window at `now`.
    pub fn verify(&self, now: Timestamp) -> Result<(), NodError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.signer.verify(&bytes, &self.signature) {
            return Err(NodError::gitops(
                "gitops.permit_signature",
                "permit signature verification failed",
            ));
        }
        if now >= self.expires_at {
            return Err(NodError::gitops(
                "gitops.permit_expired",
                "pull permit has expired",
            ));
        }
        if now < self.issued_at && (self.issued_at - now).num_seconds() > MAX_CLOCK_SKEW_SECS {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "pull permit is not yet valid",
            ));
        }
        Ok(())
    }
}

fn validate_closure_digest(value: &str) -> Result<(), NodError> {
    ArtifactHash::parse_hex(value).map_err(|error| {
        NodError::gitops(
            "gitops.permit_invalid",
            format!("permit expected_closure_digest is invalid: {error}"),
        )
    })?;
    Ok(())
}

fn validate_permit_text(field: &str, value: &str) -> Result<(), NodError> {
    if value.trim().is_empty()
        || value.trim() != value
        || value.len() > 256
        || value.chars().any(|character| character.is_control())
    {
        return Err(NodError::gitops(
            "gitops.permit_invalid",
            format!("permit {field} must be 1..=256 trimmed characters without control characters"),
        ));
    }
    Ok(())
}

/// Target acknowledgement of a permit (queued or rejected, not execution result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GitOpsPermitAck {
    /// Permit id being acknowledged.
    pub permit_id: String,
    /// Whether the permit was accepted for execution.
    pub accepted: bool,
    /// Whether the permit is now queued (accepted implies queued).
    pub queued: bool,
    /// Authority epoch echoed from the permit.
    pub authority_epoch: u64,
    /// Sequence echoed from the permit.
    pub sequence: u64,
    /// Stable rejection code, when rejected.
    #[serde(default)]
    pub code: Option<String>,
    /// Human-readable rejection detail, when rejected.
    #[serde(default)]
    pub message: Option<String>,
}

impl GitOpsPermitAck {
    /// Builds an accepted/queued acknowledgement.
    pub fn accepted(permit: &GitOpsPermit) -> Self {
        Self {
            permit_id: permit.permit_id.clone(),
            accepted: true,
            queued: true,
            authority_epoch: permit.authority_epoch,
            sequence: permit.sequence,
            code: None,
            message: None,
        }
    }

    /// Builds a rejected acknowledgement.
    pub fn rejected(
        permit: &GitOpsPermit,
        code: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            permit_id: permit.permit_id.clone(),
            accepted: false,
            queued: false,
            authority_epoch: permit.authority_epoch,
            sequence: permit.sequence,
            code: Some(code.into()),
            message: Some(message.into()),
        }
    }

    /// Validates acknowledgement fields.
    pub fn validate(&self) -> Result<(), NodError> {
        validate_permit_text("ack permit_id", &self.permit_id)?;
        if self.queued && !self.accepted {
            return Err(NodError::gitops(
                "gitops.permit_invalid",
                "queued permit acknowledgement must also be accepted",
            ));
        }
        if let Some(code) = &self.code {
            validate_permit_text("ack code", code)?;
        }
        if let Some(message) = &self.message {
            if message.len() > 4096 || message.chars().any(char::is_control) {
                return Err(NodError::gitops(
                    "gitops.permit_invalid",
                    "ack message exceeds 4096 characters or contains control characters",
                ));
            }
        }
        Ok(())
    }
}

/// Execution outcome of one accepted pull permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullPermitExecutionStatus {
    /// Executed successfully.
    Succeeded,
    /// Execution failed before or during activation/rollback.
    Failed,
}

/// Persisted result for one executed permit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullPermitExecutionRecord {
    /// Permit id.
    pub permit_id: String,
    /// Sequence number.
    pub sequence: u64,
    /// Action performed.
    pub action: GitOpsPullAction,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Plan hash.
    pub plan_hash: String,
    /// Target host.
    pub target_host: String,
    /// Expected closure path (empty for rollback).
    #[serde(default)]
    pub expected_closure: String,
    /// Terminal outcome.
    pub status: PullPermitExecutionStatus,
    /// Stage that failed (`pull`, `activation`, `health`, `rollback`) or
    /// `completed`.
    pub stage: String,
    /// Failure detail, when failed.
    #[serde(default)]
    pub detail: Option<String>,
    /// Health verdict observed during execution, when available.
    #[serde(default)]
    pub health: Option<HealthVerdict>,
    /// Readable findings derived from the health verdict and origin map.
    #[serde(default)]
    pub findings: Vec<HealthFinding>,
    /// Structured device-local rollback outcome, when one was assessed.
    #[serde(default)]
    pub local_rollback: Option<LocalRollbackOutcome>,
    /// Finish time.
    pub finished_at: Timestamp,
    /// Wall-clock duration in milliseconds, when measured.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// Compact view of a pending permit for status surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullPermitPendingSummary {
    /// Permit id.
    pub permit_id: String,
    /// Sequence number.
    pub sequence: u64,
    /// Action.
    pub action: GitOpsPullAction,
    /// Plan hash.
    pub plan_hash: String,
    /// Target host.
    pub target_host: String,
    /// Expected closure path.
    pub expected_closure: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
}

/// Status view of target-side pull permit state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PullPermitStatus {
    /// Whether the pull executor is enabled/configured.
    pub enabled: bool,
    /// Target host binding, when known.
    #[serde(default)]
    pub target_host: Option<String>,
    /// Highest accepted authority epoch.
    #[serde(default)]
    pub authority_epoch: u64,
    /// Highest accepted sequence.
    #[serde(default)]
    pub last_sequence: u64,
    /// Pending permits in sequence order.
    #[serde(default)]
    pub pending: Vec<PullPermitPendingSummary>,
    /// Most recent execution record, when any.
    #[serde(default)]
    pub latest_result: Option<PullPermitExecutionRecord>,
    /// Number of recorded executed permits.
    #[serde(default)]
    pub executed_count: usize,
    /// Device-local rollback state summary (ADR-098).
    #[serde(default)]
    pub local_rollback: LocalRollbackStatusView,
    /// Boot assessment summary (ADR-099, additive).
    #[serde(default)]
    pub boot_assessment: BootAssessmentStatus,
    /// Last state update time, when known.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

/// Persisted private target pull-permit state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PullPermitState {
    /// Schema version.
    pub schema_version: u32,
    /// Target host binding.
    #[serde(default)]
    pub target_host: Option<String>,
    /// Highest accepted authority epoch.
    #[serde(default)]
    pub authority_epoch: u64,
    /// Highest accepted sequence.
    #[serde(default)]
    pub last_sequence: u64,
    /// Most recently accepted permit.
    #[serde(default)]
    pub latest_permit: Option<GitOpsPermit>,
    /// Pending permits in sequence order.
    #[serde(default)]
    pub pending: Vec<GitOpsPermit>,
    /// Bounded ids of permits that finished execution (success or failure).
    #[serde(default)]
    pub executed_permit_ids: Vec<String>,
    /// Bounded recent execution records.
    #[serde(default)]
    pub results: Vec<PullPermitExecutionRecord>,
    /// Last state update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

impl PullPermitState {
    /// Creates an empty state bound to `target_host`.
    pub fn new(target_host: impl Into<String>) -> Self {
        Self {
            schema_version: PULL_PERMIT_STATE_SCHEMA_VERSION,
            target_host: Some(target_host.into()),
            authority_epoch: 0,
            last_sequence: 0,
            latest_permit: None,
            pending: Vec::new(),
            executed_permit_ids: Vec::new(),
            results: Vec::new(),
            updated_at: None,
        }
    }

    /// Validates document consistency; malformed state fails closed.
    pub fn validate(&self) -> Result<(), NodError> {
        if self.schema_version != PULL_PERMIT_STATE_SCHEMA_VERSION {
            return Err(NodError::gitops(
                "gitops.pull_state_invalid",
                format!(
                    "unsupported pull permit state schema version {}",
                    self.schema_version
                ),
            ));
        }
        if let Some(latest) = &self.latest_permit {
            latest.validate_fields()?;
            if latest.sequence > self.last_sequence {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    "latest permit sequence exceeds persisted last_sequence",
                ));
            }
        }
        let mut ids = BTreeSet::new();
        let mut previous_sequence = 0;
        for permit in &self.pending {
            permit.validate_fields()?;
            if !ids.insert(permit.permit_id.clone()) {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    format!("duplicate pending permit id `{}`", permit.permit_id),
                ));
            }
            if permit.sequence <= previous_sequence || permit.sequence > self.last_sequence {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    "pending permits are not in monotonic sequence order",
                ));
            }
            if permit.authority_epoch != self.authority_epoch {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    "pending permit authority epoch does not match state",
                ));
            }
            previous_sequence = permit.sequence;
        }
        let mut executed = BTreeSet::new();
        for id in &self.executed_permit_ids {
            if id.trim().is_empty() || !executed.insert(id.clone()) {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    "executed_permit_ids contains an empty or duplicate id",
                ));
            }
            if self.pending.iter().any(|permit| permit.permit_id == *id) {
                return Err(NodError::gitops(
                    "gitops.pull_state_invalid",
                    "a permit is both pending and executed",
                ));
            }
        }
        Ok(())
    }

    /// Returns a duplicate marker when `permit` was already accepted/executed.
    pub fn duplicate_reason(&self, permit: &GitOpsPermit) -> Option<&'static str> {
        if self
            .latest_permit
            .as_ref()
            .is_some_and(|existing| existing.permit_id == permit.permit_id)
        {
            return Some("permit id matches the latest accepted permit");
        }
        if self
            .pending
            .iter()
            .any(|existing| existing.permit_id == permit.permit_id)
        {
            return Some("permit id is already queued");
        }
        if self
            .executed_permit_ids
            .iter()
            .any(|existing| existing == &permit.permit_id)
        {
            return Some("permit id was already executed");
        }
        if self
            .results
            .iter()
            .any(|result| result.permit_id == permit.permit_id)
        {
            return Some("permit id already has an execution result");
        }
        None
    }

    /// Checks duplicate, epoch and sequence monotonicity before acceptance.
    pub fn check_acceptance(&self, permit: &GitOpsPermit) -> Result<(), NodError> {
        if let Some(reason) = self.duplicate_reason(permit) {
            return Err(NodError::gitops("gitops.permit_duplicate", reason));
        }
        if permit.authority_epoch < self.authority_epoch {
            return Err(NodError::gitops(
                "gitops.permit_stale_epoch",
                format!(
                    "permit authority epoch {} is older than accepted epoch {}",
                    permit.authority_epoch, self.authority_epoch
                ),
            ));
        }
        if permit.sequence <= self.last_sequence {
            return Err(NodError::gitops(
                "gitops.permit_stale_sequence",
                format!(
                    "permit sequence {} is not newer than accepted sequence {}",
                    permit.sequence, self.last_sequence
                ),
            ));
        }
        Ok(())
    }

    /// Queues an accepted permit, advancing epoch/sequence and dropping
    /// superseded pending permits from an older authority epoch.
    pub fn accept(&mut self, permit: GitOpsPermit, now: Timestamp) {
        if permit.authority_epoch > self.authority_epoch {
            for stale in self.pending.drain(..) {
                self.executed_permit_ids.push(stale.permit_id);
            }
            self.trim_history();
        }
        self.authority_epoch = permit.authority_epoch;
        self.last_sequence = permit.sequence;
        self.latest_permit = Some(permit.clone());
        self.pending.push(permit);
        self.pending.sort_by_key(|entry| entry.sequence);
        self.updated_at = Some(now);
    }

    /// Returns the next pending permit (lowest sequence), when any.
    pub fn next_pending(&self) -> Option<GitOpsPermit> {
        self.pending.first().cloned()
    }

    /// Removes a pending permit and records its terminal result.
    pub fn complete(
        &mut self,
        permit: &GitOpsPermit,
        record: PullPermitExecutionRecord,
        now: Timestamp,
    ) {
        self.pending
            .retain(|pending| pending.permit_id != permit.permit_id);
        if !self
            .executed_permit_ids
            .iter()
            .any(|id| id == &permit.permit_id)
        {
            self.executed_permit_ids.push(permit.permit_id.clone());
        }
        self.results.push(record);
        self.trim_history();
        self.updated_at = Some(now);
    }

    /// Records a rejected permit id for idempotency/visibility? Rejections
    /// are answered through the acknowledgement and do not enter the queue.
    pub fn guard(&self, permit: &GitOpsPermit) -> Result<(), NodError> {
        self.check_acceptance(permit)
    }

    fn trim_history(&mut self) {
        let executed_excess = self
            .executed_permit_ids
            .len()
            .saturating_sub(MAX_EXECUTED_PERMIT_IDS);
        if executed_excess > 0 {
            self.executed_permit_ids.drain(0..executed_excess);
        }
        let result_excess = self.results.len().saturating_sub(MAX_PERMIT_RESULTS);
        if result_excess > 0 {
            self.results.drain(0..result_excess);
        }
    }

    /// Builds the operator-facing status view.
    pub fn status(&self, enabled: bool) -> PullPermitStatus {
        PullPermitStatus {
            enabled,
            target_host: self.target_host.clone(),
            authority_epoch: self.authority_epoch,
            last_sequence: self.last_sequence,
            pending: self
                .pending
                .iter()
                .map(|permit| PullPermitPendingSummary {
                    permit_id: permit.permit_id.clone(),
                    sequence: permit.sequence,
                    action: permit.action,
                    plan_hash: permit.plan_hash.clone(),
                    target_host: permit.target_host.clone(),
                    expected_closure: permit.expected_closure.clone(),
                    authority_epoch: permit.authority_epoch,
                    issued_at: permit.issued_at,
                    expires_at: permit.expires_at,
                })
                .collect(),
            latest_result: self.results.last().cloned(),
            executed_count: self.executed_permit_ids.len(),
            local_rollback: LocalRollbackStatusView::default(),
            boot_assessment: BootAssessmentStatus::default(),
            updated_at: self.updated_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::NodeId;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn permit(keypair: &NodeKeypair) -> GitOpsPermit {
        let now = from_unix_secs(1_700_000_000);
        GitOpsPermit {
            permit_id: "permit-1".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target-a".into(),
            action: GitOpsPullAction::Switch,
            expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-target"),
            expected_closure_digest: "a".repeat(64),
            store_sources: vec![StoreClosureSource {
                node_id: NodeId::parse_hex(&"1".repeat(64)).unwrap(),
                source_ticket: "nod-iroh:v1:ticket".into(),
            }],
            release_authorization: None,
            authority_epoch: 1,
            sequence: 1,
            tenant: Some("vm".into()),
            trust_domain: Some("default".into()),
            issued_at: now,
            expires_at: now + chrono::Duration::seconds(60),
            nonce: Nonce::from_bytes([9; 32]),
            signer: keypair.node_id(),
            signature: Signature::from_bytes([0; 64]),
        }
    }

    fn err_code(result: Result<(), NodError>) -> Option<String> {
        match result {
            Err(NodError::GitOps { code, .. }) => Some(code),
            _ => None,
        }
    }

    #[test]
    fn permit_without_release_authorization_keeps_v2_signing_bytes() {
        let keypair = key(1);
        let mut signed = permit(&keypair);
        signed.sign(&keypair).unwrap();
        let bytes = signed.signing_bytes().unwrap();
        let text = String::from_utf8(bytes).unwrap();
        assert!(!text.contains("release_authorization"), "{text}");
        let json = serde_json::to_string(&signed).unwrap();
        assert!(!json.contains("release_authorization"), "{json}");
        signed.verify(from_unix_secs(1_700_000_010)).unwrap();
    }

    #[test]
    fn permit_sign_verify_rejects_tamper_and_expiry() {
        let keypair = key(1);
        let mut signed = permit(&keypair);
        signed.sign(&keypair).unwrap();
        let now = from_unix_secs(1_700_000_010);
        signed.verify(now).unwrap();
        let mut tampered = signed.clone();
        tampered.target_host = "target-b".into();
        assert_eq!(
            err_code(tampered.verify(now)).as_deref(),
            Some("gitops.permit_signature")
        );
        assert_eq!(
            err_code(signed.verify(from_unix_secs(1_700_000_060))).as_deref(),
            Some("gitops.permit_expired")
        );
    }

    #[test]
    fn permit_v2_requires_closure_digest_and_bounded_store_sources() {
        let keypair = key(1);
        let base = permit(&keypair);

        let mut no_digest = base.clone();
        no_digest.expected_closure_digest.clear();
        assert_eq!(
            err_code(no_digest.validate_fields()).as_deref(),
            Some("gitops.permit_invalid")
        );

        let mut no_sources = base.clone();
        no_sources.store_sources.clear();
        assert!(matches!(
            no_sources.validate_fields(),
            Err(NodError::GitOps { ref code, ref detail })
                if code == "gitops.permit_invalid" && detail.contains("store source")
        ));

        let mut too_many = base.clone();
        for index in 0..MAX_PERMIT_STORE_SOURCES {
            too_many.store_sources.push(StoreClosureSource {
                node_id: NodeKeypair::from_secret_bytes([(index + 2) as u8; 32]).node_id(),
                source_ticket: format!("nod-iroh:v1:ticket-{index}"),
            });
        }
        assert_eq!(
            err_code(too_many.validate_fields()).as_deref(),
            Some("gitops.permit_invalid")
        );

        let mut bad_ticket = base.clone();
        bad_ticket.store_sources[0].source_ticket = " ticket ".into();
        assert_eq!(
            err_code(bad_ticket.validate_fields()).as_deref(),
            Some("gitops.permit_invalid")
        );

        // Rollback permits may omit digest/sources for legacy profile-only rollback.
        let mut rollback = base;
        rollback.action = GitOpsPullAction::Rollback;
        rollback.expected_closure.clear();
        rollback.expected_closure_digest.clear();
        rollback.store_sources.clear();
        rollback.validate_fields().unwrap();
    }

    #[test]
    fn pull_state_v2_documents_without_new_optional_fields_stay_readable() {
        assert_eq!(PULL_PERMIT_STATE_SCHEMA_VERSION, 2);
        let state: PullPermitState = serde_json::from_str(
            r#"{
              "schema_version": 2,
              "target_host": "target-a",
              "authority_epoch": 1,
              "last_sequence": 1,
              "pending": [],
              "executed_permit_ids": ["p-1"],
              "results": [{
                "permit_id": "p-1",
                "sequence": 1,
                "action": "switch",
                "authority_epoch": 1,
                "plan_hash": "sha256:plan",
                "target_host": "target-a",
                "expected_closure": "/nix/store/old",
                "status": "failed",
                "stage": "health",
                "health": {"verdict": "degraded", "problems": ["podman-web.service"]},
                "finished_at": "2026-12-31T00:00:00Z",
                "duration_ms": 5
              }],
              "updated_at": "2026-12-31T00:00:00Z"
            }"#,
        )
        .expect("v2 state without ADR-098 optional fields deserializes");
        state.validate().unwrap();
        let record = &state.results[0];
        assert!(record.findings.is_empty());
        assert!(record.local_rollback.is_none());
        assert_eq!(
            record.health,
            Some(HealthVerdict::Degraded {
                problems: vec!["podman-web.service".into()]
            })
        );
        let status = state.status(true);
        assert!(!status.local_rollback.enabled);
        assert!(status.local_rollback.outcomes.is_empty());
    }

    #[test]
    fn pull_permit_state_v2_rejects_old_schema_documents() {
        let state = PullPermitState::new("target-a");
        assert_eq!(state.schema_version, PULL_PERMIT_STATE_SCHEMA_VERSION);
        state.validate().unwrap();

        let mut old = state.clone();
        old.schema_version = 1;
        assert_eq!(
            err_code(old.validate()).as_deref(),
            Some("gitops.pull_state_invalid")
        );
        let mut future = state;
        future.schema_version = PULL_PERMIT_STATE_SCHEMA_VERSION + 1;
        assert_eq!(
            err_code(future.validate()).as_deref(),
            Some("gitops.pull_state_invalid")
        );
    }

    #[test]
    fn state_enforces_duplicate_epoch_and_sequence_monotonicity() {
        let keypair = key(1);
        let now = from_unix_secs(1_700_000_010);
        let mut state = PullPermitState::new("target-a");
        let mut first = permit(&keypair);
        first.sign(&keypair).unwrap();
        state.check_acceptance(&first).unwrap();
        state.accept(first.clone(), now);

        let duplicate = err_code(state.check_acceptance(&first));
        assert_eq!(duplicate.as_deref(), Some("gitops.permit_duplicate"));

        let mut stale_sequence = permit(&keypair);
        stale_sequence.permit_id = "permit-2".into();
        stale_sequence.sign(&keypair).unwrap();
        assert_eq!(
            err_code(state.check_acceptance(&stale_sequence)).as_deref(),
            Some("gitops.permit_stale_sequence")
        );

        let mut newer = permit(&keypair);
        newer.permit_id = "permit-3".into();
        newer.sequence = 2;
        newer.authority_epoch = 2;
        newer.sign(&keypair).unwrap();
        state.check_acceptance(&newer).unwrap();
        state.accept(newer, now);
        assert_eq!(state.authority_epoch, 2);
        assert_eq!(state.pending.len(), 1);
        assert!(state.executed_permit_ids.contains(&first.permit_id));
    }
}
