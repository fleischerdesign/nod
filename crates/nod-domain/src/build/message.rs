//! Signed canonical build-graph-v2 protocol messages.
//!
//! Every message is strict (`deny_unknown_fields`), bounded, carries explicit
//! tenant/trust-domain bindings and an Ed25519 signature over canonical JSON
//! fields excluding the signature. These are pure domain values: transport
//! framing and authenticated-peer checks live in the protocol/application
//! adapters.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::build::descriptor::{
    AuthorityId, BuildSystemId, CampaignId, FeatureLabel, LeaseId, PlatformLabel, StepId,
    VerificationMode,
};
use crate::build::error::BuildError;
use crate::build::model::{validate_text, BuildPlanHash, GraphDigest};
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::time::Timestamp;
use crate::trust::MAX_CLOCK_SKEW_SECS;

/// Supported build-graph protocol message schema version.
pub const BUILD_MESSAGE_SCHEMA_VERSION: u32 = 2;
/// Maximum step ids in one cancellation.
pub const MAX_CANCEL_STEPS: usize = 1024;
/// Maximum open capability/feature lists on a claim.
pub const MAX_CLAIM_LABELS: usize = 64;

fn text(field: &str, value: &str, max: usize) -> Result<(), BuildError> {
    validate_text(field, value, max)
}

fn optional_text(field: &str, value: &Option<String>, max: usize) -> Result<(), BuildError> {
    if let Some(value) = value {
        if value.len() > max || value.chars().any(char::is_control) {
            return Err(BuildError::LeaseConflict(format!(
                "{field} exceeds {max} characters or contains control characters"
            )));
        }
    }
    Ok(())
}

fn check_schema(version: u32) -> Result<(), BuildError> {
    if version != BUILD_MESSAGE_SCHEMA_VERSION {
        return Err(BuildError::LeaseConflict(format!(
            "unsupported build message schema version {version}"
        )));
    }
    Ok(())
}

fn check_window(
    issued_at: Timestamp,
    expires_at: Timestamp,
    now: Timestamp,
    skew_secs: i64,
) -> Result<(), BuildError> {
    if !(0..=MAX_CLOCK_SKEW_SECS).contains(&skew_secs) {
        return Err(BuildError::LeaseConflict(format!(
            "clock skew tolerance must be 0..={MAX_CLOCK_SKEW_SECS} seconds"
        )));
    }
    if expires_at <= issued_at {
        return Err(BuildError::LeaseConflict(
            "build message expires_at must be after issued_at".into(),
        ));
    }
    let skew = chrono::Duration::seconds(skew_secs);
    if now < issued_at - skew {
        return Err(BuildError::LeaseConflict(
            "build message is not yet valid".into(),
        ));
    }
    if now > expires_at + skew {
        return Err(BuildError::LeaseExpired(
            "build message validity window elapsed".into(),
        ));
    }
    Ok(())
}

fn sign_message<T: Serialize>(
    value: &T,
    signer: NodeId,
    keypair: &NodeKeypair,
) -> Result<Signature, BuildError> {
    if keypair.node_id() != signer {
        return Err(BuildError::LeaseConflict(
            "build message signer does not match signing key".into(),
        ));
    }
    let bytes = crate::canonical::canonical_json_without_fields(value, &["signature"]).map_err(
        |error| BuildError::LeaseConflict(format!("cannot canonicalize build message: {error}")),
    )?;
    Ok(keypair.sign(&bytes))
}

fn verify_message<T: Serialize>(
    value: &T,
    signer: NodeId,
    signature: Option<&Signature>,
) -> Result<(), BuildError> {
    let signature = signature
        .ok_or_else(|| BuildError::LeaseConflict("build message signature is missing".into()))?;
    let bytes = crate::canonical::canonical_json_without_fields(value, &["signature"]).map_err(
        |error| BuildError::LeaseConflict(format!("cannot canonicalize build message: {error}")),
    )?;
    if !signer.verify(&bytes, signature) {
        return Err(BuildError::LeaseConflict(
            "build message signature does not verify".into(),
        ));
    }
    Ok(())
}

/// Acknowledgement that confirms queueing/acceptance, never completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildLeaseAck {
    /// Message schema version.
    pub schema_version: u32,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Builder node identity (signer).
    pub builder_node_id: NodeId,
    /// Lease fencing token echoed from the lease.
    pub fencing_token: u64,
    /// Campaign authority identity echoed from the lease.
    pub authority_id: AuthorityId,
    /// Authority epoch echoed from the lease.
    pub authority_epoch: u64,
    /// Authority sequence echoed from the lease.
    pub authority_sequence: u64,
    /// Whether the lease was accepted.
    pub accepted: bool,
    /// Whether the lease is now queued (accepted implies queued).
    pub queued: bool,
    /// Stable typed rejection code, when rejected.
    #[serde(default)]
    pub reason_code: Option<String>,
    /// Bounded human-readable rejection detail.
    #[serde(default)]
    pub reason: Option<String>,
    /// Extended expiry when a renewal request was granted.
    #[serde(default)]
    pub renewed_expires_at: Option<Timestamp>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Replay-protection nonce.
    pub nonce: Nonce,
    /// Builder Ed25519 signature over canonical fields excluding `signature`.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildLeaseAck {
    /// Validates structural fields and bounded values.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        check_schema(self.schema_version)?;
        if self.fencing_token == 0 || self.authority_epoch == 0 || self.authority_sequence == 0 {
            return Err(BuildError::LeaseConflict(
                "build lease ack fencing/epoch/sequence must be greater than zero".into(),
            ));
        }
        if self.queued && !self.accepted {
            return Err(BuildError::LeaseConflict(
                "queued build lease acknowledgement must be accepted".into(),
            ));
        }
        optional_text("reason_code", &self.reason_code, 128)?;
        optional_text("reason", &self.reason, 4096)?;
        optional_text("tenant", &self.tenant, 256)?;
        optional_text("trust_domain", &self.trust_domain, 256)?;
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "build lease ack expires_at must be after issued_at".into(),
            ));
        }
        if let Some(renewed) = self.renewed_expires_at {
            if renewed <= self.issued_at {
                return Err(BuildError::LeaseConflict(
                    "renewed_expires_at must be after issue time".into(),
                ));
            }
        }
        Ok(())
    }

    /// Signs the acknowledgement.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.signature = Some(sign_message(self, self.builder_node_id, keypair)?);
        Ok(())
    }

    /// Verifies structure, signature and validity window at `now`.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.verify_with_skew(now, MAX_CLOCK_SKEW_SECS)
    }

    /// Verifies structure, signature and validity window with bounded skew.
    pub fn verify_with_skew(&self, now: Timestamp, skew_secs: i64) -> Result<(), BuildError> {
        self.validate_fields()?;
        verify_message(self, self.builder_node_id, self.signature.as_ref())?;
        check_window(self.issued_at, self.expires_at, now, skew_secs)
    }
}

/// Builder pull-mode claim request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildClaim {
    /// Message schema version.
    pub schema_version: u32,
    /// Unique claim id.
    pub claim_id: String,
    /// Claiming builder node identity (signer).
    pub builder_node_id: NodeId,
    /// Locally available builder slots.
    pub available_slots: u32,
    /// Enabled adapters.
    pub adapters: Vec<BuildSystemId>,
    /// Supported platform labels.
    #[serde(default)]
    pub platforms: Vec<PlatformLabel>,
    /// Supported feature labels.
    #[serde(default)]
    pub features: Vec<FeatureLabel>,
    /// Supported verification modes.
    #[serde(default)]
    pub verification_modes: Vec<VerificationMode>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Replay-protection nonce.
    pub nonce: Nonce,
    /// Builder Ed25519 signature over canonical fields excluding `signature`.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildClaim {
    /// Validates fields and bounds.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        check_schema(self.schema_version)?;
        text("claim_id", &self.claim_id, 128)?;
        if self.available_slots == 0 || self.available_slots > 1024 {
            return Err(BuildError::LeaseConflict(
                "claim available_slots must be 1..=1024".into(),
            ));
        }
        if self.adapters.len() > MAX_CLAIM_LABELS
            || self.platforms.len() > MAX_CLAIM_LABELS
            || self.features.len() > MAX_CLAIM_LABELS
            || self.verification_modes.len() > MAX_CLAIM_LABELS
        {
            return Err(BuildError::LeaseConflict(format!(
                "claim lists exceed {MAX_CLAIM_LABELS} entries"
            )));
        }
        let mut seen_adapters = BTreeSet::new();
        for adapter in &self.adapters {
            if !seen_adapters.insert(adapter.as_str()) {
                return Err(BuildError::LeaseConflict(format!(
                    "claim contains duplicate adapter `{adapter}`"
                )));
            }
        }
        let mut seen_modes = BTreeSet::new();
        for mode in &self.verification_modes {
            if !seen_modes.insert(mode.as_str()) {
                return Err(BuildError::LeaseConflict(
                    "claim verification modes must be unique".into(),
                ));
            }
        }
        optional_text("tenant", &self.tenant, 256)?;
        optional_text("trust_domain", &self.trust_domain, 256)?;
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "claim expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the claim.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.signature = Some(sign_message(self, self.builder_node_id, keypair)?);
        Ok(())
    }

    /// Verifies structure, signature and validity window.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.validate_fields()?;
        verify_message(self, self.builder_node_id, self.signature.as_ref())?;
        check_window(self.issued_at, self.expires_at, now, MAX_CLOCK_SKEW_SECS)
    }
}

/// Coarse builder progress phase carried by `BuildProgress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BuildProgressPhase {
    /// Lease accepted and queued locally.
    Queued,
    /// Step execution started.
    Started,
    /// Periodic heartbeat / lease renewal request.
    Heartbeat,
    /// Step finishing/exporting outputs.
    Completing,
}

/// Builder progress/heartbeat and lease-renewal request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildProgress {
    /// Message schema version.
    pub schema_version: u32,
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Builder node identity (signer).
    pub builder_node_id: NodeId,
    /// Campaign authority identity.
    pub authority_id: AuthorityId,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Lease fencing token.
    pub fencing_token: u64,
    /// Monotonic per-lease progress sequence.
    pub progress_seq: u64,
    /// Progress phase.
    pub phase: BuildProgressPhase,
    /// Optional bounded percent complete.
    #[serde(default)]
    pub percent: Option<u8>,
    /// Whether the builder requests lease expiry extension.
    #[serde(default)]
    pub renew_requested: bool,
    /// Requested new expiry when `renew_requested` is set.
    #[serde(default)]
    pub requested_expires_at: Option<Timestamp>,
    /// Optional bounded detail (never secrets).
    #[serde(default)]
    pub detail: Option<String>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Replay-protection nonce.
    pub nonce: Nonce,
    /// Builder Ed25519 signature over canonical fields excluding `signature`.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildProgress {
    /// Validates fields and bounds.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        check_schema(self.schema_version)?;
        if self.authority_epoch == 0 || self.authority_sequence == 0 || self.fencing_token == 0 {
            return Err(BuildError::LeaseConflict(
                "progress epoch/sequence/fencing must be greater than zero".into(),
            ));
        }
        if self.progress_seq == 0 {
            return Err(BuildError::LeaseConflict(
                "progress sequence must be greater than zero".into(),
            ));
        }
        if self.percent.is_some_and(|percent| percent > 100) {
            return Err(BuildError::LeaseConflict(
                "progress percent must be 0..=100".into(),
            ));
        }
        if self.renew_requested != self.requested_expires_at.is_some() {
            return Err(BuildError::LeaseConflict(
                "progress renew_requested requires requested_expires_at".into(),
            ));
        }
        optional_text("detail", &self.detail, 4096)?;
        optional_text("tenant", &self.tenant, 256)?;
        optional_text("trust_domain", &self.trust_domain, 256)?;
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "progress expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the progress message.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.signature = Some(sign_message(self, self.builder_node_id, keypair)?);
        Ok(())
    }

    /// Verifies structure, signature and validity window.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.validate_fields()?;
        verify_message(self, self.builder_node_id, self.signature.as_ref())?;
        check_window(self.issued_at, self.expires_at, now, MAX_CLOCK_SKEW_SECS)
    }
}

/// Coordinator cancellation of an active lease/campaign step(s).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildCancel {
    /// Message schema version.
    pub schema_version: u32,
    /// Lease identifier.
    pub lease_id: LeaseId,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Covered step ids.
    pub step_ids: Vec<StepId>,
    /// Coordinator node identity (signer).
    pub coordinator_node_id: NodeId,
    /// Campaign authority identity.
    pub authority_id: AuthorityId,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Authority sequence.
    pub authority_sequence: u64,
    /// Lease fencing token.
    pub fencing_token: u64,
    /// Bounded cancellation reason.
    pub reason: String,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Replay-protection nonce.
    pub nonce: Nonce,
    /// Coordinator Ed25519 signature over canonical fields excluding `signature`.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildCancel {
    /// Validates fields and bounds.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        check_schema(self.schema_version)?;
        if self.authority_epoch == 0 || self.authority_sequence == 0 || self.fencing_token == 0 {
            return Err(BuildError::LeaseConflict(
                "cancel epoch/sequence/fencing must be greater than zero".into(),
            ));
        }
        if self.step_ids.is_empty() || self.step_ids.len() > MAX_CANCEL_STEPS {
            return Err(BuildError::LeaseConflict(format!(
                "cancel must reference 1..={MAX_CANCEL_STEPS} step ids"
            )));
        }
        let mut seen = BTreeSet::new();
        for step in &self.step_ids {
            if !seen.insert(step.as_str()) {
                return Err(BuildError::LeaseConflict(format!(
                    "cancel contains duplicate step `{step}`"
                )));
            }
        }
        text("cancel reason", &self.reason, 4096)?;
        optional_text("tenant", &self.tenant, 256)?;
        optional_text("trust_domain", &self.trust_domain, 256)?;
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "cancel expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the cancellation.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.signature = Some(sign_message(self, self.coordinator_node_id, keypair)?);
        Ok(())
    }

    /// Verifies structure, signature and validity window.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.validate_fields()?;
        verify_message(self, self.coordinator_node_id, self.signature.as_ref())?;
        check_window(self.issued_at, self.expires_at, now, MAX_CLOCK_SKEW_SECS)
    }
}

/// Coordinator acknowledgement of a signed step result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildStepResultAck {
    /// Message schema version.
    pub schema_version: u32,
    /// Campaign identifier.
    pub campaign_id: CampaignId,
    /// Step identifier.
    pub step_id: StepId,
    /// Attempt number.
    pub attempt: u32,
    /// Lease identifier, when the result was executed under a lease.
    #[serde(default)]
    pub lease_id: Option<LeaseId>,
    /// Fencing token, when the result was executed under a lease.
    #[serde(default)]
    pub fencing_token: Option<u64>,
    /// Whether the result was accepted.
    pub accepted: bool,
    /// Whether the result was an idempotent duplicate.
    pub duplicate: bool,
    /// Ask the builder to keep output GC-root leases active until a later
    /// final acknowledgement for the same step (used while a RebuildVerify
    /// first result awaits independent confirmation).
    #[serde(default)]
    pub retain_outputs: bool,
    /// Stable rejection code, when rejected.
    #[serde(default)]
    pub code: Option<String>,
    /// Bounded human-readable rejection detail.
    #[serde(default)]
    pub message: Option<String>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Replay-protection nonce.
    pub nonce: Nonce,
    /// Coordinator node identity (signer).
    pub coordinator_node_id: NodeId,
    /// Coordinator Ed25519 signature over canonical fields excluding `signature`.
    #[serde(default)]
    pub signature: Option<Signature>,
}

impl BuildStepResultAck {
    /// Validates fields and bounds.
    pub fn validate_fields(&self) -> Result<(), BuildError> {
        check_schema(self.schema_version)?;
        if self.attempt == 0 {
            return Err(BuildError::LeaseConflict(
                "result ack attempt must be greater than zero".into(),
            ));
        }
        if self.duplicate && !self.accepted {
            return Err(BuildError::LeaseConflict(
                "duplicate result acknowledgement must be accepted".into(),
            ));
        }
        optional_text("code", &self.code, 128)?;
        optional_text("message", &self.message, 4096)?;
        optional_text("tenant", &self.tenant, 256)?;
        optional_text("trust_domain", &self.trust_domain, 256)?;
        if self.expires_at <= self.issued_at {
            return Err(BuildError::LeaseConflict(
                "result ack expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the acknowledgement.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), BuildError> {
        self.validate_fields()?;
        self.signature = Some(sign_message(self, self.coordinator_node_id, keypair)?);
        Ok(())
    }

    /// Verifies structure, signature and validity window.
    pub fn verify(&self, now: Timestamp) -> Result<(), BuildError> {
        self.validate_fields()?;
        verify_message(self, self.coordinator_node_id, self.signature.as_ref())?;
        check_window(self.issued_at, self.expires_at, now, MAX_CLOCK_SKEW_SECS)
    }
}

/// Claim response payload (a signed lease or typed refusal handled by the
/// transport layer). Used by status APIs without duplicating message shapes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildClaimStatus {
    /// Campaign identifier the claim related to, when known.
    #[serde(default)]
    pub campaign_id: Option<CampaignId>,
    /// Plan hash, when known.
    #[serde(default)]
    pub plan_hash: Option<BuildPlanHash>,
    /// Graph digest, when known.
    #[serde(default)]
    pub graph_digest: Option<GraphDigest>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    #[test]
    fn ack_claim_progress_cancel_and_result_ack_sign_and_reject_tamper() {
        let coord = key(1);
        let builder = key(2);
        let now = from_unix_secs(1_700_000_000);
        let expires = from_unix_secs(1_700_000_120);

        let mut ack = BuildLeaseAck {
            schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            lease_id: LeaseId::parse("lease-1").unwrap(),
            builder_node_id: builder.node_id(),
            fencing_token: 3,
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 2,
            accepted: true,
            queued: true,
            reason_code: None,
            reason: None,
            renewed_expires_at: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now,
            expires_at: expires,
            nonce: Nonce::from_bytes([1; 32]),
            signature: None,
        };
        ack.sign(&builder).unwrap();
        ack.verify(from_unix_secs(1_700_000_010)).unwrap();
        let mut tampered = ack.clone();
        tampered.accepted = false;
        assert!(tampered.verify(now).is_err());
        ack.sign(&builder).unwrap();

        let mut claim = BuildClaim {
            schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
            claim_id: "claim-1".into(),
            builder_node_id: builder.node_id(),
            available_slots: 2,
            adapters: vec![BuildSystemId::parse("test").unwrap()],
            platforms: vec![PlatformLabel::parse("linux").unwrap()],
            features: vec![FeatureLabel::parse("kvm").unwrap()],
            verification_modes: vec![VerificationMode::TrustedBuilder],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now,
            expires_at: expires,
            nonce: Nonce::from_bytes([2; 32]),
            signature: None,
        };
        claim.sign(&builder).unwrap();
        claim.verify(now).unwrap();
        let mut expired = claim.clone();
        expired.expires_at = now;
        assert!(expired.validate_fields().is_err());

        let mut progress = BuildProgress {
            schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
            lease_id: LeaseId::parse("lease-1").unwrap(),
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            builder_node_id: builder.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 2,
            fencing_token: 3,
            progress_seq: 1,
            phase: BuildProgressPhase::Heartbeat,
            percent: Some(50),
            renew_requested: true,
            requested_expires_at: Some(from_unix_secs(1_700_000_180)),
            detail: None,
            tenant: None,
            trust_domain: None,
            issued_at: now,
            expires_at: expires,
            nonce: Nonce::from_bytes([3; 32]),
            signature: None,
        };
        progress.sign(&builder).unwrap();
        progress.verify(now).unwrap();

        let mut cancel = BuildCancel {
            schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
            lease_id: LeaseId::parse("lease-1").unwrap(),
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            step_ids: vec![StepId::parse("leaf").unwrap()],
            coordinator_node_id: coord.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 2,
            fencing_token: 3,
            reason: "operator cancelled".into(),
            tenant: None,
            trust_domain: None,
            issued_at: now,
            expires_at: expires,
            nonce: Nonce::from_bytes([4; 32]),
            signature: None,
        };
        cancel.sign(&coord).unwrap();
        cancel.verify(now).unwrap();

        let mut result_ack = BuildStepResultAck {
            schema_version: BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: CampaignId::parse("campaign-1").unwrap(),
            step_id: StepId::parse("leaf").unwrap(),
            attempt: 1,
            lease_id: Some(LeaseId::parse("lease-1").unwrap()),
            fencing_token: Some(3),
            accepted: true,
            duplicate: false,
            retain_outputs: false,
            code: None,
            message: None,
            tenant: None,
            trust_domain: None,
            issued_at: now,
            expires_at: expires,
            nonce: Nonce::from_bytes([5; 32]),
            coordinator_node_id: coord.node_id(),
            signature: None,
        };
        result_ack.sign(&coord).unwrap();
        result_ack.verify(now).unwrap();
        let mut bad = result_ack;
        bad.duplicate = true;
        assert!(bad.validate_fields().is_ok());
        // Duplicate ack accepted is allowed; duplicate+not accepted rejected.
        bad.accepted = false;
        assert!(bad.validate_fields().is_err());
    }
}
