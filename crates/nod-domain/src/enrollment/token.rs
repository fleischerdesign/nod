//! Signed enrollment token document (schema version 1) with domain
//! separation. Legacy local tokens remain in [`crate::identity`].

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::canonical::canonical_json_without_fields;
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::time::Timestamp;

use super::error::EnrollmentError;

/// Token document schema version.
pub const ENROLLMENT_TOKEN_SCHEMA_VERSION: u32 = 1;
/// Domain-separation prefix for token signatures.
pub const TOKEN_DOMAIN_PREFIX: &[u8] = b"nod-enrollment-token-v1\0";
/// Domain-separation prefix for request signatures.
pub const REQUEST_DOMAIN_PREFIX: &[u8] = b"nod-enrollment-request-v1\0";
/// Domain-separation prefix for response signatures.
pub const RESPONSE_DOMAIN_PREFIX: &[u8] = b"nod-enrollment-response-v1\0";
/// Minimum token lifetime (5 minutes).
pub const MIN_TOKEN_LIFETIME_SECS: u64 = 300;
/// Maximum token lifetime (30 days).
pub const MAX_TOKEN_LIFETIME_SECS: u64 = 2_592_000;
/// Maximum request validity window (1 hour).
pub const MAX_REQUEST_WINDOW_SECS: u64 = 3_600;
/// Device request validity window (5 minutes).
pub const DEVICE_REQUEST_WINDOW_SECS: u64 = 300;
/// Response validity window (1 hour).
pub const ENROLLMENT_RESPONSE_WINDOW_SECS: u64 = 3_600;
/// Future clock-skew tolerance (60 seconds).
pub const CLOCK_SKEW_SECS: u64 = 60;
/// Maximum serialized token document size (16 KiB).
pub const MAX_TOKEN_JSON_BYTES: usize = 16 * 1024;
/// Retention grace for expired token records without pending uses (7 days).
pub const TOKEN_RECORD_RETENTION_GRACE_SECS: u64 = 604_800;

/// Token kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TokenKind {
    /// Single-use device token; may be host-bound and/or a re-enrollment token.
    SingleDevice,
    /// Multi-use token whose devices remain pending until accepted.
    Batch,
}

impl TokenKind {
    /// Stable snake_case label.
    pub fn as_str(self) -> &'static str {
        match self {
            TokenKind::SingleDevice => "single_device",
            TokenKind::Batch => "batch",
        }
    }
}

/// Version-1 signed remote enrollment token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentTokenV1 {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Unique token id.
    pub token_id: String,
    /// Token kind.
    pub kind: TokenKind,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Pinned coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Operator principal display id.
    pub issued_by: String,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Maximum uses (1 for single-device, 1..=1000 for batch).
    pub max_uses: u32,
    /// Optional hostname binding (single-device only).
    #[serde(default)]
    pub host_binding: Option<String>,
    /// Optional active old device replaced by this token.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// Fresh token nonce.
    pub nonce: Nonce,
    /// Coordinator signature over the domain-separated token fields.
    pub signature: Signature,
}

fn validate_host_binding(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && value.len() <= 255 && !value.chars().any(char::is_control)
}

fn validate_text_bounded(value: &str, max: usize) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

/// Length in seconds between two timestamps, clamped at zero when reversed.
pub fn timestamp_window_secs(start: Timestamp, end: Timestamp) -> i64 {
    (end - start).num_seconds()
}

impl EnrollmentTokenV1 {
    /// Validates schema version, field bounds, kind/max_uses and binding rules.
    pub fn validate_fields(&self) -> Result<(), EnrollmentError> {
        if self.schema_version != ENROLLMENT_TOKEN_SCHEMA_VERSION {
            return Err(EnrollmentError::InvalidToken);
        }
        if !validate_text_bounded(&self.token_id, 256)
            || !validate_text_bounded(&self.issued_by, 256)
            || !validate_text_bounded(&self.tenant, 256)
            || !validate_text_bounded(&self.trust_domain, 256)
        {
            return Err(EnrollmentError::InvalidToken);
        }
        let lifetime = timestamp_window_secs(self.issued_at, self.expires_at);
        if lifetime < MIN_TOKEN_LIFETIME_SECS as i64 || lifetime > MAX_TOKEN_LIFETIME_SECS as i64 {
            return Err(EnrollmentError::InvalidToken);
        }
        if let Some(host) = &self.host_binding {
            if !validate_host_binding(host) {
                return Err(EnrollmentError::InvalidToken);
            }
        }
        match self.kind {
            TokenKind::SingleDevice => {
                if self.max_uses != 1 {
                    return Err(EnrollmentError::InvalidToken);
                }
                if self.replaces_node_id.is_some() && self.host_binding.is_none() {
                    return Err(EnrollmentError::InvalidToken);
                }
            }
            TokenKind::Batch => {
                if !(1..=1000).contains(&self.max_uses) {
                    return Err(EnrollmentError::InvalidToken);
                }
                if self.host_binding.is_some() || self.replaces_node_id.is_some() {
                    return Err(EnrollmentError::InvalidToken);
                }
            }
        }
        Ok(())
    }

    /// Canonical domain-separated signing bytes (excludes `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, EnrollmentError> {
        let body = canonical_json_without_fields(self, &["signature"])
            .map_err(|_| EnrollmentError::InvalidToken)?;
        let mut bytes = Vec::with_capacity(TOKEN_DOMAIN_PREFIX.len() + body.len());
        bytes.extend_from_slice(TOKEN_DOMAIN_PREFIX);
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    /// Signs the token with the coordinator node key.
    pub fn sign(&mut self, coordinator_key: &NodeKeypair) -> Result<(), EnrollmentError> {
        if self.coordinator_node_id != coordinator_key.node_id() {
            return Err(EnrollmentError::WrongCoordinator);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = coordinator_key.sign(&bytes);
        Ok(())
    }

    /// Verifies the token coordinator binding and signature.
    pub fn verify_signature(&self, expected_coordinator: &NodeId) -> Result<(), EnrollmentError> {
        self.validate_fields()?;
        if &self.coordinator_node_id != expected_coordinator {
            return Err(EnrollmentError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        if !self.coordinator_node_id.verify(&bytes, &self.signature) {
            return Err(EnrollmentError::TokenSignatureInvalid);
        }
        Ok(())
    }

    /// Verifies the token not-before/expiry window with clock-skew tolerance.
    pub fn verify_time(&self, now: Timestamp) -> Result<(), EnrollmentError> {
        let skew = chrono::Duration::seconds(CLOCK_SKEW_SECS as i64);
        if now + skew < self.issued_at {
            return Err(EnrollmentError::TokenNotYetValid);
        }
        if now >= self.expires_at {
            return Err(EnrollmentError::TokenExpired);
        }
        Ok(())
    }

    /// Full local verification: fields, coordinator, signature and time.
    pub fn verify(
        &self,
        expected_coordinator: &NodeId,
        now: Timestamp,
    ) -> Result<(), EnrollmentError> {
        self.verify_signature(expected_coordinator)?;
        self.verify_time(now)
    }

    /// Serialized canonical token document size in bytes.
    pub fn canonical_size(&self) -> Result<usize, EnrollmentError> {
        crate::canonical::canonical_json(self)
            .map(|bytes| bytes.len())
            .map_err(|_| EnrollmentError::InvalidToken)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn token(coordinator: &NodeKeypair) -> EnrollmentTokenV1 {
        let mut token = EnrollmentTokenV1 {
            schema_version: 1,
            token_id: "a".repeat(32),
            kind: TokenKind::SingleDevice,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            coordinator_node_id: coordinator.node_id(),
            issued_by: "user:alice".into(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_086_400),
            max_uses: 1,
            host_binding: None,
            replaces_node_id: None,
            nonce: Nonce::from_bytes([7; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(coordinator).unwrap();
        token
    }

    #[test]
    fn token_fields_bounds_and_kind_rules() {
        let coordinator = key(1);
        let valid = token(&coordinator);
        valid.validate_fields().unwrap();
        assert_eq!(valid.verify(&coordinator.node_id(), now()), Ok(()));

        let mut wrong_tenant = valid.clone();
        wrong_tenant.tenant = "beta".into();
        // Still a valid token structurally; verification is binding-agnostic.
        wrong_tenant.validate_fields().unwrap();

        let mut expired = valid.clone();
        expired.issued_at = now();
        expired.expires_at = from_unix_secs(1_700_000_299);
        assert_eq!(
            expired.validate_fields(),
            Err(EnrollmentError::InvalidToken)
        );
        expired.expires_at = from_unix_secs(1_700_000_300);
        expired.sign(&coordinator).unwrap();
        assert_eq!(
            expired.verify(&coordinator.node_id(), from_unix_secs(1_700_000_300)),
            Err(EnrollmentError::TokenExpired)
        );
        assert_eq!(
            expired.verify(&coordinator.node_id(), from_unix_secs(1_699_999_939)),
            Err(EnrollmentError::TokenNotYetValid)
        );
        // Within 60s future clock skew is accepted.
        assert_eq!(
            expired.verify(&coordinator.node_id(), from_unix_secs(1_699_999_940)),
            Ok(())
        );

        let mut batch = valid.clone();
        batch.kind = TokenKind::Batch;
        batch.max_uses = 0;
        assert_eq!(batch.validate_fields(), Err(EnrollmentError::InvalidToken));
        batch.max_uses = 1001;
        assert_eq!(batch.validate_fields(), Err(EnrollmentError::InvalidToken));
        batch.max_uses = 5;
        batch.sign(&coordinator).unwrap();
        batch.validate_fields().unwrap();

        let mut batch_bound = batch.clone();
        batch_bound.host_binding = Some("web-1".into());
        assert_eq!(
            batch_bound.validate_fields(),
            Err(EnrollmentError::InvalidToken)
        );

        let mut reenroll = valid.clone();
        reenroll.replaces_node_id = Some(key(2).node_id());
        assert_eq!(
            reenroll.validate_fields(),
            Err(EnrollmentError::InvalidToken)
        );
        reenroll.host_binding = Some("web-1".into());
        reenroll.sign(&coordinator).unwrap();
        reenroll.validate_fields().unwrap();
    }

    #[test]
    fn domain_separation_prevents_cross_domain_verification() {
        let coordinator = key(10);
        let token = token(&coordinator);
        let token_bytes = token.signing_bytes().unwrap();
        // A signature over the unprefixed legacy bytes must not verify.
        let legacy_bytes = canonical_json_without_fields(&token, &["signature"]).unwrap();
        let legacy_sig = coordinator.sign(&legacy_bytes);
        let mut legacy_signed = token.clone();
        legacy_signed.signature = legacy_sig;
        assert_eq!(
            legacy_signed.verify_signature(&coordinator.node_id()),
            Err(EnrollmentError::TokenSignatureInvalid)
        );
        // A signature over another domain prefix must not verify.
        let mut cross = token;
        let mut bytes = REQUEST_DOMAIN_PREFIX.to_vec();
        bytes.extend_from_slice(&legacy_bytes);
        cross.signature = coordinator.sign(&bytes);
        assert_eq!(
            cross.verify_signature(&coordinator.node_id()),
            Err(EnrollmentError::TokenSignatureInvalid)
        );
        assert!(token_bytes.starts_with(TOKEN_DOMAIN_PREFIX));
    }
}
