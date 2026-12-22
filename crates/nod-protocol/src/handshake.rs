//! Mutual Ed25519 handshake with transcript binding and replay resistance.
//!
//! Protocol transcript:
//! 1. Initiator sends `NodeHello` (fresh nonce, deadline, identity/capability
//!    advertisement) signed over all fields except `signature`.
//! 2. Responder sends `NodeHelloAck` with its own fresh nonce, negotiated
//!    version/features/session parameters, the initiator hello digest and a
//!    signature over the ack fields.
//! 3. Initiator sends `HandshakeFinish` signed over both nonces and the ack
//!    digest, proving liveness and binding the session transcript.
//!
//! Callers additionally record `hello.nonce` in a bounded `ReplayGuard` until
//! `hello.deadline`; replayed hellos are rejected.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use nod_domain::canonical::{canonical_json, canonical_json_without_fields};
use nod_domain::capability::{CapabilityDescriptor, NodeLimits};
use nod_domain::identity::{NodeId, NodeKeypair, Nonce, Signature, TrustAnchors};
use nod_domain::time::Timestamp;

use crate::codec::SUPPORTED_PROTOCOL_VERSIONS;
use crate::error::ProtocolFailure;
use crate::semantics::{negotiate_features, negotiate_versions};

/// Handshake verification errors.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HandshakeError {
    /// Signature failed verification.
    #[error("invalid handshake signature")]
    InvalidSignature,
    /// Handshake deadline elapsed.
    #[error("handshake deadline elapsed")]
    Expired,
    /// No common protocol version.
    #[error("unsupported protocol version")]
    UnsupportedVersion,
    /// Required feature missing.
    #[error("required feature not negotiated: {0}")]
    MissingFeature(String),
    /// Tenant binding mismatch.
    #[error("tenant binding mismatch")]
    TenantMismatch,
    /// Trust-domain binding mismatch.
    #[error("trust-domain binding mismatch")]
    TrustDomainMismatch,
    /// Transcript fields do not bind together.
    #[error("handshake transcript mismatch: {0}")]
    TranscriptMismatch(String),
    /// Responder is not a configured trust anchor.
    #[error("responder is not a trust anchor")]
    UnknownAnchor,
    /// Structural validation failure.
    #[error("invalid handshake message: {0}")]
    InvalidMessage(String),
}

impl From<HandshakeError> for ProtocolFailure {
    fn from(error: HandshakeError) -> Self {
        match error {
            HandshakeError::Expired => ProtocolFailure::Timeout,
            HandshakeError::UnsupportedVersion => {
                ProtocolFailure::UnsupportedVersion(crate::codec::NODE_PROTOCOL_VERSION)
            }
            HandshakeError::MissingFeature(feature) => ProtocolFailure::MissingFeature(feature),
            other => ProtocolFailure::Handshake(other.to_string()),
        }
    }
}

fn digest_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Expected peer identity bindings for a handshake.
#[derive(Debug, Clone, Default)]
pub struct HandshakeExpectation {
    /// Trusted peer node ids (anchors). Default deny when empty.
    pub anchors: TrustAnchors,
    /// Expected tenant (`None` means no tenant; a present tenant is rejected).
    pub tenant: Option<String>,
    /// Expected trust domain (`None` means no trust domain).
    pub trust_domain: Option<String>,
    /// Features that must be negotiated.
    pub required_features: Vec<String>,
}

/// Session parameters negotiated by the handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionParameters {
    /// Heartbeat interval in seconds.
    pub heartbeat_interval_secs: u64,
    /// Idle timeout in seconds.
    pub idle_timeout_secs: u64,
    /// Maximum in-flight operations per peer.
    pub max_in_flight: u32,
}

impl SessionParameters {
    fn validate(&self) -> Result<(), HandshakeError> {
        if self.heartbeat_interval_secs == 0
            || self.idle_timeout_secs == 0
            || self.max_in_flight == 0
        {
            return Err(HandshakeError::InvalidMessage(
                "session parameters must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Initiator handshake hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeHello {
    /// Offered protocol versions.
    pub protocol_versions: Vec<u32>,
    /// Initiator node id.
    pub node_id: NodeId,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Node labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Advertised capability descriptors.
    #[serde(default)]
    pub capabilities: Vec<CapabilityDescriptor>,
    /// Offered protocol features.
    #[serde(default)]
    pub features: Vec<String>,
    /// Advertised node limits.
    #[serde(default)]
    pub limits: NodeLimits,
    /// Fresh initiator nonce.
    pub nonce: Nonce,
    /// Handshake deadline.
    pub deadline: Timestamp,
    /// Initiator signature over all hello fields except `signature`.
    pub signature: Signature,
}

impl NodeHello {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, HandshakeError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))
    }

    /// Digest of the complete canonical hello (including signature).
    pub fn digest(&self) -> Result<String, HandshakeError> {
        let bytes = canonical_json(self)
            .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))?;
        Ok(digest_bytes(&bytes))
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), HandshakeError> {
        if self.protocol_versions.is_empty() || self.protocol_versions.len() > 16 {
            return Err(HandshakeError::InvalidMessage(
                "protocol_versions must contain 1..=16 versions".into(),
            ));
        }
        let mut versions = BTreeSet::new();
        for version in &self.protocol_versions {
            if *version == 0 || !versions.insert(*version) {
                return Err(HandshakeError::InvalidMessage(
                    "protocol_versions must be non-zero and unique".into(),
                ));
            }
        }
        validate_binding("tenant", &self.tenant)?;
        validate_binding("trust_domain", &self.trust_domain)?;
        if self.labels.len() > 256
            || self
                .labels
                .keys()
                .any(|key| key.trim().is_empty() || key.len() > 128)
            || self.labels.values().any(|value| value.len() > 512)
        {
            return Err(HandshakeError::InvalidMessage(
                "labels exceed limits".into(),
            ));
        }
        if self.capabilities.len() > 256 {
            return Err(HandshakeError::InvalidMessage(
                "capabilities exceed 256 entries".into(),
            ));
        }
        let mut ids = BTreeSet::new();
        for capability in &self.capabilities {
            capability
                .validate()
                .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))?;
            if !ids.insert(capability.id.clone()) {
                return Err(HandshakeError::InvalidMessage(format!(
                    "duplicate capability {}",
                    capability.id
                )));
            }
        }
        validate_features(&self.features)?;
        Ok(())
    }

    /// Signs the hello with the initiator key.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), HandshakeError> {
        if self.node_id != keypair.node_id() {
            return Err(HandshakeError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = keypair.sign(&bytes);
        Ok(())
    }

    /// Verifies structural fields, signature, protocol intersection and deadline.
    pub fn verify(&self, now: Timestamp) -> Result<(), HandshakeError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(HandshakeError::InvalidSignature);
        }
        negotiate_versions(&self.protocol_versions, SUPPORTED_PROTOCOL_VERSIONS)
            .map_err(|_| HandshakeError::UnsupportedVersion)?;
        if now > self.deadline {
            return Err(HandshakeError::Expired);
        }
        Ok(())
    }
}

/// Responder handshake acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NodeHelloAck {
    /// Selected protocol version.
    pub protocol_version: u32,
    /// Responder node id.
    pub node_id: NodeId,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Responder labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Responder capabilities.
    #[serde(default)]
    pub capabilities: Vec<CapabilityDescriptor>,
    /// Negotiated features.
    #[serde(default)]
    pub features: Vec<String>,
    /// Responder limits.
    #[serde(default)]
    pub limits: NodeLimits,
    /// Fresh responder nonce.
    pub nonce: Nonce,
    /// Initiator nonce echoed for binding.
    pub initiator_nonce: Nonce,
    /// Digest of the canonical initiator hello.
    pub hello_digest: String,
    /// Negotiated session parameters.
    pub session: SessionParameters,
    /// Responder signature over all ack fields except `signature`.
    pub signature: Signature,
}

impl NodeHelloAck {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, HandshakeError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))
    }

    /// Digest of the complete canonical ack (including signature).
    pub fn digest(&self) -> Result<String, HandshakeError> {
        let bytes = canonical_json(self)
            .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))?;
        Ok(digest_bytes(&bytes))
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), HandshakeError> {
        if self.protocol_version == 0 {
            return Err(HandshakeError::InvalidMessage(
                "protocol_version must be non-zero".into(),
            ));
        }
        validate_binding("tenant", &self.tenant)?;
        validate_binding("trust_domain", &self.trust_domain)?;
        if self.hello_digest.len() != 64
            || !self.hello_digest.chars().all(|c| c.is_ascii_hexdigit())
        {
            return Err(HandshakeError::InvalidMessage(
                "hello_digest must be 64 hex characters".into(),
            ));
        }
        validate_features(&self.features)?;
        self.session.validate()?;
        Ok(())
    }

    /// Signs the ack with the responder key.
    pub fn sign(&mut self, responder_key: &NodeKeypair) -> Result<(), HandshakeError> {
        if self.node_id != responder_key.node_id() {
            return Err(HandshakeError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = responder_key.sign(&bytes);
        Ok(())
    }

    /// Verifies the ack against the initiator hello and expected trust.
    pub fn verify(
        &self,
        hello: &NodeHello,
        expected: &HandshakeExpectation,
        now: Timestamp,
    ) -> Result<(), HandshakeError> {
        self.validate_fields()?;
        if self.node_id == hello.node_id {
            return Err(HandshakeError::InvalidMessage(
                "responder node id must differ from initiator".into(),
            ));
        }
        if !expected.anchors.contains(&self.node_id) {
            return Err(HandshakeError::UnknownAnchor);
        }
        let bytes = self.signing_bytes()?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(HandshakeError::InvalidSignature);
        }
        if now > hello.deadline {
            return Err(HandshakeError::Expired);
        }
        let selected = negotiate_versions(&hello.protocol_versions, SUPPORTED_PROTOCOL_VERSIONS)
            .map_err(|_| HandshakeError::UnsupportedVersion)?;
        if self.protocol_version != selected {
            return Err(HandshakeError::TranscriptMismatch(format!(
                "ack selected version {} but negotiation selected {selected}",
                self.protocol_version
            )));
        }
        if self.hello_digest != hello.digest()? {
            return Err(HandshakeError::TranscriptMismatch(
                "hello digest mismatch".into(),
            ));
        }
        if self.initiator_nonce != hello.nonce {
            return Err(HandshakeError::TranscriptMismatch(
                "initiator nonce mismatch".into(),
            ));
        }
        if self.tenant != hello.tenant || self.trust_domain != hello.trust_domain {
            return Err(HandshakeError::TranscriptMismatch(
                "tenant/trust binding differs between hello and ack".into(),
            ));
        }
        if self.tenant != expected.tenant {
            return Err(HandshakeError::TenantMismatch);
        }
        if self.trust_domain != expected.trust_domain {
            return Err(HandshakeError::TrustDomainMismatch);
        }
        let negotiated =
            negotiate_features(&hello.features, &expected.required_features, &self.features)
                .map_err(|failure| match failure {
                    ProtocolFailure::MissingFeature(feature) => {
                        HandshakeError::MissingFeature(feature)
                    }
                    other => HandshakeError::InvalidMessage(other.to_string()),
                })?;
        let mut ack_features = self.features.clone();
        ack_features.sort();
        ack_features.dedup();
        if ack_features != self.features || negotiated != ack_features {
            return Err(HandshakeError::TranscriptMismatch(
                "negotiated features mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Initiator final proof over the full transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HandshakeFinish {
    /// Initiator nonce.
    pub initiator_nonce: Nonce,
    /// Responder nonce.
    pub responder_nonce: Nonce,
    /// Digest of the canonical ack.
    pub ack_digest: String,
    /// Initiator signature over the finish fields.
    pub signature: Signature,
}

impl HandshakeFinish {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, HandshakeError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| HandshakeError::InvalidMessage(error.to_string()))
    }

    /// Signs the finish message with the initiator key.
    pub fn sign(&mut self, initiator_key: &NodeKeypair) -> Result<(), HandshakeError> {
        if self.ack_digest.len() != 64 || !self.ack_digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(HandshakeError::InvalidMessage(
                "ack_digest must be 64 hex characters".into(),
            ));
        }
        let bytes = self.signing_bytes()?;
        self.signature = initiator_key.sign(&bytes);
        Ok(())
    }

    /// Verifies the finish proof against hello/ack.
    pub fn verify(
        &self,
        hello: &NodeHello,
        ack: &NodeHelloAck,
        now: Timestamp,
    ) -> Result<(), HandshakeError> {
        if now > hello.deadline {
            return Err(HandshakeError::Expired);
        }
        if self.initiator_nonce != hello.nonce || self.responder_nonce != ack.nonce {
            return Err(HandshakeError::TranscriptMismatch(
                "finish nonces do not match transcript".into(),
            ));
        }
        if self.ack_digest != ack.digest()? {
            return Err(HandshakeError::TranscriptMismatch(
                "ack digest mismatch".into(),
            ));
        }
        let bytes = self.signing_bytes()?;
        if !hello.node_id.verify(&bytes, &self.signature) {
            return Err(HandshakeError::InvalidSignature);
        }
        Ok(())
    }
}

/// Resulting negotiated session metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedSession {
    /// Selected protocol version.
    pub protocol_version: u32,
    /// Authenticated peer node id.
    pub peer_node_id: NodeId,
    /// Negotiated tenant binding.
    pub tenant: Option<String>,
    /// Negotiated trust domain.
    pub trust_domain: Option<String>,
    /// Negotiated features.
    pub features: Vec<String>,
    /// Session parameters.
    pub session: SessionParameters,
    /// Initiator nonce.
    pub initiator_nonce: Nonce,
    /// Responder nonce.
    pub responder_nonce: Nonce,
    /// Digest of the hello.
    pub hello_digest: String,
    /// Digest of the ack.
    pub ack_digest: String,
}

/// Builds and signs a `NodeHello`.
#[allow(clippy::too_many_arguments)]
pub fn create_hello(
    keypair: &NodeKeypair,
    protocol_versions: Vec<u32>,
    tenant: Option<String>,
    trust_domain: Option<String>,
    labels: BTreeMap<String, String>,
    capabilities: Vec<CapabilityDescriptor>,
    features: Vec<String>,
    limits: NodeLimits,
    nonce: Nonce,
    deadline: Timestamp,
) -> Result<NodeHello, HandshakeError> {
    let mut hello = NodeHello {
        protocol_versions,
        node_id: keypair.node_id(),
        tenant,
        trust_domain,
        labels,
        capabilities,
        features,
        limits,
        nonce,
        deadline,
        signature: Signature::from_bytes([0; 64]),
    };
    hello.sign(keypair)?;
    Ok(hello)
}

/// Builds and signs a `NodeHelloAck` for `hello`.
#[allow(clippy::too_many_arguments)]
pub fn create_ack(
    responder_key: &NodeKeypair,
    hello: &NodeHello,
    tenant: Option<String>,
    trust_domain: Option<String>,
    labels: BTreeMap<String, String>,
    capabilities: Vec<CapabilityDescriptor>,
    mut features: Vec<String>,
    limits: NodeLimits,
    nonce: Nonce,
    session: SessionParameters,
) -> Result<NodeHelloAck, HandshakeError> {
    features.sort();
    features.dedup();
    let selected = negotiate_versions(&hello.protocol_versions, SUPPORTED_PROTOCOL_VERSIONS)
        .map_err(|_| HandshakeError::UnsupportedVersion)?;
    let mut ack = NodeHelloAck {
        protocol_version: selected,
        node_id: responder_key.node_id(),
        tenant,
        trust_domain,
        labels,
        capabilities,
        features,
        limits,
        nonce,
        initiator_nonce: hello.nonce,
        hello_digest: hello.digest()?,
        session,
        signature: Signature::from_bytes([0; 64]),
    };
    ack.sign(responder_key)?;
    Ok(ack)
}

/// Builds and signs a `HandshakeFinish` for `hello`/`ack`.
pub fn create_finish(
    initiator_key: &NodeKeypair,
    hello: &NodeHello,
    ack: &NodeHelloAck,
) -> Result<HandshakeFinish, HandshakeError> {
    if initiator_key.node_id() != hello.node_id {
        return Err(HandshakeError::InvalidSignature);
    }
    let mut finish = HandshakeFinish {
        initiator_nonce: hello.nonce,
        responder_nonce: ack.nonce,
        ack_digest: ack.digest()?,
        signature: Signature::from_bytes([0; 64]),
    };
    finish.sign(initiator_key)?;
    Ok(finish)
}

/// Verifies the full three-message handshake transcript.
pub fn verify_handshake(
    hello: &NodeHello,
    ack: &NodeHelloAck,
    finish: &HandshakeFinish,
    expected: &HandshakeExpectation,
    now: Timestamp,
) -> Result<NegotiatedSession, HandshakeError> {
    hello.verify(now)?;
    ack.verify(hello, expected, now)?;
    finish.verify(hello, ack, now)?;
    Ok(NegotiatedSession {
        protocol_version: ack.protocol_version,
        peer_node_id: ack.node_id,
        tenant: ack.tenant.clone(),
        trust_domain: ack.trust_domain.clone(),
        features: ack.features.clone(),
        session: ack.session.clone(),
        initiator_nonce: hello.nonce,
        responder_nonce: ack.nonce,
        hello_digest: ack.hello_digest.clone(),
        ack_digest: finish.ack_digest.clone(),
    })
}

fn validate_binding(field: &str, value: &Option<String>) -> Result<(), HandshakeError> {
    if let Some(value) = value {
        if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
            return Err(HandshakeError::InvalidMessage(format!(
                "{field} is invalid"
            )));
        }
    }
    Ok(())
}

fn validate_features(features: &[String]) -> Result<(), HandshakeError> {
    if features.len() > 64 {
        return Err(HandshakeError::InvalidMessage(
            "features exceed 64 entries".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    for feature in features {
        if feature.trim().is_empty()
            || feature.len() > 128
            || feature.chars().any(char::is_whitespace)
            || !seen.insert(feature.as_str())
        {
            return Err(HandshakeError::InvalidMessage(format!(
                "invalid or duplicate feature `{feature}`"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantics::negotiate_features;
    use nod_domain::time::from_unix_secs;
    use nod_domain::trust::ReplayGuard;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn expectation(responder: &NodeKeypair) -> HandshakeExpectation {
        HandshakeExpectation {
            anchors: TrustAnchors::new([responder.node_id()]),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            required_features: vec!["capabilities-v1".into()],
        }
    }

    fn session() -> SessionParameters {
        SessionParameters {
            heartbeat_interval_secs: 15,
            idle_timeout_secs: 60,
            max_in_flight: 16,
        }
    }

    fn handshake() -> (
        NodeHello,
        NodeHelloAck,
        HandshakeFinish,
        HandshakeExpectation,
    ) {
        let initiator = key(1);
        let responder = key(2);
        let hello = create_hello(
            &initiator,
            vec![1],
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into(), "events-v1".into()],
            NodeLimits::default(),
            Nonce::from_bytes([3; 32]),
            from_unix_secs(1_700_000_060),
        )
        .unwrap();
        let ack = create_ack(
            &responder,
            &hello,
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into()],
            NodeLimits::default(),
            Nonce::from_bytes([4; 32]),
            session(),
        )
        .unwrap();
        let finish = create_finish(&initiator, &hello, &ack).unwrap();
        (hello, ack, finish, expectation(&responder))
    }

    #[test]
    fn full_handshake_verifies_and_negotiates_session() {
        let (hello, ack, finish, expected) = handshake();
        let session = verify_handshake(&hello, &ack, &finish, &expected, now()).unwrap();
        assert_eq!(session.protocol_version, 1);
        assert_eq!(session.peer_node_id, ack.node_id);
        assert_eq!(session.features, vec!["capabilities-v1".to_string()]);
        assert_eq!(session.session.heartbeat_interval_secs, 15);
        assert_eq!(session.hello_digest, hello.digest().unwrap());
        assert_eq!(session.ack_digest, ack.digest().unwrap());
    }

    #[test]
    fn handshake_rejects_bad_signatures_transcript_and_unknown_responder() {
        let (hello, ack, finish, expected) = handshake();

        let mut bad_hello = hello.clone();
        bad_hello.signature = Signature::from_bytes([9; 64]);
        assert_eq!(
            bad_hello.verify(now()),
            Err(HandshakeError::InvalidSignature)
        );

        let mut bad_finish = finish.clone();
        bad_finish.signature = Signature::from_bytes([9; 64]);
        assert_eq!(
            verify_handshake(&hello, &ack, &bad_finish, &expected, now()),
            Err(HandshakeError::InvalidSignature)
        );

        let mut tampered_ack = ack.clone();
        tampered_ack.initiator_nonce = Nonce::from_bytes([8; 32]);
        assert!(matches!(
            verify_handshake(&hello, &tampered_ack, &finish, &expected, now()),
            Err(HandshakeError::InvalidSignature) | Err(HandshakeError::TranscriptMismatch(_))
        ));

        let unknown = HandshakeExpectation {
            anchors: TrustAnchors::new([key(99).node_id()]),
            ..expected.clone()
        };
        assert_eq!(
            verify_handshake(&hello, &ack, &finish, &unknown, now()),
            Err(HandshakeError::UnknownAnchor)
        );
    }

    #[test]
    fn handshake_rejects_version_skew_missing_feature_tenant_and_deadline() {
        let (hello, ack, finish, expected) = handshake();

        let mut tenant = expected.clone();
        tenant.tenant = Some("other".into());
        assert_eq!(
            verify_handshake(&hello, &ack, &finish, &tenant, now()),
            Err(HandshakeError::TenantMismatch)
        );
        let mut domain = expected.clone();
        domain.trust_domain = None;
        assert_eq!(
            verify_handshake(&hello, &ack, &finish, &domain, now()),
            Err(HandshakeError::TrustDomainMismatch)
        );
        let mut required = expected.clone();
        required.required_features = vec!["missing".into()];
        assert_eq!(
            verify_handshake(&hello, &ack, &finish, &required, now()),
            Err(HandshakeError::MissingFeature("missing".into()))
        );
        assert_eq!(
            verify_handshake(
                &hello,
                &ack,
                &finish,
                &expected,
                from_unix_secs(1_700_000_061)
            ),
            Err(HandshakeError::Expired)
        );

        let initiator = key(1);
        let unsupported = create_hello(
            &initiator,
            vec![9],
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into()],
            NodeLimits::default(),
            Nonce::from_bytes([5; 32]),
            from_unix_secs(1_700_000_060),
        )
        .unwrap();
        assert_eq!(
            unsupported.verify(now()),
            Err(HandshakeError::UnsupportedVersion)
        );
    }

    #[test]
    fn replay_guard_rejects_replayed_hello_nonce() {
        let (hello, _ack, _finish, _expected) = handshake();
        let mut guard = ReplayGuard::new(8);
        guard
            .check_and_record(hello.nonce, hello.deadline, now())
            .unwrap();
        assert!(guard
            .check_and_record(hello.nonce, hello.deadline, now())
            .is_err());
    }

    #[test]
    fn feature_negotiation_is_sorted_and_requires_required_features() {
        let offered = vec!["b".into(), "a".into()];
        let negotiated =
            negotiate_features(&offered, &["a".into()], &["a".into(), "b".into()]).unwrap();
        assert_eq!(negotiated, vec!["a".to_string(), "b".to_string()]);
    }
}
