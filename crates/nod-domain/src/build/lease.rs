//! Signed, time-bounded per-step build leases and fencing validation.
//!
//! A `BuildLease` is an offer for one step or a bounded batch of steps. It
//! carries campaign/plan/graph identity, input digests, requirements,
//! verification mode, builder/coordinator identities, monotonic authority
//! epoch/sequence and fencing token, nonce, validity window, policy
//! constraints and an Ed25519 signature over canonical fields (excluding the
//! signature itself).

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactHash;
use crate::build::descriptor::{
    validate_open_metadata, AuthorityId, BuildRequirements, CampaignId, LeaseId, StepId,
    VerificationMode,
};
use crate::build::error::BuildError;
use crate::build::model::{
    validate_text, ArtifactRef, BuildContentRef, BuildPlanHash, CanonicalDigest, GraphDigest,
};
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::time::Timestamp;
use crate::trust::MAX_CLOCK_SKEW_SECS;

fn default_lease_attempt() -> u32 {
    1
}

/// Supported build lease schema version.
pub const BUILD_LEASE_SCHEMA_VERSION: u32 = 2;
/// Maximum steps in one lease/batch.
pub const MAX_LEASE_STEPS: usize = 1024;
/// Maximum input artifact refs in one lease.
pub const MAX_LEASE_INPUT_REFS: usize = 4096;
/// Maximum lease lifetime in seconds (7 days).
pub const MAX_LEASE_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// One step reference carried by a build lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeaseStep {
    /// Step identifier.
    pub step_id: StepId,
    /// Attempt number for this step (>= 1).
    #[serde(default = "default_lease_attempt")]
    pub attempt: u32,
    /// Canonical action digest the builder will execute.
    pub action_digest: ArtifactHash,
    /// Canonical input digests for the step (unordered set, sorted).
    #[serde(default)]
    pub input_digests: Vec<CanonicalDigest>,
    /// Semantic requirements for the step.
    pub requirements: BuildRequirements,
}

impl BuildLeaseStep {
    /// Normalizes unordered input digests and requirement sets.
    pub fn normalize(&mut self) {
        self.input_digests.sort();
        self.input_digests.dedup();
        self.requirements.normalize();
    }

    /// Validates step reference fields.
    pub fn validate(&self) -> Result<(), BuildError> {
        if self.attempt == 0 {
            return Err(BuildError::LeaseConflict(
                "lease step attempt must be greater than zero".into(),
            ));
        }
        self.requirements.validate()?;
        if self.input_digests.len() > 4096 {
            return Err(BuildError::LeaseConflict(
                "lease step exceeds input digest bounds".into(),
            ));
        }
        Ok(())
    }
}

/// Signed, time-bounded build assignment/offer for one step or batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLease {
    /// Lease schema version.
    pub schema_version: u32,
    /// Unique lease identifier.
    pub lease_id: LeaseId,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Deterministic plan hash the lease was issued for.
    pub plan_hash: BuildPlanHash,
    /// Graph digest the referenced steps belong to.
    pub graph_digest: GraphDigest,
    /// Ordered step references (batch order preserved; ids unique).
    pub steps: Vec<BuildLeaseStep>,
    /// Input content references required by the step(s) (unordered set).
    #[serde(default)]
    pub input_refs: Vec<BuildContentRef>,
    /// Verification mode required for outputs.
    pub verification: VerificationMode,
    /// Coordinator node identity issuing the lease.
    pub coordinator_node_id: NodeId,
    /// Builder node identity receiving the lease.
    pub builder_node_id: NodeId,
    /// Authority identity for the campaign.
    pub authority_id: AuthorityId,
    /// Monotonic campaign authority epoch (> 0).
    pub authority_epoch: u64,
    /// Monotonic authority sequence (> 0).
    pub authority_sequence: u64,
    /// Monotonic per-campaign/per-step fencing token (> 0).
    pub fencing_token: u64,
    /// Fresh replay-protection nonce.
    pub nonce: Nonce,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time (must be after `issued_at`).
    pub expires_at: Timestamp,
    /// Open bounded policy constraints (never secrets).
    #[serde(default)]
    pub policy_constraints: BTreeMap<String, String>,
    /// Tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Content-addressed graph document reference, when the graph is stored
    /// as an artifact instead of being embedded.
    #[serde(default)]
    pub graph_ref: Option<ArtifactRef>,
    /// Coordinator Ed25519 signature over canonical fields without this field.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildLease {
    /// Normalizes unordered lease collections while preserving step order.
    pub fn normalize(&mut self) {
        for step in &mut self.steps {
            step.normalize();
        }
        self.input_refs
            .iter_mut()
            .for_each(BuildContentRef::normalize);
        self.input_refs.sort();
        self.input_refs.dedup();
    }

    /// Validates structural fields, bounds and semantic combinations.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        if self.schema_version != BUILD_LEASE_SCHEMA_VERSION {
            return Err(BuildError::LeaseConflict(format!(
                "unsupported build lease schema version {}",
                self.schema_version
            )));
        }
        if self.steps.is_empty() || self.steps.len() > MAX_LEASE_STEPS {
            return Err(BuildError::LeaseConflict(format!(
                "build lease must reference 1..={MAX_LEASE_STEPS} steps"
            )));
        }
        let mut seen_steps = BTreeSet::new();
        for step in &self.steps {
            step.validate()?;
            if !seen_steps.insert(step.step_id.as_str()) {
                return Err(BuildError::LeaseConflict(format!(
                    "build lease references duplicate step `{}`",
                    step.step_id
                )));
            }
        }
        if self.input_refs.len() > MAX_LEASE_INPUT_REFS {
            return Err(BuildError::LeaseConflict(format!(
                "build lease exceeds {MAX_LEASE_INPUT_REFS} input refs"
            )));
        }
        for input in &self.input_refs {
            input.validate()?;
        }
        if self.authority_id.as_str().trim().is_empty() {
            return Err(BuildError::LeaseConflict(
                "build lease authority_id must not be empty".into(),
            ));
        }
        if self.authority_epoch == 0 {
            return Err(BuildError::LeaseConflict(
                "build lease authority_epoch must be greater than zero".into(),
            ));
        }
        if self.authority_sequence == 0 {
            return Err(BuildError::LeaseConflict(
                "build lease authority_sequence must be greater than zero".into(),
            ));
        }
        if self.fencing_token == 0 {
            return Err(BuildError::LeaseConflict(
                "build lease fencing_token must be greater than zero".into(),
            ));
        }
        if self.coordinator_node_id == self.builder_node_id {
            return Err(BuildError::LeaseConflict(
                "build lease coordinator and builder node ids must differ".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "build lease expires_at must be after issued_at".into(),
            ));
        }
        let ttl_secs = (self.expires_at - self.issued_at).num_seconds();
        if ttl_secs > MAX_LEASE_TTL_SECS {
            return Err(BuildError::LeaseConflict(format!(
                "build lease lifetime {ttl_secs}s exceeds {MAX_LEASE_TTL_SECS}s"
            )));
        }
        validate_open_metadata(&self.policy_constraints)?;
        if let Some(tenant) = &self.tenant {
            validate_text("tenant", tenant, 256)?;
        }
        if let Some(domain) = &self.trust_domain {
            validate_text("trust_domain", domain, 256)?;
        }
        if let Some(graph_ref) = &self.graph_ref {
            graph_ref.validate()?;
        }
        Ok(())
    }

    /// Canonical signing bytes: all fields except `signature`.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, BuildError> {
        crate::canonical::canonical_json_without_fields(self, &["signature"]).map_err(|error| {
            BuildError::LeaseConflict(format!("cannot canonicalize build lease: {error}"))
        })
    }

    /// Validates, normalizes and signs the lease with the coordinator keypair.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        if keypair.node_id() != self.coordinator_node_id {
            return Err(BuildError::LeaseConflict(
                "build lease coordinator_node_id does not match signing key".into(),
            ));
        }
        self.normalize();
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = Some(keypair.sign(&bytes));
        Ok(())
    }

    /// Verifies the coordinator signature against `coordinator_node_id`.
    pub fn verify_signature(&self) -> Result<(), BuildError> {
        let signature = self
            .signature
            .as_ref()
            .ok_or_else(|| BuildError::LeaseConflict("build lease signature is missing".into()))?;
        let bytes = self.signing_bytes()?;
        if !self.coordinator_node_id.verify(&bytes, signature) {
            return Err(BuildError::LeaseConflict(
                "build lease signature does not verify".into(),
            ));
        }
        Ok(())
    }

    /// Verifies structure, signature and validity window with the default
    /// bounded clock-skew tolerance.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.verify_with_skew(now, MAX_CLOCK_SKEW_SECS)
    }

    /// Verifies structure, signature and validity window at `now`, allowing
    /// bounded clock skew in seconds on both ends of the window.
    pub fn verify_with_skew(&self, now: Timestamp, skew_secs: i64) -> Result<(), BuildError> {
        if !(0..=MAX_CLOCK_SKEW_SECS).contains(&skew_secs) {
            return Err(BuildError::LeaseConflict(format!(
                "clock skew tolerance must be 0..={MAX_CLOCK_SKEW_SECS} seconds"
            )));
        }
        self.validate_fields()?;
        self.verify_signature()?;
        match lease_validity(self, now, skew_secs) {
            LeaseValidity::Valid => Ok(()),
            LeaseValidity::Expired => Err(BuildError::LeaseExpired(format!(
                "build lease `{}` expired at {}",
                self.lease_id, self.expires_at
            ))),
            LeaseValidity::NotYetValid => Err(BuildError::LeaseConflict(format!(
                "build lease `{}` is not yet valid (issued {})",
                self.lease_id, self.issued_at
            ))),
        }
    }

    /// Whether the lease is active at `now` with skew tolerance.
    pub fn is_active(&self, now: Timestamp, skew_secs: i64) -> bool {
        lease_validity(self, now, skew_secs) == LeaseValidity::Valid
    }

    /// Whether a result carrying `(epoch, sequence, fencing_token)` belongs to
    /// this lease.
    pub fn authorizes_result(
        &self,
        authority_id: &AuthorityId,
        authority_epoch: u64,
        authority_sequence: u64,
        fencing_token: u64,
        builder_node_id: NodeId,
    ) -> Result<(), BuildError> {
        if &self.authority_id != authority_id {
            return Err(BuildError::AuthorityLost(format!(
                "result authority `{authority_id}` does not match lease authority `{}`",
                self.authority_id
            )));
        }
        if authority_epoch != self.authority_epoch {
            return if authority_epoch < self.authority_epoch {
                Err(BuildError::StaleFencing(format!(
                    "stale authority epoch {authority_epoch} for lease epoch {}",
                    self.authority_epoch
                )))
            } else {
                Err(BuildError::AuthorityLost(format!(
                    "result authority epoch {authority_epoch} is ahead of lease epoch {}",
                    self.authority_epoch
                )))
            };
        }
        if authority_sequence != self.authority_sequence || fencing_token != self.fencing_token {
            return Err(BuildError::StaleFencing(format!(
                "fencing token/sequence mismatch for lease `{}`",
                self.lease_id
            )));
        }
        if builder_node_id != self.builder_node_id {
            return Err(BuildError::LeaseConflict(format!(
                "result builder `{builder_node_id}` does not match lease builder `{}`",
                self.builder_node_id
            )));
        }
        Ok(())
    }

    /// Remaining lease lifetime at `now`, clamped at zero.
    pub fn remaining_secs(&self, now: Timestamp) -> u64 {
        let delta = (self.expires_at - now).num_seconds();
        u64::try_from(delta.max(0)).unwrap_or(0)
    }
}

/// Validity window classification for a lease at a point in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseValidity {
    /// Within the validity window (with skew tolerance).
    Valid,
    /// Past `expires_at + skew`.
    Expired,
    /// Before `issued_at - skew`.
    NotYetValid,
}

/// Pure lease validity check with bounded clock-skew tolerance.
pub fn lease_validity(lease: &BuildLease, now: Timestamp, skew_secs: i64) -> LeaseValidity {
    let skew = chrono::Duration::seconds(skew_secs.max(0));
    if now < lease.issued_at - skew {
        return LeaseValidity::NotYetValid;
    }
    if now > lease.expires_at + skew {
        return LeaseValidity::Expired;
    }
    LeaseValidity::Valid
}

/// Validates that a new lease supersedes the current authority/sequence/fence.
///
/// Accepting a lease requires a strictly newer sequence and fencing token
/// within the same epoch, or a higher authority epoch. Stale authority epochs
/// return `AuthorityLost`; old sequences/tokens return `StaleFencing`.
pub fn check_lease_supersedes(
    lease: &BuildLease,
    current_authority: Option<&AuthorityId>,
    current_epoch: u64,
    current_sequence: u64,
    current_fencing_token: u64,
) -> Result<(), BuildError> {
    if let Some(current) = current_authority {
        if current != &lease.authority_id {
            return Err(BuildError::AuthorityLost(format!(
                "lease authority `{}` differs from current authority `{current}`",
                lease.authority_id
            )));
        }
    }
    if lease.authority_epoch < current_epoch {
        return Err(BuildError::AuthorityLost(format!(
            "lease authority epoch {} is older than current epoch {current_epoch}",
            lease.authority_epoch
        )));
    }
    if lease.authority_epoch > current_epoch {
        return Ok(());
    }
    if lease.authority_sequence <= current_sequence || lease.fencing_token <= current_fencing_token
    {
        return Err(BuildError::StaleFencing(format!(
            "lease `{}` does not advance sequence/fencing token (got {}/{}, current {current_sequence}/{current_fencing_token})",
            lease.lease_id, lease.authority_sequence, lease.fencing_token
        )));
    }
    Ok(())
}

/// Validates a result's authority/fencing fields against the active lease
/// identity without possessing the full lease.
pub fn check_result_fencing(
    authority_id: &AuthorityId,
    authority_epoch: u64,
    authority_sequence: u64,
    fencing_token: u64,
    expected: &BuildLeaseIdentity,
) -> Result<(), BuildError> {
    if authority_id != &expected.authority_id {
        return Err(BuildError::AuthorityLost(format!(
            "result authority `{authority_id}` does not match active authority `{}`",
            expected.authority_id
        )));
    }
    if authority_epoch < expected.authority_epoch {
        return Err(BuildError::StaleFencing(format!(
            "stale authority epoch {authority_epoch} (active {})",
            expected.authority_epoch
        )));
    }
    if authority_epoch > expected.authority_epoch {
        return Err(BuildError::AuthorityLost(format!(
            "result authority epoch {authority_epoch} differs from active epoch {}",
            expected.authority_epoch
        )));
    }
    if authority_sequence != expected.authority_sequence || fencing_token != expected.fencing_token
    {
        return Err(BuildError::StaleFencing(format!(
            "stale fencing token/sequence {authority_sequence}/{fencing_token}"
        )));
    }
    Ok(())
}

/// Active lease identity/fencing tuple used to validate results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeaseIdentity {
    /// Lease id.
    pub lease_id: LeaseId,
    /// Authority identity.
    pub authority_id: AuthorityId,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Fencing token.
    pub fencing_token: u64,
    /// Assigned builder node id.
    pub builder_node_id: NodeId,
}

impl BuildLeaseIdentity {
    /// Extracts the identity tuple from a lease.
    pub fn from_lease(lease: &BuildLease) -> Self {
        Self {
            lease_id: lease.lease_id.clone(),
            authority_id: lease.authority_id.clone(),
            authority_epoch: lease.authority_epoch,
            authority_sequence: lease.authority_sequence,
            fencing_token: lease.fencing_token,
            builder_node_id: lease.builder_node_id,
        }
    }
}

/// Validates bounded policy constraint text helper used by callers.
pub fn validate_policy_constraint(field: &str, value: &str) -> Result<(), BuildError> {
    validate_text(field, value, 1024)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build::descriptor::BuildRequirements;
    use crate::build::descriptor::{PlatformLabel, RebuildVerifiability};
    use crate::time::from_unix_secs;
    use crate::trust::MAX_CLOCK_SKEW_SECS;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn requirements() -> BuildRequirements {
        let mut req = BuildRequirements::for_platform(PlatformLabel::parse("linux").unwrap());
        req.features = vec![
            crate::build::descriptor::FeatureLabel::parse("kvm").unwrap(),
            crate::build::descriptor::FeatureLabel::parse("big-parallel").unwrap(),
        ];
        req.rebuild_verifiability = RebuildVerifiability::Comparable;
        req
    }

    fn sample_lease(coord: &NodeKeypair, builder: &NodeKeypair) -> BuildLease {
        BuildLease {
            schema_version: BUILD_LEASE_SCHEMA_VERSION,
            lease_id: LeaseId::parse("lease-1").unwrap(),
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            steps: vec![BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: ArtifactHash::of_bytes(b"action"),
                input_digests: vec![
                    CanonicalDigest::sha256_hex(&"c".repeat(64)).unwrap(),
                    CanonicalDigest::sha256_hex(&"d".repeat(64)).unwrap(),
                    CanonicalDigest::sha256_hex(&"c".repeat(64)).unwrap(),
                ],
                requirements: requirements(),
            }],
            input_refs: vec![BuildContentRef::Artifact(ArtifactRef {
                content_hash: ArtifactHash::of_bytes(b"input"),
                size_bytes: 5,
                artifact_id: Some("input-1".into()),
                native_locator: None,
                manifest_hash: None,
                source_ticket: None,
                signatures: vec!["sig-b".into(), "sig-a".into(), "sig-a".into()],
            })],
            verification: VerificationMode::RebuildVerify,
            coordinator_node_id: coord.node_id(),
            builder_node_id: builder.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 2,
            fencing_token: 3,
            nonce: Nonce::from_bytes([9; 32]),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_060),
            policy_constraints: BTreeMap::new(),
            tenant: None,
            trust_domain: None,
            graph_ref: None,
            signature: None,
        }
    }

    #[test]
    fn lease_signs_validates_and_detects_tamper_and_expiry() {
        let coord = key(1);
        let builder = key(2);
        let mut lease = sample_lease(&coord, &builder);
        assert!(lease.verify_signature().is_err());
        lease.sign(&coord).unwrap();
        let now = from_unix_secs(1_700_000_010);
        lease.verify(now).unwrap();
        lease.verify_with_skew(now, 0).unwrap();
        // Normalized unordered input refs/digests.
        match &lease.input_refs[0] {
            BuildContentRef::Artifact(artifact) => {
                assert_eq!(artifact.signatures, vec!["sig-a", "sig-b"])
            }
            other => panic!("expected artifact ref, got {other:?}"),
        }
        assert_eq!(
            lease.steps[0].requirements.features[0].as_str(),
            "big-parallel"
        );

        // Clock-skew tolerance around expiry.
        let expired_within_skew =
            from_unix_secs(1_700_000_060 + u64::try_from(MAX_CLOCK_SKEW_SECS).unwrap());
        assert_eq!(
            lease_validity(&lease, expired_within_skew, MAX_CLOCK_SKEW_SECS),
            LeaseValidity::Valid
        );
        let expired_beyond = from_unix_secs(1_700_000_061 + MAX_CLOCK_SKEW_SECS as u64);
        assert_eq!(
            lease_validity(&lease, expired_beyond, MAX_CLOCK_SKEW_SECS),
            LeaseValidity::Expired
        );
        assert!(matches!(
            lease.verify(expired_beyond),
            Err(BuildError::LeaseExpired(_))
        ));
        let before = from_unix_secs(1_700_000_000 - MAX_CLOCK_SKEW_SECS as u64 - 1);
        assert!(matches!(
            lease.verify(before),
            Err(BuildError::LeaseConflict(_))
        ));
        assert!(matches!(
            lease.verify_with_skew(now, MAX_CLOCK_SKEW_SECS + 1),
            Err(BuildError::LeaseConflict(_))
        ));

        // Tampering any signed field invalidates the signature.
        let mut tampered = lease.clone();
        tampered.authority_sequence = 9;
        assert!(matches!(
            tampered.verify_signature(),
            Err(BuildError::LeaseConflict(_))
        ));
        let mut tampered = lease;
        tampered.plan_hash = BuildPlanHash::from_hex(&"e".repeat(64)).unwrap();
        assert!(tampered.verify_signature().is_err());

        // Wrong signing key is rejected.
        let mut wrong = sample_lease(&coord, &builder);
        wrong.coordinator_node_id = key(3).node_id();
        assert!(wrong.sign(&coord).is_err());
        assert!(wrong.sign(&key(3)).is_ok());
    }

    #[test]
    fn lease_validation_rejects_malformed_fields_and_bad_lifetimes() {
        let coord = key(1);
        let builder = key(2);
        let mut lease = sample_lease(&coord, &builder);
        lease.sign(&coord).unwrap();
        lease.validate_fields().unwrap();

        let mut bad = lease.clone();
        bad.steps.clear();
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.fencing_token = 0;
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.authority_epoch = 0;
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.expires_at = bad.issued_at;
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.expires_at = bad.issued_at + chrono::Duration::seconds(MAX_LEASE_TTL_SECS + 1);
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.builder_node_id = bad.coordinator_node_id;
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.steps.push(bad.steps[0].clone());
        assert!(bad.validate_fields().is_err());
        let mut bad = lease.clone();
        bad.policy_constraints.insert("api_key".into(), "x".into());
        assert!(bad.validate_fields().is_err());
        let mut bad = lease;
        bad.schema_version = 99;
        assert!(bad.validate_fields().is_err());
    }

    #[test]
    fn fencing_acceptance_supersedes_and_result_matching() {
        let coord = key(1);
        let builder = key(2);
        let mut lease = sample_lease(&coord, &builder);
        lease.sign(&coord).unwrap();
        let authority = AuthorityId::parse("authority-1").unwrap();
        // First lease supersedes empty state (epoch 1 > 0).
        check_lease_supersedes(&lease, None, 0, 0, 0).unwrap();
        // Same epoch must advance sequence and token.
        check_lease_supersedes(&lease, Some(&authority), 1, 2, 3).ok();
        assert!(matches!(
            check_lease_supersedes(&lease, Some(&authority), 1, 2, 3),
            Err(BuildError::StaleFencing(_))
        ));
        assert!(matches!(
            check_lease_supersedes(&lease, Some(&authority), 1, 5, 3),
            Err(BuildError::StaleFencing(_))
        ));
        assert!(matches!(
            check_lease_supersedes(&lease, Some(&authority), 2, 0, 0),
            Err(BuildError::AuthorityLost(_))
        ));
        let other = AuthorityId::parse("authority-2").unwrap();
        assert!(matches!(
            check_lease_supersedes(&lease, Some(&other), 0, 0, 0),
            Err(BuildError::AuthorityLost(_))
        ));
        // New epoch advances even with lower sequence/fence (new authority epoch resets).
        check_lease_supersedes(&lease, Some(&authority), 0, 100, 100).ok();

        let identity = BuildLeaseIdentity::from_lease(&lease);
        check_result_fencing(&authority, 1, 2, 3, &identity).unwrap();
        assert!(matches!(
            check_result_fencing(&authority, 1, 2, 4, &identity),
            Err(BuildError::StaleFencing(_))
        ));
        assert!(matches!(
            check_result_fencing(&authority, 0, 2, 3, &identity),
            Err(BuildError::StaleFencing(_))
        ));
        assert!(matches!(
            check_result_fencing(&other, 1, 2, 3, &identity),
            Err(BuildError::AuthorityLost(_))
        ));
        lease
            .authorizes_result(&authority, 1, 2, 3, builder.node_id())
            .unwrap();
        assert!(matches!(
            lease.authorizes_result(&authority, 1, 2, 3, coord.node_id()),
            Err(BuildError::LeaseConflict(_))
        ));
        assert!(matches!(
            lease.authorizes_result(&authority, 1, 2, 4, builder.node_id()),
            Err(BuildError::StaleFencing(_))
        ));
        assert!(lease.remaining_secs(from_unix_secs(1_700_000_000)) > 0);
    }

    #[test]
    fn lease_supersede_and_authority_checks_reject_stale_epochs_tokens() {
        let coord = key(1);
        let builder = key(2);
        let mut lease = sample_lease(&coord, &builder);
        lease.sign(&coord).unwrap();
        let authority = AuthorityId::parse("authority-1").unwrap();
        check_lease_supersedes(&lease, Some(&authority), 1, 1, 2).unwrap();
        assert!(matches!(
            check_lease_supersedes(&lease, Some(&authority), 1, 2, 2),
            Err(BuildError::StaleFencing(_))
        ));
    }
}
