//! Private builder-side lease, fencing and result-replay state.
//!
//! Persisted write-ahead before acknowledgements/execution in owner-only
//! state (`0600`). Bounded lease/nonce/result history and monotonic authority
//! cursors reject duplicate/stale/expired work and support idempotent result
//! resend after restart.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::{AuthorityId, CampaignId, LeaseId, StepId};
use crate::build::error::BuildError;
use crate::build::lease::{check_lease_supersedes, lease_validity, BuildLease, LeaseValidity};
use crate::build::model::{BuildPlanHash, BuildStepResult, BuildStepResultStatus, GraphDigest};
use crate::identity::{NodeId, Nonce};
use crate::time::Timestamp;
use crate::trust::MAX_CLOCK_SKEW_SECS;

/// Supported builder private-state schema version.
pub const BUILD_BUILDER_STATE_SCHEMA_VERSION: u32 = 2;
/// Maximum retained lease entries (including completed replay entries).
pub const MAX_BUILDER_LEASE_HISTORY: usize = 512;
/// Maximum retained nonce replay guards.
pub const MAX_BUILDER_NONCE_HISTORY: usize = 4096;
/// Maximum retained completed results for idempotent resend.
pub const MAX_BUILDER_RESULT_HISTORY: usize = 512;

/// Local lifecycle status of an accepted lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuilderLeaseStatus {
    /// Accepted and queued locally, not executing yet.
    Queued,
    /// One or more steps are executing.
    Running,
    /// All steps completed with a signed result.
    Completed,
    /// Execution failed/cancelled/timed out.
    Failed,
    /// Cancelled by coordinator/campaign.
    Cancelled,
    /// Expired before completion.
    Expired,
}

impl BuilderLeaseStatus {
    /// Whether the lease consumes builder slots.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            BuilderLeaseStatus::Queued | BuilderLeaseStatus::Running
        )
    }

    /// Whether the lease is terminal.
    pub fn is_terminal(&self) -> bool {
        !self.is_active()
    }
}

/// Persisted accepted lease record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderLeaseEntry {
    /// Signed lease accepted by this builder.
    pub lease: BuildLease,
    /// Current local status.
    pub status: BuilderLeaseStatus,
    /// Acceptance time.
    pub accepted_at: Timestamp,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
    /// Highest progress sequence observed/reported.
    #[serde(default)]
    pub progress_seq: u64,
    /// Per-step terminal signed results, retained for idempotent resend.
    #[serde(default)]
    pub results: Vec<BuilderResultRecord>,
    /// Bounded detail/reason.
    #[serde(default)]
    pub detail: Option<String>,
}

/// One retained signed step result and coordinator acknowledgement state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderResultRecord {
    /// Signed terminal step result.
    pub result: BuildStepResult,
    /// Whether the coordinator acknowledged this result.
    #[serde(default)]
    pub acked: bool,
}

impl BuilderLeaseEntry {
    /// Total slots consumed by this lease's steps.
    pub fn requested_slots(&self) -> u32 {
        self.lease
            .steps
            .iter()
            .map(|step| step.requirements.slots)
            .fold(0u32, |sum, slots| sum.saturating_add(slots))
    }

    /// Whether the lease covers `step_id`.
    pub fn covers(&self, step_id: &StepId) -> bool {
        self.lease.steps.iter().any(|step| &step.step_id == step_id)
    }
}

/// Highest accepted authority epoch/sequence/fencing cursor per campaign.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderAuthorityCursor {
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Authority identity.
    pub authority_id: AuthorityId,
    /// Highest authority epoch accepted.
    pub authority_epoch: u64,
    /// Highest sequence accepted in that epoch.
    pub authority_sequence: u64,
    /// Highest fencing token accepted in that epoch.
    pub fencing_token: u64,
    /// Last update time.
    #[serde(default)]
    pub updated_at: Option<Timestamp>,
}

/// Bounded nonce replay guard entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderNonceEntry {
    /// Nonce value.
    pub nonce: Nonce,
    /// Expiry after which the nonce may be pruned.
    pub expires_at: Timestamp,
}

/// Complete persisted builder private state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildBuilderState {
    /// State schema version.
    pub schema_version: u32,
    /// Builder node identity (must match lease `builder_node_id`).
    pub builder_node_id: NodeId,
    /// Retained lease records, oldest first.
    #[serde(default)]
    pub leases: Vec<BuilderLeaseEntry>,
    /// Per-campaign authority/fencing cursors.
    #[serde(default)]
    pub cursors: BTreeMap<CampaignId, BuilderAuthorityCursor>,
    /// Bounded accepted message nonces.
    #[serde(default)]
    pub nonces: Vec<BuilderNonceEntry>,
    /// Results observed/resigned for replay detection keyed by lease/step/attempt.
    #[serde(default)]
    pub completed_results: Vec<CompletedResultDigest>,
}

/// Bounded digest of an already applied result for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CompletedResultDigest {
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Step identifier.
    pub step_id: StepId,
    /// Attempt number.
    pub attempt: u32,
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Result status.
    pub status: BuildStepResultStatus,
    /// Graph digest.
    pub graph_digest: GraphDigest,
    /// Plan hash, when present.
    #[serde(default)]
    pub plan_hash: Option<BuildPlanHash>,
    /// Completion time.
    pub completed_at: Timestamp,
}

/// Outcome of accepting a lease into local state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAcceptOutcome {
    /// Newly accepted.
    Applied,
    /// Exact duplicate of an already accepted/completed lease.
    Duplicate,
}

impl BuildBuilderState {
    /// Creates empty state for a builder identity.
    pub fn new(builder_node_id: NodeId) -> Self {
        Self {
            schema_version: BUILD_BUILDER_STATE_SCHEMA_VERSION,
            builder_node_id,
            leases: Vec::new(),
            cursors: BTreeMap::new(),
            nonces: Vec::new(),
            completed_results: Vec::new(),
        }
    }

    /// Validates schema, bounds, cursors and lease/result consistency.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_BUILDER_STATE_SCHEMA_VERSION {
            return Err(BuildError::StateInconsistent(format!(
                "unsupported builder state schema version {}",
                self.schema_version
            )));
        }
        if self.leases.len() > MAX_BUILDER_LEASE_HISTORY {
            return Err(BuildError::StateInconsistent(format!(
                "builder lease history exceeds {MAX_BUILDER_LEASE_HISTORY} entries"
            )));
        }
        if self.nonces.len() > MAX_BUILDER_NONCE_HISTORY {
            return Err(BuildError::StateInconsistent(format!(
                "builder nonce history exceeds {MAX_BUILDER_NONCE_HISTORY} entries"
            )));
        }
        if self.completed_results.len() > MAX_BUILDER_RESULT_HISTORY {
            return Err(BuildError::StateInconsistent(format!(
                "builder result history exceeds {MAX_BUILDER_RESULT_HISTORY} entries"
            )));
        }
        let mut lease_ids = std::collections::BTreeSet::new();
        for entry in &self.leases {
            if !lease_ids.insert(entry.lease.lease_id.as_str()) {
                return Err(BuildError::StateInconsistent(format!(
                    "duplicate lease `{}` in builder state",
                    entry.lease.lease_id
                )));
            }
            entry.lease.validate_fields()?;
            if entry.lease.builder_node_id != self.builder_node_id {
                return Err(BuildError::StateInconsistent(format!(
                    "lease `{}` targets another builder",
                    entry.lease.lease_id
                )));
            }
            let mut result_steps = std::collections::BTreeSet::new();
            for record in &entry.results {
                let result = &record.result;
                result.validate()?;
                if result.campaign_id != Some(entry.lease.campaign_id.clone()) {
                    return Err(BuildError::StateInconsistent(
                        "builder lease result campaign mismatch".into(),
                    ));
                }
                if !result_steps.insert(result.step_id.as_str()) {
                    return Err(BuildError::StateInconsistent(
                        "builder lease carries duplicate step results".into(),
                    ));
                }
            }
            if entry.status.is_terminal()
                && matches!(
                    entry.status,
                    BuilderLeaseStatus::Completed | BuilderLeaseStatus::Failed
                )
                && entry.results.len() < entry.lease.steps.len()
            {
                return Err(BuildError::StateInconsistent(
                    "terminal builder lease is missing its result(s)".into(),
                ));
            }
        }
        for (campaign, cursor) in &self.cursors {
            if campaign != &cursor.campaign_id {
                return Err(BuildError::StateInconsistent(
                    "builder cursor map key does not match campaign id".into(),
                ));
            }
            if cursor.authority_epoch == 0
                || cursor.authority_sequence == 0
                || cursor.fencing_token == 0
            {
                return Err(BuildError::StateInconsistent(
                    "builder cursor epoch/sequence/fencing must be greater than zero".into(),
                ));
            }
        }
        Ok(())
    }

    /// Finds a lease entry by id.
    pub fn lease(&self, lease_id: &LeaseId) -> Option<&BuilderLeaseEntry> {
        self.leases
            .iter()
            .find(|entry| &entry.lease.lease_id == lease_id)
    }

    fn lease_mut(&mut self, lease_id: &LeaseId) -> Result<&mut BuilderLeaseEntry, BuildError> {
        self.leases
            .iter_mut()
            .find(|entry| &entry.lease.lease_id == lease_id)
            .ok_or_else(|| BuildError::LeaseConflict(format!("unknown builder lease `{lease_id}`")))
    }

    /// Total slots consumed by active leases.
    pub fn active_slots(&self) -> u32 {
        self.leases
            .iter()
            .filter(|entry| entry.status.is_active())
            .map(BuilderLeaseEntry::requested_slots)
            .fold(0u32, |sum, slots| sum.saturating_add(slots))
    }

    /// Slots consumed by active leases from one coordinator.
    pub fn coordinator_active_slots(&self, coordinator_node_id: NodeId) -> u32 {
        self.leases
            .iter()
            .filter(|entry| entry.status.is_active())
            .filter(|entry| entry.lease.coordinator_node_id == coordinator_node_id)
            .map(BuilderLeaseEntry::requested_slots)
            .fold(0u32, |sum, slots| sum.saturating_add(slots))
    }

    /// Number of active leases.
    pub fn active_lease_count(&self) -> usize {
        self.leases
            .iter()
            .filter(|entry| entry.status.is_active())
            .count()
    }

    /// Whether a nonce was already accepted and has not expired.
    pub fn nonce_seen(&self, nonce: &Nonce, now: Timestamp) -> bool {
        self.nonces
            .iter()
            .any(|entry| &entry.nonce == nonce && now <= entry.expires_at)
    }

    fn record_nonce(&mut self, nonce: Nonce, expires_at: Timestamp, now: Timestamp) {
        self.prune(now);
        if !self
            .nonces
            .iter()
            .any(|entry| entry.nonce == nonce && now <= entry.expires_at)
        {
            self.nonces.push(BuilderNonceEntry { nonce, expires_at });
        }
        if self.nonces.len() > MAX_BUILDER_NONCE_HISTORY {
            let excess = self.nonces.len() - MAX_BUILDER_NONCE_HISTORY;
            self.nonces.drain(0..excess);
        }
    }

    /// Prunes expired nonce guards.
    pub fn prune(&mut self, now: Timestamp) {
        self.nonces.retain(|entry| now <= entry.expires_at);
    }

    /// Validates a lease against local state without mutating it.
    pub fn validate_lease_admission(
        &self,
        lease: &BuildLease,
        now: Timestamp,
    ) -> Result<LeaseAcceptOutcome, BuildError> {
        lease.verify(now)?;
        if lease.builder_node_id != self.builder_node_id {
            return Err(BuildError::LeaseConflict(format!(
                "lease `{}` targets builder {}, this node is {}",
                lease.lease_id, lease.builder_node_id, self.builder_node_id
            )));
        }
        if self.nonce_seen(&lease.nonce, now) {
            // Exact duplicate lease is idempotent; a new lease reusing the
            // nonce is a replay.
            return if self
                .lease(&lease.lease_id)
                .is_some_and(|entry| entry.lease == *lease)
            {
                Ok(LeaseAcceptOutcome::Duplicate)
            } else {
                Err(BuildError::LeaseConflict(
                    "build lease nonce was already used (replay)".into(),
                ))
            };
        }
        if let Some(existing) = self.lease(&lease.lease_id) {
            if existing.lease == *lease {
                return Ok(LeaseAcceptOutcome::Duplicate);
            }
            return Err(BuildError::LeaseConflict(format!(
                "lease id `{}` already exists with different fields",
                lease.lease_id
            )));
        }
        if let Some(cursor) = self.cursors.get(&lease.campaign_id) {
            check_lease_supersedes(
                lease,
                Some(&cursor.authority_id),
                cursor.authority_epoch,
                cursor.authority_sequence,
                cursor.fencing_token,
            )?;
        }
        Ok(LeaseAcceptOutcome::Applied)
    }

    /// Validates and records an accepted lease write-ahead, returning whether
    /// it was new or an idempotent duplicate.
    pub fn accept_lease(
        &mut self,
        lease: BuildLease,
        now: Timestamp,
    ) -> Result<LeaseAcceptOutcome, BuildError> {
        let outcome = self.validate_lease_admission(&lease, now)?;
        if outcome == LeaseAcceptOutcome::Duplicate {
            // Re-mark nonce expiry if needed, no status change.
            return Ok(outcome);
        }
        self.cursors.insert(
            lease.campaign_id.clone(),
            BuilderAuthorityCursor {
                campaign_id: lease.campaign_id.clone(),
                authority_id: lease.authority_id.clone(),
                authority_epoch: lease.authority_epoch,
                authority_sequence: lease.authority_sequence,
                fencing_token: lease.fencing_token,
                updated_at: Some(now),
            },
        );
        self.record_nonce(lease.nonce, lease.expires_at, now);
        self.leases.push(BuilderLeaseEntry {
            lease,
            status: BuilderLeaseStatus::Queued,
            accepted_at: now,
            updated_at: Some(now),
            progress_seq: 0,
            results: Vec::new(),
            detail: None,
        });
        self.prune_history();
        Ok(outcome)
    }

    /// Marks a queued lease running.
    pub fn mark_running(&mut self, lease_id: &LeaseId, now: Timestamp) -> Result<(), BuildError> {
        let entry = self.lease_mut(lease_id)?;
        match entry.status {
            BuilderLeaseStatus::Running => Ok(()),
            BuilderLeaseStatus::Queued => {
                entry.status = BuilderLeaseStatus::Running;
                entry.updated_at = Some(now);
                Ok(())
            }
            other => Err(BuildError::StateInconsistent(format!(
                "cannot start builder lease `{lease_id}` from status {other:?}"
            ))),
        }
    }

    /// Records monotonic progress and optionally updates the local lease
    /// expiry after coordinator renewal; stale sequences are rejected.
    pub fn record_progress(
        &mut self,
        lease_id: &LeaseId,
        fencing_token: u64,
        progress_seq: u64,
        renewed_expires_at: Option<Timestamp>,
        now: Timestamp,
    ) -> Result<(), BuildError> {
        let entry = self.lease_mut(lease_id)?;
        if entry.lease.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "progress for lease `{lease_id}` carries stale fencing token"
            )));
        }
        if progress_seq <= entry.progress_seq {
            return Err(BuildError::StaleFencing(format!(
                "progress sequence {progress_seq} is not newer than {}",
                entry.progress_seq
            )));
        }
        entry.progress_seq = progress_seq;
        if let Some(expires_at) = renewed_expires_at {
            if expires_at > entry.lease.expires_at {
                entry.lease.expires_at = expires_at;
            }
        }
        entry.updated_at = Some(now);
        Ok(())
    }

    /// Records a terminal per-step result for an active lease.
    pub fn complete_result(
        &mut self,
        result: BuildStepResult,
        now: Timestamp,
    ) -> Result<(), BuildError> {
        result.validate()?;
        let campaign_id = result.campaign_id.clone().ok_or_else(|| {
            BuildError::StateInconsistent("builder result requires campaign_id".into())
        })?;
        let lease_id = result.lease_id.clone().ok_or_else(|| {
            BuildError::StateInconsistent("builder result requires lease_id".into())
        })?;
        let step_id = result.step_id.clone();
        let attempt = result.attempt;
        let status = result.status;
        let graph_digest = result.graph_digest.clone();
        let plan_hash = result.plan_hash.clone();
        let completed_at = result.completed_at;

        let entry = self.lease_mut(&lease_id)?;
        if entry.lease.campaign_id != campaign_id {
            return Err(BuildError::StateInconsistent(
                "builder result campaign does not match lease".into(),
            ));
        }
        if !entry.covers(&step_id) {
            return Err(BuildError::LeaseConflict(format!(
                "builder lease `{lease_id}` does not cover step `{step_id}`"
            )));
        }
        if let Some(token) = result.fencing_token {
            if token != entry.lease.fencing_token {
                return Err(BuildError::StaleFencing(format!(
                    "result for lease `{lease_id}` carries stale fencing token {token}"
                )));
            }
        }
        if let Some(existing) = entry
            .results
            .iter()
            .find(|record| record.result.step_id == step_id)
        {
            if existing.result == result {
                return Ok(());
            }
            return Err(BuildError::OutputConflict(format!(
                "builder lease `{lease_id}` already has a conflicting result for step `{step_id}`"
            )));
        }
        if entry.status.is_terminal() {
            return Err(BuildError::StateInconsistent(format!(
                "builder lease `{lease_id}` is already terminal"
            )));
        }
        entry.results.push(BuilderResultRecord {
            result,
            acked: false,
        });
        let all_done = entry.lease.steps.iter().all(|step| {
            entry
                .results
                .iter()
                .any(|record| record.result.step_id == step.step_id)
        });
        if all_done {
            let any_cancelled = entry
                .results
                .iter()
                .any(|record| record.result.status == BuildStepResultStatus::Cancelled);
            let any_failed = entry.results.iter().any(|record| {
                matches!(
                    record.result.status,
                    BuildStepResultStatus::Failed | BuildStepResultStatus::TimedOut
                )
            });
            entry.status = if any_cancelled {
                BuilderLeaseStatus::Cancelled
            } else if any_failed {
                BuilderLeaseStatus::Failed
            } else {
                BuilderLeaseStatus::Completed
            };
        } else {
            entry.status = BuilderLeaseStatus::Running;
        }
        entry.updated_at = Some(now);
        self.completed_results.push(CompletedResultDigest {
            campaign_id,
            step_id,
            attempt,
            lease_id,
            status,
            graph_digest,
            plan_hash,
            completed_at,
        });
        if self.completed_results.len() > MAX_BUILDER_RESULT_HISTORY {
            let excess = self.completed_results.len() - MAX_BUILDER_RESULT_HISTORY;
            self.completed_results.drain(0..excess);
        }
        self.prune_history();
        Ok(())
    }

    /// Marks a lease cancelled locally (best effort stop).
    pub fn cancel_lease(
        &mut self,
        lease_id: &LeaseId,
        fencing_token: u64,
        now: Timestamp,
        detail: Option<String>,
    ) -> Result<(), BuildError> {
        let entry = self.lease_mut(lease_id)?;
        if entry.lease.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "cancel for lease `{lease_id}` carries stale fencing token"
            )));
        }
        if entry.status == BuilderLeaseStatus::Cancelled {
            return Ok(());
        }
        entry.status = BuilderLeaseStatus::Cancelled;
        entry.detail = detail;
        entry.updated_at = Some(now);
        Ok(())
    }

    /// Marks expired active leases expired; returns affected lease ids.
    pub fn expire_leases(
        &mut self,
        now: Timestamp,
        skew_secs: i64,
    ) -> Result<Vec<LeaseId>, BuildError> {
        let mut expired = Vec::new();
        for entry in &mut self.leases {
            if !entry.status.is_active() {
                continue;
            }
            if lease_validity(&entry.lease, now, skew_secs) == LeaseValidity::Expired {
                entry.status = BuilderLeaseStatus::Expired;
                entry.detail = Some("lease expired on builder".into());
                entry.updated_at = Some(now);
                expired.push(entry.lease.lease_id.clone());
            }
        }
        self.prune(now);
        Ok(expired)
    }

    /// Records that the coordinator acknowledged a retained step result.
    pub fn mark_result_acked(
        &mut self,
        lease_id: &LeaseId,
        step_id: &StepId,
        attempt: u32,
        fencing_token: u64,
        now: Timestamp,
    ) -> Result<(), BuildError> {
        let entry = self.lease_mut(lease_id)?;
        if entry.lease.fencing_token != fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "result ack for lease `{lease_id}` carries stale fencing token"
            )));
        }
        let record = entry
            .results
            .iter_mut()
            .find(|record| record.result.step_id == *step_id && record.result.attempt == attempt)
            .ok_or_else(|| {
                BuildError::LeaseConflict(format!(
                    "no retained result for step `{step_id}` attempt {attempt}"
                ))
            })?;
        record.acked = true;
        entry.updated_at = Some(now);
        Ok(())
    }

    /// Completed signed results not yet acknowledged by the coordinator.
    pub fn unacked_results(&self) -> Vec<BuildStepResult> {
        self.leases
            .iter()
            .flat_map(|entry| entry.results.iter())
            .filter(|record| !record.acked)
            .map(|record| record.result.clone())
            .collect()
    }

    /// Prunes oldest terminal entries beyond the history bound, keeping
    /// unacknowledged results until acknowledged.
    fn prune_history(&mut self) {
        while self.leases.len() > MAX_BUILDER_LEASE_HISTORY {
            let Some(index) = self.leases.iter().position(|entry| {
                entry.status.is_terminal() && entry.results.iter().all(|record| record.acked)
            }) else {
                break;
            };
            self.leases.remove(index);
        }
    }

    /// Verifies a signed result's fencing/authority fields against a lease.
    pub fn result_matches_lease(lease: &BuildLease, result: &BuildStepResult) -> bool {
        result.lease_id.as_ref() == Some(&lease.lease_id)
            && result.fencing_token == Some(lease.fencing_token)
            && result
                .authority_id
                .as_ref()
                .is_none_or(|id| id == &lease.authority_id)
            && result
                .authority_epoch
                .is_none_or(|epoch| epoch == lease.authority_epoch)
            && result
                .authority_sequence
                .is_none_or(|seq| seq == lease.authority_sequence)
    }

    /// Bounded skew helper constant re-export for worker configuration.
    pub fn default_skew_secs() -> i64 {
        MAX_CLOCK_SKEW_SECS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::ArtifactHash;
    use crate::build::descriptor::{BuildRequirements, VerificationMode};
    use crate::build::descriptor::{BuildSystemId, OutputName, StepId};
    use crate::build::lease::BuildLeaseStep;
    use crate::build::model::{
        ArtifactRef, BuildContentRef, BuildOutputEvidence, BuildProvenance, CanonicalDigest,
        VerificationRecord,
    };
    use crate::identity::NodeKeypair;
    use crate::time::from_unix_secs;
    use std::collections::BTreeMap;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn lease(coord: &NodeKeypair, builder: &NodeKeypair, token: u64, nonce: u8) -> BuildLease {
        let mut l = BuildLease {
            schema_version: crate::build::lease::BUILD_LEASE_SCHEMA_VERSION,
            lease_id: LeaseId::parse(&format!("lease-{token}")).unwrap(),
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            steps: vec![BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            }],
            input_refs: Vec::new(),
            verification: VerificationMode::TrustedBuilder,
            coordinator_node_id: coord.node_id(),
            builder_node_id: builder.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: token,
            fencing_token: token,
            nonce: Nonce::from_bytes([nonce; 32]),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_060),
            policy_constraints: BTreeMap::new(),
            tenant: None,
            trust_domain: None,
            graph_ref: None,
            signature: None,
        };
        l.sign(coord).unwrap();
        l
    }

    fn result(builder: &NodeKeypair, lease: &BuildLease) -> BuildStepResult {
        let graph_digest = lease.graph_digest.clone();
        let step_id = lease.steps[0].step_id.clone();
        let evidence = BuildOutputEvidence {
            output: OutputName::parse("out").unwrap(),
            reference: BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"out"),
                size_bytes: 3,
                artifact_id: Some("artifact-out".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: Vec::new(),
            }),
            canonical_digest: CanonicalDigest::sha256_hex(&"a".repeat(64)).unwrap(),
            provenance: BuildProvenance {
                step_id: step_id.clone(),
                graph_digest: graph_digest.clone(),
                builder_node_id: builder.node_id(),
                adapter_id: BuildSystemId::parse("test").unwrap(),
                action_digest: lease.steps[0].action_digest,
                input_digests: Vec::new(),
                lease_id: Some(lease.lease_id.clone()),
                fencing_token: Some(lease.fencing_token),
            },
            verification: VerificationRecord::verified(VerificationMode::TrustedBuilder),
            builder_signature: None,
        };
        let mut r = BuildStepResult::succeeded(
            graph_digest,
            step_id,
            1,
            builder.node_id(),
            vec![evidence],
            Default::default(),
        );
        r.campaign_id = Some(lease.campaign_id.clone());
        r.plan_hash = Some(lease.plan_hash.clone());
        r.lease_id = Some(lease.lease_id.clone());
        r.fencing_token = Some(lease.fencing_token);
        r.completed_at = from_unix_secs(1_700_000_010);
        r.sign(builder).unwrap();
        r
    }

    #[test]
    fn builder_state_accepts_rejects_replays_and_retains_unacked_results() {
        let coord = key(1);
        let builder = key(2);
        let mut state = BuildBuilderState::new(builder.node_id());
        let l1 = lease(&coord, &builder, 1, 1);
        let now = from_unix_secs(1_700_000_010);
        assert_eq!(
            state.accept_lease(l1.clone(), now).unwrap(),
            LeaseAcceptOutcome::Applied
        );
        assert_eq!(
            state.accept_lease(l1.clone(), now).unwrap(),
            LeaseAcceptOutcome::Duplicate
        );
        // Replay of nonce with new lease id is rejected.
        let replay = lease(&coord, &builder, 2, 1);
        assert!(state.accept_lease(replay, now).is_err());
        // Stale fencing rejected.
        let stale = lease(&coord, &builder, 1, 3);
        assert!(state.accept_lease(stale, now).is_err());
        assert_eq!(state.active_slots(), 1);

        state.mark_running(&l1.lease_id, now).unwrap();
        let r = result(&builder, &l1);
        state.complete_result(r.clone(), now).unwrap();
        assert_eq!(state.active_lease_count(), 0);
        assert_eq!(state.unacked_results(), vec![r.clone()]);
        state
            .mark_result_acked(&l1.lease_id, &l1.steps[0].step_id, 1, l1.fencing_token, now)
            .unwrap();
        assert!(state.unacked_results().is_empty());
        // Expiry of another lease.
        let l3 = lease(&coord, &builder, 3, 4);
        state.accept_lease(l3.clone(), now).unwrap();
        let expired = state
            .expire_leases(from_unix_secs(1_700_000_200), MAX_CLOCK_SKEW_SECS)
            .unwrap();
        assert_eq!(expired, vec![l3.lease_id]);
        state.validate().unwrap();
    }
}
