//! Pure Ed25519 node identity, enrollment, key rotation and revocation models.
//!
//! Key files and persistent state live in infrastructure adapters; this module
//! holds the pure values, signing payloads and state-machine transitions.
//! Secret key material is never serialized, logged or exposed by `Debug`.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use ed25519_dalek::{Signature as DalekSignature, Signer, SigningKey, Verifier, VerifyingKey};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::canonical::canonical_json_without_fields;
use crate::errors::NodError;
use crate::time::Timestamp;

/// Maximum number of consumed enrollment tokens retained for replay checks.
pub const MAX_USED_TOKENS: usize = 4096;
/// Maximum number of revocation entries accepted in one list.
pub const MAX_REVOCATION_ENTRIES: usize = 4096;

/// Errors from identity, enrollment, rotation and revocation operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IdentityError {
    /// A signature did not verify against the expected key.
    #[error("invalid Ed25519 signature")]
    InvalidSignature,
    /// A key or token was not valid yet.
    #[error("identity document is not valid yet")]
    NotYetValid,
    /// A key or token has expired.
    #[error("identity document has expired")]
    Expired,
    /// A token was issued for another coordinator.
    #[error("enrollment token coordinator does not match the pinned coordinator")]
    WrongCoordinator,
    /// A tenant binding does not match.
    #[error("tenant binding mismatch")]
    WrongTenant,
    /// A trust-domain binding does not match.
    #[error("trust-domain binding mismatch")]
    WrongTrustDomain,
    /// An enrollment token was already consumed.
    #[error("enrollment token was already used")]
    TokenAlreadyUsed,
    /// A hostname is already enrolled under another active node.
    #[error("hostname `{0}` is already enrolled under another node")]
    HostnameConflict(String),
    /// A node id is already enrolled or active.
    #[error("node id is already enrolled")]
    DuplicateNodeId,
    /// A node id is not enrolled.
    #[error("node id is not enrolled")]
    NotEnrolled,
    /// A key is revoked (or its revocation grace window has elapsed).
    #[error("node key is revoked")]
    KeyRevoked,
    /// A rotation statement is stale or a rollback attempt.
    #[error("stale or replayed key rotation")]
    StaleRotation,
    /// A rotation statement is structurally or cryptographically invalid.
    #[error("invalid key rotation: {0}")]
    InvalidRotation(String),
    /// A revocation list is older than the last accepted version.
    #[error("stale or replayed revocation list")]
    StaleRevocationList,
    /// A trust-anchor update is older than the last accepted version.
    #[error("stale or replayed trust update")]
    StaleTrustUpdate,
    /// A revocation list has expired.
    #[error("revocation list has expired")]
    RevocationListExpired,
    /// A trust anchor is not configured.
    #[error("unknown trust anchor")]
    UnknownAnchor,
    /// Invalid input value.
    #[error("invalid identity input: {0}")]
    InvalidInput(String),
}

impl From<IdentityError> for NodError {
    fn from(error: IdentityError) -> Self {
        match error {
            IdentityError::InvalidSignature
            | IdentityError::NotYetValid
            | IdentityError::Expired
            | IdentityError::WrongCoordinator
            | IdentityError::WrongTenant
            | IdentityError::WrongTrustDomain
            | IdentityError::TokenAlreadyUsed
            | IdentityError::KeyRevoked
            | IdentityError::StaleRotation
            | IdentityError::StaleRevocationList
            | IdentityError::StaleTrustUpdate
            | IdentityError::RevocationListExpired
            | IdentityError::UnknownAnchor => NodError::auth(error.to_string()),
            IdentityError::HostnameConflict(_)
            | IdentityError::DuplicateNodeId
            | IdentityError::NotEnrolled => NodError::refused(error.to_string()),
            IdentityError::InvalidRotation(_) | IdentityError::InvalidInput(_) => {
                NodError::config(error.to_string())
            }
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode<const N: usize>(value: &str, label: &str) -> Result<[u8; N], IdentityError> {
    if value.len() != N * 2 {
        return Err(IdentityError::InvalidInput(format!(
            "{label} must be {N} bytes encoded as {} lowercase hex characters",
            N * 2
        )));
    }
    let bytes = value.as_bytes();
    let mut out = [0u8; N];
    for index in 0..N {
        let high = hex_digit(bytes[index * 2], value, label)?;
        let low = hex_digit(bytes[index * 2 + 1], value, label)?;
        out[index] = (high << 4) | low;
    }
    Ok(out)
}

fn hex_digit(byte: u8, value: &str, label: &str) -> Result<u8, IdentityError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(IdentityError::InvalidInput(format!(
            "{label} must be lowercase hex, got `{value}`"
        ))),
    }
}

/// Ed25519 public key / node identifier (32 bytes, lowercase hex encoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId([u8; 32]);

impl NodeId {
    /// Wraps raw public key bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Result<Self, IdentityError> {
        VerifyingKey::from_bytes(&bytes)
            .map_err(|_| IdentityError::InvalidInput("invalid Ed25519 public key".into()))?;
        Ok(Self(bytes))
    }

    /// Parses a 64-character lowercase hex node id.
    pub fn parse_hex(value: &str) -> Result<Self, IdentityError> {
        let bytes = hex_decode::<32>(value, "node id")?;
        Self::from_bytes(bytes)
    }

    /// Raw public key bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hex encoding (64 characters).
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }

    /// Short stable fingerprint derived from the public key.
    pub fn fingerprint(&self) -> String {
        let digest = Sha256::digest(self.0);
        hex_encode(&digest[..8])
    }

    /// Verifies an Ed25519 signature over `message`.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> bool {
        let Ok(key) = VerifyingKey::from_bytes(&self.0) else {
            return false;
        };
        let signature = DalekSignature::from_bytes(&signature.0);
        key.verify(message, &signature).is_ok()
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for NodeId {
    type Err = IdentityError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for NodeId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        NodeId::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for NodeId {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "NodeId".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::NodeId").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{64}$",
            "description": "Ed25519 node public key encoded as 64 lowercase hex characters."
        })
    }
}

/// Ed25519 signature bytes (64 bytes, lowercase hex encoding).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Signature([u8; 64]);

impl Signature {
    /// Wraps raw signature bytes.
    pub fn from_bytes(bytes: [u8; 64]) -> Self {
        Self(bytes)
    }

    /// Parses a 128-character lowercase hex signature.
    pub fn parse_hex(value: &str) -> Result<Self, IdentityError> {
        Ok(Self(hex_decode::<64>(value, "signature")?))
    }

    /// Raw signature bytes.
    pub fn as_bytes(&self) -> &[u8; 64] {
        &self.0
    }

    /// Lowercase hex encoding.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }
}

impl fmt::Display for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Signature {
    type Err = IdentityError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for Signature {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Signature {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Signature::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Signature {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Signature".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::Signature").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{128}$",
            "description": "Ed25519 signature encoded as 128 lowercase hex characters."
        })
    }
}

/// Fresh 32-byte nonce used for handshake and request replay protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Nonce([u8; 32]);

impl Nonce {
    /// Wraps raw nonce bytes.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Parses a 64-character lowercase hex nonce.
    pub fn parse_hex(value: &str) -> Result<Self, IdentityError> {
        Ok(Self(hex_decode::<32>(value, "nonce")?))
    }

    /// Raw nonce bytes.
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hex encoding.
    pub fn to_hex(&self) -> String {
        hex_encode(&self.0)
    }
}

impl fmt::Display for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Nonce {
    type Err = IdentityError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for Nonce {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Nonce {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Nonce::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for Nonce {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        "Nonce".into()
    }

    fn schema_id() -> Cow<'static, str> {
        concat!(module_path!(), "::Nonce").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{64}$",
            "description": "Fresh 32-byte nonce encoded as 64 lowercase hex characters."
        })
    }
}

/// Ed25519 node keypair. The secret seed is never serialized or printed.
pub struct NodeKeypair {
    secret: [u8; 32],
    public: NodeId,
}

impl fmt::Debug for NodeKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeKeypair")
            .field("public", &self.public)
            .field("secret", &"<redacted>")
            .finish()
    }
}

impl Clone for NodeKeypair {
    fn clone(&self) -> Self {
        Self {
            secret: self.secret,
            public: self.public,
        }
    }
}

impl Drop for NodeKeypair {
    fn drop(&mut self) {
        self.secret.fill(0);
    }
}

impl NodeKeypair {
    /// Builds a keypair from a 32-byte Ed25519 secret seed.
    pub fn from_secret_bytes(bytes: [u8; 32]) -> Self {
        let signing = SigningKey::from_bytes(&bytes);
        let verifying = signing.verifying_key();
        let public = NodeId(verifying.to_bytes());
        Self {
            secret: bytes,
            public,
        }
    }

    /// The public node id.
    pub fn node_id(&self) -> NodeId {
        self.public
    }

    /// The public node id (alias for [`Self::node_id`]).
    pub fn public_key(&self) -> NodeId {
        self.public
    }

    /// Copies the secret seed for a private key-store adapter.
    ///
    /// Callers must never log, export or include the returned bytes in
    /// errors or audit records.
    pub fn secret_bytes_for_store(&self) -> [u8; 32] {
        self.secret
    }

    /// Signs canonical payload bytes with Ed25519.
    pub fn sign(&self, message: &[u8]) -> Signature {
        let signing = SigningKey::from_bytes(&self.secret);
        let signature = signing.sign(message);
        Signature(signature.to_bytes())
    }
}

/// Trust anchor set: explicitly configured Ed25519 node identities.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TrustAnchors(BTreeSet<NodeId>);

impl TrustAnchors {
    /// Builds a trust-anchor set from node ids.
    pub fn new(anchors: impl IntoIterator<Item = NodeId>) -> Self {
        Self(anchors.into_iter().collect())
    }

    /// Parses trust-anchor hex strings.
    pub fn parse(values: &[String]) -> Result<Self, IdentityError> {
        let mut anchors = BTreeSet::new();
        for value in values {
            let id = NodeId::parse_hex(value.trim())?;
            if !anchors.insert(id) {
                return Err(IdentityError::InvalidInput(format!(
                    "duplicate trust anchor `{value}`"
                )));
            }
        }
        Ok(Self(anchors))
    }

    /// Whether the anchor set is empty.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Number of configured anchors.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether `node_id` is a configured anchor.
    pub fn contains(&self, node_id: &NodeId) -> bool {
        self.0.contains(node_id)
    }

    /// Iterates anchors in deterministic order.
    pub fn iter(&self) -> impl Iterator<Item = &NodeId> {
        self.0.iter()
    }

    /// Anchor ids as lowercase hex strings.
    pub fn to_hex_vec(&self) -> Vec<String> {
        self.0.iter().map(NodeId::to_hex).collect()
    }
}

/// One-time enrollment token issued by a coordinator/platform identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentToken {
    /// Unique token id (replay-tracked once consumed).
    pub token_id: String,
    /// Tenant the token is scoped to.
    pub tenant: String,
    /// Trust domain the token is scoped to.
    pub trust_domain: String,
    /// Coordinator/platform node id pinned in the token.
    pub coordinator_node_id: NodeId,
    /// Token issue time.
    pub issued_at: Timestamp,
    /// Token expiry (short-lived).
    pub expires_at: Timestamp,
    /// Fresh token nonce.
    pub nonce: Nonce,
    /// Coordinator signature over the token fields.
    pub signature: Signature,
}

impl EnrollmentToken {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, IdentityError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| IdentityError::InvalidInput(error.to_string()))
    }

    /// Signs the token with the coordinator key.
    pub fn sign(&mut self, coordinator_key: &NodeKeypair) -> Result<(), IdentityError> {
        if self.coordinator_node_id != coordinator_key.node_id() {
            return Err(IdentityError::WrongCoordinator);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = coordinator_key.sign(&bytes);
        Ok(())
    }

    /// Validates structural fields and time window.
    pub fn validate_fields(&self) -> Result<(), IdentityError> {
        if self.token_id.trim().is_empty() || self.token_id.len() > 256 {
            return Err(IdentityError::InvalidInput(
                "enrollment token_id must be 1..=256 characters".into(),
            ));
        }
        if self.tenant.trim().is_empty() || self.trust_domain.trim().is_empty() {
            return Err(IdentityError::InvalidInput(
                "enrollment tenant and trust_domain must not be empty".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(IdentityError::InvalidInput(
                "enrollment token expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Verifies token signature, pinned coordinator, and expiry.
    pub fn verify(
        &self,
        expected_coordinator: &NodeId,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        self.validate_fields()?;
        if &self.coordinator_node_id != expected_coordinator {
            return Err(IdentityError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        if !self.coordinator_node_id.verify(&bytes, &self.signature) {
            return Err(IdentityError::InvalidSignature);
        }
        if now < self.issued_at {
            return Err(IdentityError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(IdentityError::Expired);
        }
        Ok(())
    }
}

/// Node-generated enrollment request signed by the node key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRequest {
    /// Token id being redeemed.
    pub token_id: String,
    /// Node public key / NodeId.
    pub node_id: NodeId,
    /// Hostname claimed by the node.
    pub hostname: String,
    /// Labels registered for the node.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Tenant binding.
    pub tenant: String,
    /// Trust domain binding.
    pub trust_domain: String,
    /// Fresh request nonce.
    pub nonce: Nonce,
    /// Request issue time.
    pub issued_at: Timestamp,
    /// Request expiry.
    pub expires_at: Timestamp,
    /// Node signature over the request fields.
    pub signature: Signature,
}

impl EnrollmentRequest {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, IdentityError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| IdentityError::InvalidInput(error.to_string()))
    }

    /// Signs the request with the node key.
    pub fn sign(&mut self, node_key: &NodeKeypair) -> Result<(), IdentityError> {
        if self.node_id != node_key.node_id() {
            return Err(IdentityError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = node_key.sign(&bytes);
        Ok(())
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), IdentityError> {
        if self.token_id.trim().is_empty() || self.token_id.len() > 256 {
            return Err(IdentityError::InvalidInput(
                "enrollment token_id must be 1..=256 characters".into(),
            ));
        }
        if self.hostname.trim().is_empty() || self.hostname.len() > 255 {
            return Err(IdentityError::InvalidInput(
                "enrollment hostname must be 1..=255 characters".into(),
            ));
        }
        if self.tenant.trim().is_empty() || self.trust_domain.trim().is_empty() {
            return Err(IdentityError::InvalidInput(
                "enrollment tenant and trust_domain must not be empty".into(),
            ));
        }
        if self.labels.len() > 256 {
            return Err(IdentityError::InvalidInput(
                "enrollment labels exceed 256 entries".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(IdentityError::InvalidInput(
                "enrollment request expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Verifies the node signature and request time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), IdentityError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(IdentityError::InvalidSignature);
        }
        if now < self.issued_at {
            return Err(IdentityError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(IdentityError::Expired);
        }
        Ok(())
    }
}

/// Coordinator-signed enrollment response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentResponse {
    /// Enrolled node id.
    pub node_id: NodeId,
    /// Coordinator node id that accepted the enrollment.
    pub coordinator_node_id: NodeId,
    /// Tenant binding.
    pub tenant: String,
    /// Trust domain binding.
    pub trust_domain: String,
    /// Enrollment time.
    pub enrolled_at: Timestamp,
    /// Response expiry.
    pub expires_at: Timestamp,
    /// Request nonce echoed for transcript binding.
    pub nonce: Nonce,
    /// Coordinator signature over the response fields.
    pub signature: Signature,
}

impl EnrollmentResponse {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, IdentityError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| IdentityError::InvalidInput(error.to_string()))
    }

    /// Signs the response with the coordinator key.
    pub fn sign(&mut self, coordinator_key: &NodeKeypair) -> Result<(), IdentityError> {
        if self.coordinator_node_id != coordinator_key.node_id() {
            return Err(IdentityError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        self.signature = coordinator_key.sign(&bytes);
        Ok(())
    }

    /// Verifies signature, coordinator pin and expiry.
    pub fn verify(
        &self,
        expected_coordinator: &NodeId,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        if &self.coordinator_node_id != expected_coordinator {
            return Err(IdentityError::WrongCoordinator);
        }
        let bytes = self.signing_bytes()?;
        if !self.coordinator_node_id.verify(&bytes, &self.signature) {
            return Err(IdentityError::InvalidSignature);
        }
        if now >= self.expires_at {
            return Err(IdentityError::Expired);
        }
        Ok(())
    }
}

/// Lifecycle state of an enrolled node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EnrollmentStatus {
    /// Active and accepted.
    Active,
    /// Revoked or replaced by re-enrollment.
    Revoked,
    /// Decommissioned by local admin.
    Decommissioned,
}

/// One enrolled node record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EnrolledNode {
    /// Node public key.
    pub node_id: NodeId,
    /// Enrolled hostname.
    pub hostname: String,
    /// Tenant binding.
    pub tenant: String,
    /// Trust domain binding.
    pub trust_domain: String,
    /// Node labels.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Enrollment time.
    pub enrolled_at: Timestamp,
    /// Lifecycle status.
    pub status: EnrollmentStatus,
    /// Revocation/replacement time, when revoked.
    #[serde(default)]
    pub revoked_at: Option<Timestamp>,
}

/// Persistent enrollment registry: active nodes, hostname index and used tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnrollmentRegistry {
    /// All enrolled/revoked node records keyed by node id.
    #[serde(default)]
    pub nodes: BTreeMap<NodeId, EnrolledNode>,
    /// Active hostname index.
    #[serde(default)]
    pub hostnames: BTreeMap<String, NodeId>,
    /// Consumed enrollment tokens and their expiry (bounded retention).
    #[serde(default)]
    pub used_tokens: BTreeMap<String, Timestamp>,
}

impl EnrollmentRegistry {
    /// Creates an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// The active node for `hostname`, if any.
    pub fn active_for_hostname(&self, hostname: &str) -> Option<&EnrolledNode> {
        self.hostnames
            .get(hostname)
            .and_then(|node_id| self.nodes.get(node_id))
            .filter(|node| node.status == EnrollmentStatus::Active)
    }

    /// Looks up a node record.
    pub fn node(&self, node_id: &NodeId) -> Option<&EnrolledNode> {
        self.nodes.get(node_id)
    }

    /// Whether `node_id` is currently active.
    pub fn is_active(&self, node_id: &NodeId) -> bool {
        self.nodes
            .get(node_id)
            .is_some_and(|node| node.status == EnrollmentStatus::Active)
    }

    /// Records a node as locally revoked/decommissioned.
    pub fn decommission(
        &mut self,
        node_id: &NodeId,
        now: Timestamp,
    ) -> Result<EnrolledNode, IdentityError> {
        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or(IdentityError::NotEnrolled)?;
        if node.status == EnrollmentStatus::Active {
            node.status = EnrollmentStatus::Decommissioned;
            node.revoked_at = Some(now);
            if self.hostnames.get(&node.hostname) == Some(node_id) {
                self.hostnames.remove(&node.hostname);
            }
        }
        Ok(node.clone())
    }

    fn validate_token_and_request(
        &mut self,
        token: &EnrollmentToken,
        request: &EnrollmentRequest,
        now: Timestamp,
        expected_coordinator: &NodeId,
    ) -> Result<(), IdentityError> {
        token.verify(expected_coordinator, now)?;
        request.verify(now)?;
        if request.token_id != token.token_id {
            return Err(IdentityError::InvalidInput(
                "enrollment request token_id does not match token".into(),
            ));
        }
        if request.tenant != token.tenant {
            return Err(IdentityError::WrongTenant);
        }
        if request.trust_domain != token.trust_domain {
            return Err(IdentityError::WrongTrustDomain);
        }
        self.prune_used_tokens(now);
        if self.used_tokens.contains_key(&token.token_id) {
            return Err(IdentityError::TokenAlreadyUsed);
        }
        if self.used_tokens.len() >= MAX_USED_TOKENS {
            return Err(IdentityError::InvalidInput(
                "enrollment token replay cache is full".into(),
            ));
        }
        Ok(())
    }

    fn prune_used_tokens(&mut self, now: Timestamp) {
        self.used_tokens.retain(|_, expires_at| *expires_at > now);
    }

    /// Enrolls a new node. Existing active NodeId/hostname collisions are
    /// explicit errors; use [`Self::reenroll_replace`] for replacement.
    pub fn enroll_new(
        &mut self,
        token: &EnrollmentToken,
        request: &EnrollmentRequest,
        now: Timestamp,
        expected_coordinator: &NodeId,
    ) -> Result<EnrolledNode, IdentityError> {
        self.validate_token_and_request(token, request, now, expected_coordinator)?;
        if self.nodes.contains_key(&request.node_id) {
            return Err(IdentityError::DuplicateNodeId);
        }
        if let Some(existing) = self.active_for_hostname(&request.hostname) {
            if existing.node_id != request.node_id {
                return Err(IdentityError::HostnameConflict(request.hostname.clone()));
            }
            return Err(IdentityError::DuplicateNodeId);
        }
        let node = EnrolledNode {
            node_id: request.node_id,
            hostname: request.hostname.clone(),
            tenant: request.tenant.clone(),
            trust_domain: request.trust_domain.clone(),
            labels: request.labels.clone(),
            enrolled_at: now,
            status: EnrollmentStatus::Active,
            revoked_at: None,
        };
        self.nodes.insert(node.node_id, node.clone());
        self.hostnames.insert(node.hostname.clone(), node.node_id);
        self.used_tokens
            .insert(token.token_id.clone(), token.expires_at);
        Ok(node)
    }

    /// Re-enrolls/reimages a hostname with a new key, revoking the old key.
    pub fn reenroll_replace(
        &mut self,
        token: &EnrollmentToken,
        request: &EnrollmentRequest,
        now: Timestamp,
        expected_coordinator: &NodeId,
    ) -> Result<EnrolledNode, IdentityError> {
        self.validate_token_and_request(token, request, now, expected_coordinator)?;
        let old_node_id = self
            .hostnames
            .get(&request.hostname)
            .copied()
            .ok_or(IdentityError::NotEnrolled)?;
        if old_node_id == request.node_id {
            return Err(IdentityError::DuplicateNodeId);
        }
        if let Some(existing) = self.nodes.get(&request.node_id) {
            if existing.status == EnrollmentStatus::Active {
                return Err(IdentityError::DuplicateNodeId);
            }
            // A previously revoked key cannot be reactivated by re-enrollment.
            if existing.status == EnrollmentStatus::Revoked {
                return Err(IdentityError::KeyRevoked);
            }
        }
        if let Some(old) = self.nodes.get_mut(&old_node_id) {
            old.status = EnrollmentStatus::Revoked;
            old.revoked_at = Some(now);
        }
        let node = EnrolledNode {
            node_id: request.node_id,
            hostname: request.hostname.clone(),
            tenant: request.tenant.clone(),
            trust_domain: request.trust_domain.clone(),
            labels: request.labels.clone(),
            enrolled_at: now,
            status: EnrollmentStatus::Active,
            revoked_at: None,
        };
        self.nodes.insert(node.node_id, node.clone());
        self.hostnames.insert(node.hostname.clone(), node.node_id);
        self.used_tokens
            .insert(token.token_id.clone(), token.expires_at);
        Ok(node)
    }
}

/// Dual-signed key rotation statement with an overlap window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RotationStatement {
    /// Hostname / logical node binding.
    pub hostname: String,
    /// Key being replaced.
    pub old_node_id: NodeId,
    /// New key replacing it.
    pub new_node_id: NodeId,
    /// Monotonic rotation sequence (rejects rollback/replay).
    pub sequence: u64,
    /// Tenant binding.
    pub tenant: String,
    /// Trust-domain binding.
    pub trust_domain: String,
    /// Statement issue time.
    pub issued_at: Timestamp,
    /// Statement expiry.
    pub expires_at: Timestamp,
    /// Old key remains accepted until this time.
    pub overlap_until: Timestamp,
    /// Fresh statement nonce.
    pub nonce: Nonce,
    /// Signature by the old key.
    pub old_signature: Signature,
    /// Signature by the new key (proof of possession).
    pub new_signature: Signature,
}

impl RotationStatement {
    /// Canonical signing bytes (both signatures excluded).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, IdentityError> {
        canonical_json_without_fields(self, &["old_signature", "new_signature"])
            .map_err(|error| IdentityError::InvalidInput(error.to_string()))
    }

    /// Signs the statement with both keys.
    pub fn sign(
        &mut self,
        old_key: &NodeKeypair,
        new_key: &NodeKeypair,
    ) -> Result<(), IdentityError> {
        if self.old_node_id != old_key.node_id() || self.new_node_id != new_key.node_id() {
            return Err(IdentityError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.old_signature = old_key.sign(&bytes);
        self.new_signature = new_key.sign(&bytes);
        Ok(())
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), IdentityError> {
        if self.hostname.trim().is_empty() || self.hostname.len() > 255 {
            return Err(IdentityError::InvalidInput(
                "rotation hostname must be 1..=255 characters".into(),
            ));
        }
        if self.old_node_id == self.new_node_id {
            return Err(IdentityError::InvalidRotation(
                "rotation requires a different new node id".into(),
            ));
        }
        if self.sequence == 0 {
            return Err(IdentityError::InvalidRotation(
                "rotation sequence must be greater than zero".into(),
            ));
        }
        if self.tenant.trim().is_empty() || self.trust_domain.trim().is_empty() {
            return Err(IdentityError::InvalidInput(
                "rotation tenant and trust_domain must not be empty".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(IdentityError::InvalidRotation(
                "rotation expires_at must be after issued_at".into(),
            ));
        }
        if self.overlap_until < self.issued_at || self.overlap_until > self.expires_at {
            return Err(IdentityError::InvalidRotation(
                "rotation overlap_until must lie between issued_at and expires_at".into(),
            ));
        }
        Ok(())
    }

    /// Verifies both signatures and the statement time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), IdentityError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.old_node_id.verify(&bytes, &self.old_signature)
            || !self.new_node_id.verify(&bytes, &self.new_signature)
        {
            return Err(IdentityError::InvalidSignature);
        }
        if now < self.issued_at {
            return Err(IdentityError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(IdentityError::Expired);
        }
        Ok(())
    }
}

/// Revocation entry for one node key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevocationEntry {
    /// Revoked node key.
    pub node_id: NodeId,
    /// When the revocation was issued.
    pub revoked_at: Timestamp,
    /// Optional grace deadline; the key is rejected at/after this time.
    #[serde(default)]
    pub grace_until: Option<Timestamp>,
    /// Human-readable reason.
    pub reason: String,
}

impl RevocationEntry {
    /// Time from which the key must be rejected.
    pub fn effective_at(&self) -> Timestamp {
        self.grace_until.unwrap_or(self.revoked_at)
    }

    /// Whether the revocation is effective at `now`.
    pub fn is_effective(&self, now: Timestamp) -> bool {
        now >= self.effective_at()
    }

    fn validate(&self) -> Result<(), IdentityError> {
        if self.reason.trim().is_empty() || self.reason.len() > 512 {
            return Err(IdentityError::InvalidInput(
                "revocation reason must be 1..=512 characters".into(),
            ));
        }
        if let Some(grace) = self.grace_until {
            if grace < self.revoked_at {
                return Err(IdentityError::InvalidInput(
                    "revocation grace_until must not precede revoked_at".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Signed revocation list with version, expiry and issuer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RevocationList {
    /// Monotonic version; older lists are rejected.
    pub version: u64,
    /// Optional tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Optional trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issuer node id (must be a configured trust anchor).
    pub issuer: NodeId,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time; expired lists are rejected.
    pub expires_at: Timestamp,
    /// Revoked keys.
    pub entries: Vec<RevocationEntry>,
    /// Issuer signature over the list fields.
    pub signature: Signature,
}

impl RevocationList {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, IdentityError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| IdentityError::InvalidInput(error.to_string()))
    }

    /// Signs the list with the issuer key.
    pub fn sign(&mut self, issuer_key: &NodeKeypair) -> Result<(), IdentityError> {
        if self.issuer != issuer_key.node_id() {
            return Err(IdentityError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = issuer_key.sign(&bytes);
        Ok(())
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), IdentityError> {
        if self.version == 0 {
            return Err(IdentityError::InvalidInput(
                "revocation list version must be greater than zero".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(IdentityError::InvalidInput(
                "revocation list expires_at must be after issued_at".into(),
            ));
        }
        if self.entries.len() > MAX_REVOCATION_ENTRIES {
            return Err(IdentityError::InvalidInput(
                "revocation list exceeds the entry limit".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.entries {
            entry.validate()?;
            if !seen.insert(entry.node_id) {
                return Err(IdentityError::InvalidInput(format!(
                    "duplicate revocation entry for {}",
                    entry.node_id
                )));
            }
        }
        Ok(())
    }

    /// Verifies signature, issuer trust anchor, tenant/domain binding and expiry.
    pub fn verify(
        &self,
        anchors: &TrustAnchors,
        expected_tenant: Option<&str>,
        expected_trust_domain: Option<&str>,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        self.validate_fields()?;
        if !anchors.contains(&self.issuer) {
            return Err(IdentityError::UnknownAnchor);
        }
        let bytes = self.signing_bytes()?;
        if !self.issuer.verify(&bytes, &self.signature) {
            return Err(IdentityError::InvalidSignature);
        }
        if let Some(expected) = expected_tenant {
            if self.tenant.as_deref() != Some(expected) {
                return Err(IdentityError::WrongTenant);
            }
        }
        if let Some(expected) = expected_trust_domain {
            if self.trust_domain.as_deref() != Some(expected) {
                return Err(IdentityError::WrongTrustDomain);
            }
        }
        if now < self.issued_at {
            return Err(IdentityError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(IdentityError::RevocationListExpired);
        }
        Ok(())
    }
}

/// Key lifecycle for one hostname in the trust state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeKeyState {
    /// Logical hostname binding.
    pub hostname: String,
    /// Currently active key.
    pub active: NodeId,
    /// Previous key kept during the rotation overlap window.
    #[serde(default)]
    pub previous: Option<NodeId>,
    /// End of the previous-key overlap window.
    #[serde(default)]
    pub previous_valid_until: Option<Timestamp>,
    /// Last accepted rotation sequence.
    pub sequence: u64,
    /// Last update time.
    pub updated_at: Timestamp,
}

/// Persistent trust state: anchors, node key lifecycles and revocations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustState {
    /// Configured tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Configured trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Trust anchors (hex strings in persisted form).
    #[serde(default)]
    pub anchors: Vec<String>,
    /// Key lifecycle by hostname.
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeKeyState>,
    /// Revocations by node id.
    #[serde(default)]
    pub revocations: BTreeMap<NodeId, RevocationEntry>,
    /// Highest accepted revocation-list version.
    #[serde(default)]
    pub revocation_list_version: u64,
    /// Highest accepted signed trust-anchor update version.
    #[serde(default)]
    pub trust_version: u64,
}

impl TrustState {
    /// Builds a trust state for the configured bindings and anchors.
    pub fn new(
        tenant: Option<String>,
        trust_domain: Option<String>,
        anchors: &TrustAnchors,
    ) -> Self {
        Self {
            tenant,
            trust_domain,
            anchors: anchors.to_hex_vec(),
            nodes: BTreeMap::new(),
            revocations: BTreeMap::new(),
            revocation_list_version: 0,
            trust_version: 0,
        }
    }

    /// Parsed trust anchors.
    pub fn trust_anchors(&self) -> Result<TrustAnchors, IdentityError> {
        TrustAnchors::parse(&self.anchors)
    }

    /// Registers an enrolled node as active.
    pub fn register_enrolled(
        &mut self,
        hostname: &str,
        node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        if let Some(existing) = self.nodes.get(hostname) {
            if existing.active != node_id {
                return Err(IdentityError::HostnameConflict(hostname.to_string()));
            }
        }
        if let Some(entry) = self.revocations.get(&node_id) {
            if entry.is_effective(now) {
                return Err(IdentityError::KeyRevoked);
            }
        }
        self.nodes.insert(
            hostname.to_string(),
            NodeKeyState {
                hostname: hostname.to_string(),
                active: node_id,
                previous: None,
                previous_valid_until: None,
                sequence: 1,
                updated_at: now,
            },
        );
        Ok(())
    }

    /// Replaces the active key for a hostname during re-enrollment/reimaging.
    pub fn replace_enrolled(
        &mut self,
        hostname: &str,
        old_node_id: NodeId,
        new_node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        if self
            .revocations
            .get(&new_node_id)
            .is_some_and(|entry| entry.is_effective(now))
        {
            return Err(IdentityError::KeyRevoked);
        }
        let state = self
            .nodes
            .get_mut(hostname)
            .ok_or(IdentityError::NotEnrolled)?;
        if state.active != old_node_id {
            return Err(IdentityError::StaleRotation);
        }
        state.previous = None;
        state.previous_valid_until = None;
        state.active = new_node_id;
        state.sequence = state.sequence.saturating_add(1);
        state.updated_at = now;
        Ok(())
    }

    /// Whether `node_id` is effectively revoked at `now` (grace respected).
    pub fn is_revoked(&self, node_id: &NodeId, now: Timestamp) -> bool {
        self.revocations
            .get(node_id)
            .is_some_and(|entry| entry.is_effective(now))
    }

    /// Whether `node_id` is accepted by any enrolled key lifecycle or anchor.
    pub fn accepts_node(&self, node_id: &NodeId, now: Timestamp) -> bool {
        if self.is_revoked(node_id, now) {
            return false;
        }
        if self
            .trust_anchors()
            .is_ok_and(|anchors| anchors.contains(node_id))
        {
            return true;
        }
        self.nodes.values().any(|state| {
            &state.active == node_id
                || (state.previous == Some(*node_id)
                    && state.previous_valid_until.is_some_and(|until| now <= until))
        })
    }

    /// Whether `node_id` is accepted for `hostname` at `now`.
    pub fn accepts(&self, hostname: &str, node_id: &NodeId, now: Timestamp) -> bool {
        if self.is_revoked(node_id, now) {
            return false;
        }
        let Some(state) = self.nodes.get(hostname) else {
            return false;
        };
        if &state.active == node_id {
            return true;
        }
        state.previous == Some(*node_id)
            && state.previous_valid_until.is_some_and(|until| now <= until)
    }

    /// Applies a dual-signed rotation statement atomically.
    pub fn apply_rotation(
        &mut self,
        statement: &RotationStatement,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        statement.verify(now)?;
        if let Some(expected) = &self.tenant {
            if &statement.tenant != expected {
                return Err(IdentityError::WrongTenant);
            }
        }
        if let Some(expected) = &self.trust_domain {
            if &statement.trust_domain != expected {
                return Err(IdentityError::WrongTrustDomain);
            }
        }
        if self.is_revoked(&statement.old_node_id, now) {
            return Err(IdentityError::KeyRevoked);
        }
        if self.revocations.contains_key(&statement.new_node_id) {
            return Err(IdentityError::KeyRevoked);
        }
        let state = self
            .nodes
            .get_mut(&statement.hostname)
            .ok_or(IdentityError::NotEnrolled)?;
        if state.active != statement.old_node_id {
            if state.previous == Some(statement.old_node_id) {
                return Err(IdentityError::StaleRotation);
            }
            return Err(IdentityError::InvalidRotation(
                "rotation old key is not the active key".into(),
            ));
        }
        if statement.sequence <= state.sequence {
            return Err(IdentityError::StaleRotation);
        }
        if state.previous == Some(statement.new_node_id) {
            return Err(IdentityError::InvalidRotation(
                "rotation cannot roll back to the previous key".into(),
            ));
        }
        state.previous = Some(state.active);
        state.previous_valid_until = Some(statement.overlap_until);
        state.active = statement.new_node_id;
        state.sequence = statement.sequence;
        state.updated_at = now;
        Ok(())
    }

    /// Applies a signed trust-anchor update, rejecting stale versions.
    pub fn apply_trust_update(
        &mut self,
        version: u64,
        anchors: &TrustAnchors,
        revocation_list_version: Option<u64>,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        if version == 0 {
            return Err(IdentityError::InvalidInput(
                "trust update version must be greater than zero".into(),
            ));
        }
        if anchors.iter().next().is_none() {
            return Err(IdentityError::InvalidInput(
                "trust update must carry at least one trust anchor".into(),
            ));
        }
        if version <= self.trust_version {
            return Err(IdentityError::StaleTrustUpdate);
        }
        if let Some(list_version) = revocation_list_version {
            if list_version < self.revocation_list_version {
                return Err(IdentityError::StaleRevocationList);
            }
        }
        self.anchors = anchors.to_hex_vec();
        self.trust_version = version;
        let _ = now;
        Ok(())
    }

    /// Applies a signed revocation list, rejecting stale/replayed/expired lists.
    pub fn apply_revocation_list(
        &mut self,
        list: &RevocationList,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        let anchors = self.trust_anchors()?;
        self.apply_revocation_list_with_issuers(list, &anchors, now)
    }

    /// Applies a signed revocation list whose issuer must be in `issuers`
    /// (customer-held mode uses the configured authorization key set).
    pub fn apply_revocation_list_with_issuers(
        &mut self,
        list: &RevocationList,
        issuers: &TrustAnchors,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        list.verify(
            issuers,
            self.tenant.as_deref(),
            self.trust_domain.as_deref(),
            now,
        )?;
        if list.version <= self.revocation_list_version {
            return Err(IdentityError::StaleRevocationList);
        }
        for entry in &list.entries {
            self.revocations
                .entry(entry.node_id)
                .and_modify(|existing| {
                    if entry.effective_at() < existing.effective_at() {
                        *existing = entry.clone();
                    }
                })
                .or_insert_with(|| entry.clone());
        }
        self.revocation_list_version = list.version;
        Ok(())
    }

    /// Local admin revocation (no remote signature required).
    pub fn local_revoke(
        &mut self,
        node_id: NodeId,
        now: Timestamp,
        reason: impl Into<String>,
    ) -> Result<(), IdentityError> {
        let entry = RevocationEntry {
            node_id,
            revoked_at: now,
            grace_until: None,
            reason: reason.into(),
        };
        entry.validate()?;
        self.revocations.insert(node_id, entry);
        Ok(())
    }
}

/// Combined persisted identity state (enrollment + trust/rotation/revocations).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityState {
    /// Enrollment registry.
    #[serde(default)]
    pub enrollment: EnrollmentRegistry,
    /// Trust state.
    #[serde(default)]
    pub trust: TrustState,
}

impl IdentityState {
    /// Checks local revocation and key-rotation lifecycle state for a store
    /// source node without requiring it to be a configured identity anchor.
    ///
    /// Store sources are authorized by `[store.trust].trusted_nodes`; this
    /// additional check ensures local revocations always win and a retired
    /// previous key is rejected once its rotation overlap has elapsed.
    pub fn check_store_source_lifecycle(
        &self,
        node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), IdentityError> {
        if self.trust.is_revoked(&node_id, now) {
            return Err(IdentityError::KeyRevoked);
        }
        if let Some(record) = self.enrollment.node(&node_id) {
            if record.status != EnrollmentStatus::Active {
                return Err(IdentityError::KeyRevoked);
            }
        }
        let active = self
            .trust
            .nodes
            .values()
            .any(|state| state.active == node_id);
        if !active {
            let mut previous_seen = false;
            let mut overlap_valid = false;
            for state in self.trust.nodes.values() {
                if state.previous == Some(node_id) {
                    previous_seen = true;
                    if state
                        .previous_valid_until
                        .is_some_and(|valid_until| now <= valid_until)
                    {
                        overlap_valid = true;
                    }
                }
            }
            if previous_seen && !overlap_valid {
                return Err(IdentityError::KeyRevoked);
            }
        }
        Ok(())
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

    fn token(coordinator: &NodeKeypair, id: &str) -> EnrollmentToken {
        let mut token = EnrollmentToken {
            token_id: id.to_string(),
            tenant: "acme".to_string(),
            trust_domain: "default".to_string(),
            coordinator_node_id: coordinator.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([7; 32]),
            signature: Signature::from_bytes([0; 64]),
        };
        token.sign(coordinator).unwrap();
        token
    }

    fn request(node: &NodeKeypair, token_id: &str, hostname: &str) -> EnrollmentRequest {
        let mut request = EnrollmentRequest {
            token_id: token_id.to_string(),
            node_id: node.node_id(),
            hostname: hostname.to_string(),
            labels: BTreeMap::from([("region".to_string(), "eu".to_string())]),
            tenant: "acme".to_string(),
            trust_domain: "default".to_string(),
            nonce: Nonce::from_bytes([9; 32]),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(node).unwrap();
        request
    }

    #[test]
    fn node_id_is_hex_public_key_with_fingerprint() {
        let keypair = key(1);
        let id = keypair.node_id();
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(NodeId::parse_hex(&hex).unwrap(), id);
        assert_eq!(id.fingerprint().len(), 16);
        assert_ne!(id.fingerprint(), key(2).node_id().fingerprint());
        assert!(NodeId::parse_hex("not-hex").is_err());
        assert!(NodeId::parse_hex(&hex.to_uppercase()).is_err());
        assert_eq!(id.to_string(), hex);
    }

    #[test]
    fn keypair_signs_and_verifies_and_debug_redacts_secret() {
        let keypair = key(3);
        let signature = keypair.sign(b"payload");
        assert!(keypair.node_id().verify(b"payload", &signature));
        assert!(!keypair.node_id().verify(b"other", &signature));
        assert!(!key(4).node_id().verify(b"payload", &signature));
        let debug = format!("{keypair:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains(
            &keypair
                .secret_bytes_for_store()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        ));
    }

    #[test]
    fn enrollment_token_verification_binds_coordinator_expiry_and_signature() {
        let coordinator = key(10);
        let mut token = token(&coordinator, "tok-1");
        token.verify(&coordinator.node_id(), now()).unwrap();
        assert_eq!(
            token.verify(&key(11).node_id(), now()),
            Err(IdentityError::WrongCoordinator)
        );
        assert_eq!(
            token.verify(&coordinator.node_id(), from_unix_secs(1_700_000_600)),
            Err(IdentityError::Expired)
        );
        token.tenant = "other".to_string();
        assert_eq!(
            token.verify(&coordinator.node_id(), now()),
            Err(IdentityError::InvalidSignature)
        );
    }

    #[test]
    fn enrollment_is_one_time_and_rejects_collisions() {
        let coordinator = key(10);
        let mut registry = EnrollmentRegistry::new();
        let node_a = key(20);
        let token_a = token(&coordinator, "tok-a");
        let request_a = request(&node_a, "tok-a", "web-1");
        let enrolled = registry
            .enroll_new(&token_a, &request_a, now(), &coordinator.node_id())
            .unwrap();
        assert_eq!(enrolled.status, EnrollmentStatus::Active);
        assert!(registry.is_active(&node_a.node_id()));
        assert_eq!(
            registry.enroll_new(&token_a, &request_a, now(), &coordinator.node_id()),
            Err(IdentityError::TokenAlreadyUsed)
        );

        // Same hostname, different node and token -> explicit hostname conflict.
        let node_b = key(21);
        let token_b = token(&coordinator, "tok-b");
        let request_b = request(&node_b, "tok-b", "web-1");
        assert_eq!(
            registry.enroll_new(&token_b, &request_b, now(), &coordinator.node_id()),
            Err(IdentityError::HostnameConflict("web-1".into()))
        );

        // Same node id under a different hostname/token -> duplicate NodeId.
        let token_c = token(&coordinator, "tok-c");
        let request_c = request(&node_a, "tok-c", "web-2");
        assert_eq!(
            registry.enroll_new(&token_c, &request_c, now(), &coordinator.node_id()),
            Err(IdentityError::DuplicateNodeId)
        );
    }

    #[test]
    fn enrollment_rejects_wrong_tenant_expired_token_and_bad_signature() {
        let coordinator = key(10);
        let node = key(20);
        let mut registry = EnrollmentRegistry::new();
        let token = token(&coordinator, "tok");
        let mut bad_request = request(&node, "tok", "web-1");
        bad_request.tenant = "other".into();
        bad_request.sign(&node).unwrap();
        assert_eq!(
            registry.enroll_new(&token, &bad_request, now(), &coordinator.node_id()),
            Err(IdentityError::WrongTenant)
        );
        let request = request(&node, "tok", "web-1");
        assert_eq!(
            registry.enroll_new(
                &token,
                &request,
                from_unix_secs(1_700_000_601),
                &coordinator.node_id()
            ),
            Err(IdentityError::Expired)
        );
        let mut bad = token.clone();
        bad.signature = Signature::from_bytes([1; 64]);
        assert_eq!(
            registry.enroll_new(&bad, &request, now(), &coordinator.node_id()),
            Err(IdentityError::InvalidSignature)
        );
    }

    #[test]
    fn reenrollment_replaces_old_key_and_decommission_revokes_locally() {
        let coordinator = key(10);
        let mut registry = EnrollmentRegistry::new();
        let old = key(20);
        let token_old = token(&coordinator, "tok-old");
        let req_old = request(&old, "tok-old", "web-1");
        registry
            .enroll_new(&token_old, &req_old, now(), &coordinator.node_id())
            .unwrap();

        let new = key(21);
        let token_new = token(&coordinator, "tok-new");
        let req_new = request(&new, "tok-new", "web-1");
        let replaced = registry
            .reenroll_replace(&token_new, &req_new, now(), &coordinator.node_id())
            .unwrap();
        assert_eq!(replaced.node_id, new.node_id());
        assert_eq!(
            registry.node(&old.node_id()).unwrap().status,
            EnrollmentStatus::Revoked
        );
        assert!(!registry.is_active(&old.node_id()));
        assert_eq!(
            registry.reenroll_replace(&token_new, &req_new, now(), &coordinator.node_id()),
            Err(IdentityError::TokenAlreadyUsed)
        );

        registry.decommission(&new.node_id(), now()).unwrap();
        assert_eq!(
            registry.node(&new.node_id()).unwrap().status,
            EnrollmentStatus::Decommissioned
        );
        assert!(registry.active_for_hostname("web-1").is_none());
    }

    #[test]
    fn rotation_overlap_stale_and_rollback_rules() {
        let old = key(30);
        let new = key(31);
        let older = key(32);
        let mut trust = TrustState::new(
            Some("acme".into()),
            Some("default".into()),
            &TrustAnchors::new([key(40).node_id()]),
        );
        trust
            .register_enrolled("web-1", old.node_id(), now())
            .unwrap();
        assert!(trust.accepts("web-1", &old.node_id(), now()));

        let mut statement = RotationStatement {
            hostname: "web-1".into(),
            old_node_id: old.node_id(),
            new_node_id: new.node_id(),
            sequence: 2,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_001_000),
            overlap_until: from_unix_secs(1_700_000_500),
            nonce: Nonce::from_bytes([11; 32]),
            old_signature: Signature::from_bytes([0; 64]),
            new_signature: Signature::from_bytes([0; 64]),
        };
        statement.sign(&old, &new).unwrap();
        trust.apply_rotation(&statement, now()).unwrap();
        assert!(trust.accepts("web-1", &new.node_id(), now()));
        assert!(trust.accepts("web-1", &old.node_id(), now()));
        assert!(!trust.accepts("web-1", &old.node_id(), from_unix_secs(1_700_000_501)));

        // Replay / stale sequence is rejected.
        assert_eq!(
            trust.apply_rotation(&statement, now()),
            Err(IdentityError::StaleRotation)
        );

        // Rollback with a higher sequence but the old key as "new" fails
        // because the old key is not the active key.
        let mut rollback = statement.clone();
        rollback.old_node_id = new.node_id();
        rollback.new_node_id = old.node_id();
        rollback.sequence = 3;
        rollback.sign(&new, &old).unwrap();
        assert!(matches!(
            trust.apply_rotation(&rollback, now()),
            Err(IdentityError::InvalidRotation(_)) | Err(IdentityError::StaleRotation)
        ));

        // A lower sequence from the active key is stale.
        let mut stale = statement.clone();
        stale.old_node_id = new.node_id();
        stale.new_node_id = older.node_id();
        stale.sequence = 2;
        stale.sign(&new, &older).unwrap();
        assert_eq!(
            trust.apply_rotation(&stale, now()),
            Err(IdentityError::StaleRotation)
        );
    }

    #[test]
    fn revocation_list_checks_signature_version_expiry_and_grace() {
        let issuer_key = key(50);
        let anchors = TrustAnchors::new([issuer_key.node_id()]);
        let mut trust = TrustState::new(Some("acme".into()), Some("default".into()), &anchors);
        let node = key(51);
        let mut list = RevocationList {
            version: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: issuer_key.node_id(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_001_000),
            entries: vec![RevocationEntry {
                node_id: node.node_id(),
                revoked_at: now(),
                grace_until: Some(from_unix_secs(1_700_000_100)),
                reason: "compromised".into(),
            }],
            signature: Signature::from_bytes([0; 64]),
        };
        list.sign(&issuer_key).unwrap();
        trust.apply_revocation_list(&list, now()).unwrap();
        assert!(!trust.is_revoked(&node.node_id(), now()));
        assert!(trust.is_revoked(&node.node_id(), from_unix_secs(1_700_000_100)));
        assert_eq!(
            trust.apply_revocation_list(&list, now()),
            Err(IdentityError::StaleRevocationList)
        );

        let mut expired = list.clone();
        expired.version = 2;
        expired.sign(&issuer_key).unwrap();
        assert_eq!(
            trust.apply_revocation_list(&expired, from_unix_secs(1_700_001_000)),
            Err(IdentityError::RevocationListExpired)
        );

        let mut untrusted = list.clone();
        untrusted.version = 2;
        untrusted.signature = Signature::from_bytes([0; 64]);
        assert_eq!(
            trust.apply_revocation_list(&untrusted, now()),
            Err(IdentityError::InvalidSignature)
        );

        trust
            .local_revoke(node.node_id(), now(), "local admin")
            .unwrap();
        assert!(trust.is_revoked(&node.node_id(), now()));
    }
    #[test]
    fn store_source_lifecycle_allows_external_trust_but_enforces_revocation_and_rotation() {
        let active = key(70).node_id();
        let previous = key(71).node_id();
        let revoked = key(72).node_id();
        let external = key(73).node_id();
        let mut state = IdentityState::default();
        state.trust.nodes.insert(
            "source-host".into(),
            NodeKeyState {
                hostname: "source-host".into(),
                active,
                previous: Some(previous),
                previous_valid_until: Some(from_unix_secs(1_700_000_100)),
                sequence: 2,
                updated_at: now(),
            },
        );
        // External store sources are authorized by separate store trust ...
        assert!(state.check_store_source_lifecycle(external, now()).is_ok());
        assert!(state.check_store_source_lifecycle(active, now()).is_ok());
        assert!(state
            .check_store_source_lifecycle(previous, from_unix_secs(1_700_000_050))
            .is_ok());
        assert!(state
            .check_store_source_lifecycle(previous, from_unix_secs(1_700_000_200))
            .is_err());
        state
            .trust
            .local_revoke(revoked, now(), "revoked source")
            .unwrap();
        assert!(state.check_store_source_lifecycle(revoked, now()).is_err());
    }

    #[test]
    fn trust_update_is_monotonic_and_rejects_stale_versions() {
        let first = key(60);
        let second = key(61);
        let anchors = TrustAnchors::new([first.node_id()]);
        let mut trust = TrustState::new(Some("acme".into()), Some("default".into()), &anchors);
        let next = TrustAnchors::new([second.node_id()]);
        trust.apply_trust_update(1, &next, Some(0), now()).unwrap();
        assert!(trust.trust_anchors().unwrap().contains(&second.node_id()));
        assert_eq!(
            trust.apply_trust_update(1, &next, None, now()),
            Err(IdentityError::StaleTrustUpdate)
        );
        assert!(matches!(
            trust.apply_trust_update(2, &TrustAnchors::default(), None, now()),
            Err(IdentityError::InvalidInput(_))
        ));
    }
}
