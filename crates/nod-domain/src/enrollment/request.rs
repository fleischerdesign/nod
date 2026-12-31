//! Version-1 wire request/response documents for remote enrollment.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::canonical::canonical_json_without_fields;
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::time::Timestamp;

use super::display::{DisplayCode, DisplayLabel};
use super::error::EnrollmentError;
use super::token::{
    timestamp_window_secs, EnrollmentTokenV1, CLOCK_SKEW_SECS, ENROLLMENT_RESPONSE_WINDOW_SECS,
    ENROLLMENT_TOKEN_SCHEMA_VERSION, MAX_REQUEST_WINDOW_SECS, MAX_TOKEN_JSON_BYTES,
    REQUEST_DOMAIN_PREFIX, RESPONSE_DOMAIN_PREFIX,
};

fn validate_hostname(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && value.len() <= 255 && !value.chars().any(char::is_control)
}

fn validate_binding(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
}

/// Version-1 enrollment request signed by the requesting node key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRequestV1 {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Complete signed token document.
    pub token: EnrollmentTokenV1,
    /// Requesting node id (must equal session peer key).
    pub node_id: NodeId,
    /// Claimed or bound hostname.
    pub hostname: String,
    /// Node labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Six-character human recognition code.
    pub display_code: DisplayCode,
    /// Printable human label.
    pub display_label: DisplayLabel,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Fresh per-attempt request nonce.
    pub nonce: Nonce,
    /// Request issue time.
    pub issued_at: Timestamp,
    /// Request expiry (window at most 3600s).
    pub expires_at: Timestamp,
    /// Node signature over the request domain bytes.
    pub signature: Signature,
}

impl EnrollmentRequestV1 {
    /// Validates request field bounds (step 1 of the check order). Token
    /// structural fields are validated later at step 3 so they surface as
    /// `enrollment.invalid_token`.
    pub fn validate_fields(&self) -> Result<(), EnrollmentError> {
        if self.schema_version != ENROLLMENT_TOKEN_SCHEMA_VERSION {
            return Err(EnrollmentError::InvalidRequest);
        }
        if !validate_hostname(&self.hostname)
            || !validate_binding(&self.tenant)
            || !validate_binding(&self.trust_domain)
        {
            return Err(EnrollmentError::InvalidRequest);
        }
        if self.labels.len() > 256
            || self
                .labels
                .iter()
                .any(|(key, value)| key.is_empty() || value.len() > 4096 || key.len() > 256)
        {
            return Err(EnrollmentError::InvalidRequest);
        }
        self.display_code.validate()?;
        self.display_label.validate()?;
        let window = timestamp_window_secs(self.issued_at, self.expires_at);
        if window <= 0 || window > MAX_REQUEST_WINDOW_SECS as i64 {
            return Err(EnrollmentError::InvalidRequest);
        }
        let size = self
            .token
            .canonical_size()
            .map_err(|_| EnrollmentError::InvalidRequest)?;
        if size > MAX_TOKEN_JSON_BYTES {
            return Err(EnrollmentError::InvalidRequest);
        }
        Ok(())
    }

    /// Domain-separated canonical signing bytes (excludes `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, EnrollmentError> {
        let body = canonical_json_without_fields(self, &["signature"])
            .map_err(|_| EnrollmentError::InvalidRequest)?;
        let mut bytes = Vec::with_capacity(REQUEST_DOMAIN_PREFIX.len() + body.len());
        bytes.extend_from_slice(REQUEST_DOMAIN_PREFIX);
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    /// Signs the request with the node identity key.
    pub fn sign(&mut self, node_key: &NodeKeypair) -> Result<(), EnrollmentError> {
        if self.node_id != node_key.node_id() {
            return Err(EnrollmentError::RequestSignatureInvalid);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = node_key.sign(&bytes);
        Ok(())
    }

    /// Verifies the request signature by `request.node_id`.
    pub fn verify_signature(&self) -> Result<(), EnrollmentError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(EnrollmentError::RequestSignatureInvalid);
        }
        Ok(())
    }

    /// Verifies the request time window with 60-second clock-skew tolerance.
    pub fn verify_time(&self, now: Timestamp) -> Result<(), EnrollmentError> {
        let skew = chrono::Duration::seconds(CLOCK_SKEW_SECS as i64);
        if now + skew < self.issued_at || now > self.expires_at + skew {
            return Err(EnrollmentError::RequestExpired);
        }
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), EnrollmentError> {
        self.verify_signature()?;
        self.verify_time(now)
    }
}

/// Enrollment response status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentResponseStatus {
    /// Device is active immediately (single-device token).
    Active,
    /// Device is pending operator acceptance (batch or re-enrollment).
    Pending,
}

/// Version-1 coordinator-signed enrollment response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentResponseV1 {
    /// Schema version (must be 1).
    pub schema_version: u32,
    /// Redeemed token id.
    pub token_id: String,
    /// Enrolled node id.
    pub node_id: NodeId,
    /// Signing coordinator node id.
    pub coordinator_node_id: NodeId,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Enrollment status.
    pub status: EnrollmentResponseStatus,
    /// Effective/assigned hostname.
    pub hostname: String,
    /// Echo for re-enrollment tokens.
    #[serde(default)]
    pub replaces_node_id: Option<NodeId>,
    /// First request time, stable across retries.
    pub first_seen_at: Timestamp,
    /// Present when status is active.
    #[serde(default)]
    pub enrolled_at: Option<Timestamp>,
    /// Present when status is pending.
    #[serde(default)]
    pub pending_expires_at: Option<Timestamp>,
    /// Response issue time.
    pub issued_at: Timestamp,
    /// Response validity expiry (`issued_at + 3600`).
    pub expires_at: Timestamp,
    /// Request nonce echo.
    pub nonce: Nonce,
    /// Coordinator signature over the response domain bytes.
    pub signature: Signature,
}

impl EnrollmentResponseV1 {
    /// Validates schema version, field bounds and status consistency.
    pub fn validate_fields(&self) -> Result<(), EnrollmentError> {
        if self.schema_version != ENROLLMENT_TOKEN_SCHEMA_VERSION {
            return Err(EnrollmentError::InvalidRequest);
        }
        let token_id_ok = !self.token_id.trim().is_empty()
            && self.token_id.len() <= 256
            && !self.token_id.chars().any(char::is_control);
        if !token_id_ok
            || !validate_hostname(&self.hostname)
            || !validate_binding(&self.tenant)
            || !validate_binding(&self.trust_domain)
        {
            return Err(EnrollmentError::InvalidRequest);
        }
        let window = timestamp_window_secs(self.issued_at, self.expires_at);
        if window != ENROLLMENT_RESPONSE_WINDOW_SECS as i64 {
            return Err(EnrollmentError::InvalidRequest);
        }
        match self.status {
            EnrollmentResponseStatus::Active => {
                if self.enrolled_at.is_none() || self.pending_expires_at.is_some() {
                    return Err(EnrollmentError::InvalidRequest);
                }
            }
            EnrollmentResponseStatus::Pending => {
                if self.pending_expires_at.is_none() || self.enrolled_at.is_some() {
                    return Err(EnrollmentError::InvalidRequest);
                }
            }
        }
        Ok(())
    }

    /// Domain-separated canonical signing bytes (excludes `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, EnrollmentError> {
        let body = canonical_json_without_fields(self, &["signature"])
            .map_err(|_| EnrollmentError::InvalidRequest)?;
        let mut bytes = Vec::with_capacity(RESPONSE_DOMAIN_PREFIX.len() + body.len());
        bytes.extend_from_slice(RESPONSE_DOMAIN_PREFIX);
        bytes.extend_from_slice(&body);
        Ok(bytes)
    }

    /// Signs the response with the coordinator key.
    pub fn sign(&mut self, coordinator_key: &NodeKeypair) -> Result<(), EnrollmentError> {
        if self.coordinator_node_id != coordinator_key.node_id() {
            return Err(EnrollmentError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        self.signature = coordinator_key.sign(&bytes);
        Ok(())
    }

    /// Verifies fields, coordinator pin, signature and expiry.
    pub fn verify(
        &self,
        expected_coordinator: &NodeId,
        now: Timestamp,
    ) -> Result<(), EnrollmentError> {
        self.validate_fields()?;
        if &self.coordinator_node_id != expected_coordinator {
            return Err(EnrollmentError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        if !self.coordinator_node_id.verify(&bytes, &self.signature) {
            return Err(EnrollmentError::TokenSignatureInvalid);
        }
        if now >= self.expires_at {
            return Err(EnrollmentError::TokenExpired);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::enrollment::token::TokenKind;
    use crate::identity::Nonce;
    use crate::time::{from_unix_secs, Timestamp};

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

    fn request(node: &NodeKeypair, coordinator: &NodeKeypair) -> EnrollmentRequestV1 {
        let mut request = EnrollmentRequestV1 {
            schema_version: 1,
            token: token(coordinator),
            node_id: node.node_id(),
            hostname: "device-1".into(),
            labels: BTreeMap::from([("region".into(), "eu".into())]),
            display_code: DisplayCode::parse("ABCDEF").unwrap(),
            display_label: DisplayLabel::parse("Device One").unwrap(),
            tenant: "acme".into(),
            trust_domain: "default".into(),
            nonce: Nonce::from_bytes([9; 32]),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_300),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(node).unwrap();
        request
    }

    #[test]
    fn request_and_response_domains_are_separated_and_validated() {
        let coordinator = key(1);
        let node = key(2);
        let request = request(&node, &coordinator);
        request.verify(now()).unwrap();
        assert_eq!(
            request.verify_time(from_unix_secs(1_700_000_361)),
            Err(EnrollmentError::RequestExpired)
        );
        assert_eq!(
            request.verify_time(from_unix_secs(1_699_999_939)),
            Err(EnrollmentError::RequestExpired)
        );
        assert_eq!(request.verify_time(from_unix_secs(1_699_999_940)), Ok(()));
        let mut tampered = request.clone();
        tampered.hostname = "other".into();
        assert_eq!(
            tampered.verify_signature(),
            Err(EnrollmentError::RequestSignatureInvalid)
        );

        let mut response = EnrollmentResponseV1 {
            schema_version: 1,
            token_id: request.token.token_id.clone(),
            node_id: node.node_id(),
            coordinator_node_id: coordinator.node_id(),
            tenant: "acme".into(),
            trust_domain: "default".into(),
            status: EnrollmentResponseStatus::Active,
            hostname: "device-1".into(),
            replaces_node_id: None,
            first_seen_at: now(),
            enrolled_at: Some(now()),
            pending_expires_at: None,
            issued_at: now(),
            expires_at: from_unix_secs(1_700_003_600),
            nonce: request.nonce,
            signature: Signature::from_bytes([0; 64]),
        };
        response.sign(&coordinator).unwrap();
        response.verify(&coordinator.node_id(), now()).unwrap();
        assert_eq!(
            response.verify(&key(3).node_id(), now()),
            Err(EnrollmentError::WrongCoordinator)
        );
        // A request signature must not verify as a response.
        let mut crossed = response.clone();
        crossed.signature = request.signature;
        assert_eq!(
            crossed.verify(&coordinator.node_id(), now()),
            Err(EnrollmentError::TokenSignatureInvalid)
        );
        let mut bad_status = response;
        bad_status.pending_expires_at = Some(now());
        assert_eq!(
            bad_status.validate_fields(),
            Err(EnrollmentError::InvalidRequest)
        );
    }
}
