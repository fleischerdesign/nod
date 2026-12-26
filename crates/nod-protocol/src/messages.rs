//! Complete transport-neutral `nod-node/1` message set.
//!
//! Every message is strict (`deny_unknown_fields`), serializable through the
//! canonical JSON codec and validated with bounded strings/collections.

use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use nod_domain::artifact::{validate_nix_store_path, ArtifactHash};
pub use nod_domain::artifact::{ArtifactChunk, ArtifactManifest};
pub use nod_domain::build::lease::BuildLease;
pub use nod_domain::build::message::{
    BuildCancel, BuildClaim, BuildLeaseAck, BuildProgress, BuildStepResultAck,
};
pub use nod_domain::build::model::BuildStepResult as BuildStepResultMessage;
use nod_domain::cache::model::{CacheLimits, CacheManifest, CacheNamespace};
use nod_domain::cache::peer::CacheTier;
use nod_domain::canonical::{canonical_json_without_fields, canonicalize_value};
use nod_domain::capability::{CapabilityDescriptor, NodeCapabilityId};
use nod_domain::governance::PolicyDocument;
use nod_domain::identity::{
    EnrollmentRequest, EnrollmentResponse, NodeId, NodeKeypair, Nonce, RevocationList,
    RotationStatement, Signature,
};
use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck};
use nod_domain::store_path::{ChunkingSpec, StorePathLimits};
pub use nod_domain::store_path::{
    StoreClosurePage, StoreClosurePageRequest, StorePathChunkRequest, StorePathManifestChunkPage,
    StorePathManifestHeader, StorePathManifestRequest, StorePathScope,
};
use nod_domain::time::Timestamp;
use nod_domain::trust::{ApprovalAssertion, DelegationGrant, Principal, SignedRequest};

use crate::codec::{PROTOCOL_JSON_LIMITS, SUPPORTED_PROTOCOL_VERSIONS};
use crate::error::{validate_text, ProtocolErrorBody, ProtocolFailure};
use crate::handshake::{HandshakeFinish, NodeHello, NodeHelloAck};

const MAX_ID_LEN: usize = 256;
const MAX_TEXT_LEN: usize = 4096;
const MAX_VALUE_BYTES: usize = 2 * 1024 * 1024;
const MAX_ARTIFACT_CHUNK_BYTES: usize = 1024 * 1024;
const MAX_CACHE_CHUNK_WIRE_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHE_CHUNK_QUERY_ENTRIES: usize = 100_000;
const MAX_STORE_PATH_CHUNK_WIRE_BYTES: usize = 1024 * 1024;

/// Transport envelope carrying correlation metadata and one protocol message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    /// Protocol version used for this envelope.
    pub protocol_version: u32,
    /// Unique message id.
    pub message_id: String,
    /// Optional correlation id for request/response pairing.
    #[serde(default)]
    pub correlation_id: Option<String>,
    /// Message send time.
    pub sent_at: Timestamp,
    /// Message payload.
    pub message: Message,
}

impl Envelope {
    /// Validates envelope and payload fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&self.protocol_version) {
            return Err(ProtocolFailure::UnsupportedVersion(self.protocol_version));
        }
        validate_text("message_id", &self.message_id, MAX_ID_LEN, false)?;
        if let Some(correlation) = &self.correlation_id {
            validate_text("correlation_id", correlation, MAX_ID_LEN, false)?;
        }
        self.message.validate()
    }
}

/// All `nod-node/1` messages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Message {
    /// Handshake hello.
    Hello(NodeHello),
    /// Handshake acknowledgement.
    HelloAck(NodeHelloAck),
    /// Handshake finish proof.
    HandshakeFinish(HandshakeFinish),
    /// Request capability descriptors.
    CapabilitiesGet(CapabilitiesGet),
    /// Signed capability descriptor update.
    CapabilitiesUpdate(CapabilitiesUpdate),
    /// Heartbeat.
    Heartbeat(Heartbeat),
    /// Presence announcement.
    Presence(Presence),
    /// Signed node config update.
    ConfigUpdate(ConfigUpdate),
    /// Signed policy update.
    PolicyUpdate(PolicyUpdate),
    /// Signed trust-anchor/revocation update.
    TrustUpdate(TrustUpdate),
    /// Enrollment request.
    EnrollmentRequest(EnrollmentRequest),
    /// Enrollment response.
    EnrollmentResponse(EnrollmentResponse),
    /// Signed key rotation statement.
    KeyRotation(RotationStatement),
    /// Signed revocation list.
    KeyRevocation(RevocationList),
    /// Operation request.
    OperationRequest(Box<OperationRequest>),
    /// Operation accepted.
    OperationAccepted(OperationAccepted),
    /// Operation progress.
    OperationProgress(OperationProgress),
    /// Operation result.
    OperationResult(OperationResult),
    /// Operation error.
    OperationError(OperationError),
    /// Safe cancellation request.
    OperationCancel(OperationCancel),
    /// Operation cancelled at a safe point.
    OperationCancelled(OperationCancelled),
    /// Event subscription request.
    EventSubscribe(EventSubscribe),
    /// Sequenced event.
    Event(EventMessage),
    /// Event unsubscribe request.
    EventUnsubscribe(EventUnsubscribe),
    /// Subscription accepted.
    SubscriptionAccepted(SubscriptionAccepted),
    /// Subscription closed.
    SubscriptionClosed(SubscriptionClosed),
    /// Artifact manifest.
    ArtifactManifest(ArtifactManifest),
    /// Artifact pull request.
    ArtifactPull(ArtifactPull),
    /// Artifact chunk data.
    ArtifactChunk(ArtifactChunkData),
    /// Artifact verification request.
    ArtifactVerify(ArtifactVerify),
    /// Artifact verification result.
    ArtifactVerifyResult(ArtifactVerifyResult),
    /// Blob serve request.
    BlobServe(BlobServe),
    /// Blob serve chunk.
    BlobServeChunk(BlobServeChunk),
    /// Authorized cache peer manifest request.
    CacheManifestRequest(CacheManifestRequest),
    /// Authorized cache peer manifest response.
    CacheManifestResponse(Box<CacheManifestResponse>),
    /// Authorized cache peer chunk stream request.
    CacheChunkRequest(CacheChunkRequest),
    /// One verified raw chunk in a cache peer stream.
    CacheChunkData(CacheChunkData),
    /// Terminal marker for a cache peer chunk stream.
    CacheChunkEnd(CacheChunkEnd),
    /// Core/cache store-path closure page request (`store-path-v1`).
    StoreClosurePageRequest(StoreClosurePageRequest),
    /// Signed store-path closure page response.
    StoreClosurePage(StoreClosurePage),
    /// Store-path manifest stream request (`store-path-v1`).
    StorePathManifestRequest(StorePathManifestRequest),
    /// Store-path manifest header response.
    StorePathManifestHeader(StorePathManifestHeader),
    /// Store-path manifest chunk descriptor page.
    StorePathManifestChunkPage(StorePathManifestChunkPage),
    /// Store-path chunk stream request.
    StorePathChunkRequest(StorePathChunkRequest),
    /// One verified raw store-path chunk.
    StorePathChunkData(StorePathChunkData),
    /// Terminal marker for a store-path chunk stream.
    StorePathChunkEnd(StorePathChunkEnd),
    /// Build request.
    BuildRequest(BuildRequest),
    /// Build result.
    BuildResult(BuildResult),
    /// Signed distributed build lease (`build-graph-v1`).
    BuildLease(Box<BuildLease>),
    /// Lease acceptance/queueing acknowledgement.
    BuildLeaseAck(BuildLeaseAck),
    /// Builder pull-mode claim request.
    BuildClaim(Box<BuildClaim>),
    /// Builder progress/heartbeat and lease-renewal request.
    BuildProgress(Box<BuildProgress>),
    /// Coordinator lease/campaign cancellation.
    BuildCancel(Box<BuildCancel>),
    /// Signed terminal per-step build result.
    BuildStepResult(Box<BuildStepResultMessage>),
    /// Coordinator step-result acknowledgement.
    BuildStepResultAck(BuildStepResultAck),
    /// Audit record.
    AuditRecord(AuditRecord),
    /// Audit forwarding batch.
    AuditForward(AuditForward),
    AuditAck(AuditAck),
    /// Desired-state update.
    DesiredStateUpdate(DesiredStateUpdate),
    /// Desired-state update acknowledgement.
    DesiredStateAck(DesiredStateAck),
    /// Lease renewal.
    LeaseRenew(LeaseRenew),
    /// Lease revocation.
    LeaseRevoke(LeaseRevoke),
    /// Lease renewal/revocation acknowledgement.
    LeaseAck(LeaseAck),
    /// Health probe.
    HealthProbe(HealthProbe),
    /// Health result.
    HealthResult(HealthResult),
    /// Signed target-side pull execution permit (`gitops-permit-v1`).
    #[serde(rename = "gitops_permit")]
    GitOpsPermit(Box<GitOpsPermit>),
    /// Pull permit acceptance/rejection acknowledgement.
    #[serde(rename = "gitops_permit_ack")]
    GitOpsPermitAck(GitOpsPermitAck),
}

impl Message {
    /// Validates message payload fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        match self {
            Message::Hello(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::HelloAck(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::HandshakeFinish(value) => validate_finish(value),
            Message::CapabilitiesGet(value) => value.validate(),
            Message::CapabilitiesUpdate(value) => value.validate(),
            Message::Heartbeat(value) => value.validate(),
            Message::Presence(value) => value.validate(),
            Message::ConfigUpdate(value) => value.validate(),
            Message::PolicyUpdate(value) => value.validate(),
            Message::TrustUpdate(value) => value.validate(),
            Message::EnrollmentRequest(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::EnrollmentResponse(_) => Ok(()),
            Message::KeyRotation(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::KeyRevocation(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::OperationRequest(value) => value.validate(),
            Message::OperationAccepted(value) => value.validate(),
            Message::OperationProgress(value) => value.validate(),
            Message::OperationResult(value) => value.validate(),
            Message::OperationError(value) => value.validate(),
            Message::OperationCancel(value) => value.validate(),
            Message::OperationCancelled(value) => value.validate(),
            Message::EventSubscribe(value) => value.validate(),
            Message::Event(value) => value.validate(),
            Message::EventUnsubscribe(value) => value.validate(),
            Message::SubscriptionAccepted(value) => value.validate(),
            Message::SubscriptionClosed(value) => value.validate(),
            Message::ArtifactManifest(value) => value
                .validate()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::ArtifactPull(value) => value.validate(),
            Message::ArtifactChunk(value) => value.validate(),
            Message::ArtifactVerify(value) => value.validate(),
            Message::ArtifactVerifyResult(value) => value.validate(),
            Message::BlobServe(value) => value.validate(),
            Message::BlobServeChunk(value) => value.validate(),
            Message::CacheManifestRequest(value) => value.validate(),
            Message::CacheManifestResponse(value) => value.validate(),
            Message::CacheChunkRequest(value) => value.validate(),
            Message::CacheChunkData(value) => value.validate(),
            Message::CacheChunkEnd(value) => value.validate(),
            Message::StoreClosurePageRequest(value) => value
                .validate(&StorePathLimits::default())
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::StoreClosurePage(value) => value
                .validate_structure(&StorePathLimits::default())
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::StorePathManifestRequest(value) => value
                .validate()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::StorePathManifestHeader(value) => value
                .validate(&StorePathLimits::default())
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::StorePathManifestChunkPage(value) => validate_store_path_chunk_page(value),
            Message::StorePathChunkRequest(value) => value
                .validate(&StorePathLimits::default())
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::StorePathChunkData(value) => value.validate(),
            Message::StorePathChunkEnd(value) => value.validate(),
            Message::BuildRequest(value) => value.validate(),
            Message::BuildResult(value) => value.validate(),
            Message::BuildLease(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildLeaseAck(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildClaim(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildProgress(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildCancel(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildStepResult(value) => value
                .validate()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::BuildStepResultAck(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::AuditRecord(value) => value.validate(),
            Message::AuditForward(value) => value.validate(),
            Message::AuditAck(value) => value.validate(),
            Message::DesiredStateUpdate(value) => value.validate(),
            Message::DesiredStateAck(value) => value.validate(),
            Message::LeaseRenew(value) => value.validate(),
            Message::LeaseRevoke(value) => value.validate(),
            Message::LeaseAck(value) => value.validate(),
            Message::HealthProbe(value) => value.validate(),
            Message::HealthResult(value) => value.validate(),
            Message::GitOpsPermit(value) => value
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
            Message::GitOpsPermitAck(value) => value
                .validate()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string())),
        }
    }
}

fn validate_finish(finish: &HandshakeFinish) -> Result<(), ProtocolFailure> {
    if finish.ack_digest.len() != 64 || !finish.ack_digest.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ProtocolFailure::InvalidMessage(
            "ack_digest must be 64 hex characters".into(),
        ));
    }
    Ok(())
}

fn validate_value(field: &str, value: &Value) -> Result<(), ProtocolFailure> {
    let bytes = serde_json::to_vec(value)
        .map_err(|error| ProtocolFailure::InvalidMessage(format!("{field}: {error}")))?;
    if bytes.len() > MAX_VALUE_BYTES {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} exceeds {MAX_VALUE_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_collection(field: &str, len: usize, max: usize) -> Result<(), ProtocolFailure> {
    if len > max {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} exceeds {max} entries"
        )));
    }
    Ok(())
}

fn validate_principals(field: &str, principals: &[Principal]) -> Result<(), ProtocolFailure> {
    validate_collection(field, principals.len(), 32)?;
    for principal in principals {
        principal
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(format!("{field}: {error}")))?;
    }
    Ok(())
}

fn validate_descriptors(
    field: &str,
    descriptors: &[CapabilityDescriptor],
) -> Result<(), ProtocolFailure> {
    validate_collection(field, descriptors.len(), 256)?;
    let mut ids = BTreeSet::new();
    for descriptor in descriptors {
        descriptor
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(format!("{field}: {error}")))?;
        if !ids.insert(descriptor.id.clone()) {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "{field}: duplicate capability {}",
                descriptor.id
            )));
        }
    }
    Ok(())
}

fn sign_fields<T: Serialize>(
    value: &T,
    keypair: &NodeKeypair,
    fields: &[&str],
) -> Result<Signature, ProtocolFailure> {
    let bytes = canonical_json_without_fields(value, fields)?;
    Ok(keypair.sign(&bytes))
}

fn verify_fields<T: Serialize>(
    value: &T,
    signer: &NodeId,
    signature: &Signature,
    fields: &[&str],
) -> Result<(), ProtocolFailure> {
    let bytes = canonical_json_without_fields(value, fields)?;
    if signer.verify(&bytes, signature) {
        Ok(())
    } else {
        Err(ProtocolFailure::InvalidMessage(
            "signature verification failed".into(),
        ))
    }
}

fn check_window(
    issued_at: Timestamp,
    expires_at: Timestamp,
    now: Timestamp,
) -> Result<(), ProtocolFailure> {
    if expires_at <= issued_at {
        return Err(ProtocolFailure::InvalidMessage(
            "expires_at must be after issued_at".into(),
        ));
    }
    if now < issued_at && (issued_at - now).num_seconds() > nod_domain::trust::MAX_CLOCK_SKEW_SECS {
        return Err(ProtocolFailure::Timeout);
    }
    if now >= expires_at {
        return Err(ProtocolFailure::Timeout);
    }
    Ok(())
}

fn validate_optional_text(
    field: &str,
    value: &Option<String>,
    max_len: usize,
    allow_spaces: bool,
) -> Result<(), ProtocolFailure> {
    if let Some(value) = value {
        validate_text(field, value, max_len, allow_spaces)?;
    }
    Ok(())
}

fn validate_timestamp_order(
    issued_at: Timestamp,
    expires_at: Timestamp,
) -> Result<(), ProtocolFailure> {
    if expires_at <= issued_at {
        return Err(ProtocolFailure::InvalidMessage(
            "expires_at must be after issued_at".into(),
        ));
    }
    Ok(())
}

/// Request current capability descriptors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesGet {
    /// Request id.
    pub request_id: String,
}

impl CapabilitiesGet {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)
    }
}

/// Signed capability descriptor update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesUpdate {
    /// Node whose capabilities changed.
    pub node_id: NodeId,
    /// Monotonic version.
    pub version: u64,
    /// Capability descriptors.
    pub capabilities: Vec<CapabilityDescriptor>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl CapabilitiesUpdate {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "capabilities update version must be greater than zero".into(),
            ));
        }
        validate_descriptors("capabilities", &self.capabilities)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the update.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.node_id {
            return Err(ProtocolFailure::InvalidMessage(
                "capabilities update signer mismatch".into(),
            ));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.node_id, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Heartbeat message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Heartbeat {
    /// Sending node.
    pub node_id: NodeId,
    /// Monotonic heartbeat sequence.
    pub sequence: u64,
    /// Send time.
    pub sent_at: Timestamp,
}

impl Heartbeat {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.sequence == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "heartbeat sequence must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Presence announcement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Presence {
    /// Node id.
    pub node_id: NodeId,
    /// Whether the node is online.
    pub online: bool,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Send time.
    pub sent_at: Timestamp,
}

impl Presence {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_optional_text("tenant", &self.tenant, 256, false)
    }
}

/// Signed config update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfigUpdate {
    /// Monotonic config version.
    pub version: u64,
    /// Digest of the signed config document.
    pub config_digest: String,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl ConfigUpdate {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "config update version must be greater than zero".into(),
            ));
        }
        validate_text("config_digest", &self.config_digest, 256, false)?;
        validate_optional_text("tenant", &self.tenant, 256, false)?;
        validate_optional_text("trust_domain", &self.trust_domain, 256, false)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the update.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Signed policy update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyUpdate {
    /// Monotonic policy version.
    pub version: u64,
    /// Signed platform/tenant policy document.
    pub policy: PolicyDocument,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl PolicyUpdate {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "policy update version must be greater than zero".into(),
            ));
        }
        self.policy
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_optional_text("tenant", &self.tenant, 256, false)?;
        validate_optional_text("trust_domain", &self.trust_domain, 256, false)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the update.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Signed trust-anchor/revocation update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TrustUpdate {
    /// Monotonic trust version.
    pub version: u64,
    /// Trust anchors.
    #[serde(default)]
    pub trust_anchors: Vec<NodeId>,
    /// Optional revocation list version reference.
    #[serde(default)]
    pub revocation_list_version: Option<u64>,
    /// Optional revocation list digest.
    #[serde(default)]
    pub revocation_digest: Option<String>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl TrustUpdate {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "trust update version must be greater than zero".into(),
            ));
        }
        validate_collection("trust_anchors", self.trust_anchors.len(), 256)?;
        validate_optional_text("revocation_digest", &self.revocation_digest, 256, false)?;
        validate_optional_text("tenant", &self.tenant, 256, false)?;
        validate_optional_text("trust_domain", &self.trust_domain, 256, false)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the update.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Operation request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationRequest {
    /// Unique operation id.
    pub operation_id: String,
    /// Caller idempotency key.
    pub idempotency_key: String,
    /// Required capability.
    pub capability: NodeCapabilityId,
    /// Optional capability descriptor version.
    #[serde(default)]
    pub capability_version: Option<String>,
    /// Target host/fleet.
    pub target: String,
    /// Operation arguments (catalog-schema-compatible JSON).
    pub arguments: Value,
    /// Actor chain from authority to requester.
    pub actor_chain: Vec<Principal>,
    /// Optional delegation grant.
    #[serde(default)]
    pub delegation_grant: Option<DelegationGrant>,
    /// Optional plan hash.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Optional signed approval assertion.
    #[serde(default)]
    pub approval_assertion: Option<ApprovalAssertion>,
    /// Optional authority epoch.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Request issue time.
    pub issued_at: Timestamp,
    /// Fresh request nonce.
    pub nonce: Nonce,
    /// Signing node id.
    pub signer: NodeId,
    /// Request deadline.
    pub deadline: Timestamp,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl OperationRequest {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        validate_text("idempotency_key", &self.idempotency_key, MAX_ID_LEN, false)?;
        if self.idempotency_key.contains('|') {
            return Err(ProtocolFailure::InvalidMessage(
                "idempotency_key must not contain `|`".into(),
            ));
        }
        validate_optional_text("capability_version", &self.capability_version, 64, false)?;
        validate_text("target", &self.target, MAX_ID_LEN, false)?;
        validate_value("arguments", &self.arguments)?;
        validate_principals("actor_chain", &self.actor_chain)?;
        if self.actor_chain.is_empty() {
            return Err(ProtocolFailure::InvalidMessage(
                "actor_chain must not be empty".into(),
            ));
        }
        validate_optional_text("plan_hash", &self.plan_hash, MAX_ID_LEN, false)?;
        validate_optional_text("tenant", &self.tenant, 256, false)?;
        validate_optional_text("trust_domain", &self.trust_domain, 256, false)?;
        validate_timestamp_order(self.issued_at, self.deadline)?;
        if let Some(grant) = &self.delegation_grant {
            grant
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        }
        if let Some(assertion) = &self.approval_assertion {
            assertion
                .validate_fields()
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        }
        Ok(())
    }

    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, ProtocolFailure> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))
    }

    /// Signs the request with the node key.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if self.signer != keypair.node_id() {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        let bytes = self.signing_bytes()?;
        self.signature = keypair.sign(&bytes);
        Ok(())
    }

    /// Verifies the request signature and time window.
    pub fn verify_signature(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        let bytes = self.signing_bytes()?;
        if !self.signer.verify(&bytes, &self.signature) {
            return Err(ProtocolFailure::InvalidMessage(
                "invalid operation request signature".into(),
            ));
        }
        check_window(self.issued_at, self.deadline, now)
    }

    /// Converts the wire request into the domain signed-request model.
    pub fn to_signed_request(&self) -> SignedRequest {
        SignedRequest {
            request_id: self.operation_id.clone(),
            operation: self.capability.as_str().to_string(),
            capability: self.capability.clone(),
            target: self.target.clone(),
            plan_hash: self.plan_hash.clone(),
            authority_epoch: self.authority_epoch,
            tenant: self.tenant.clone(),
            trust_domain: self.trust_domain.clone(),
            actor_chain: self.actor_chain.clone(),
            delegation_grant: self.delegation_grant.clone(),
            approval_assertion: self.approval_assertion.clone(),
            issued_at: self.issued_at,
            deadline: self.deadline,
            nonce: self.nonce,
            signer: self.signer,
            signature: self.signature,
        }
    }
}

/// Operation accepted acknowledgement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationAccepted {
    /// Operation id.
    pub operation_id: String,
    /// Acceptance time.
    pub accepted_at: Timestamp,
    /// Effective deadline.
    pub deadline: Timestamp,
}

impl OperationAccepted {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)
    }
}

/// Operation progress notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationProgress {
    /// Operation id.
    pub operation_id: String,
    /// Monotonic progress sequence.
    pub sequence: u64,
    /// Current step label.
    pub step: String,
    /// Host name, when per-host.
    #[serde(default)]
    pub host: Option<String>,
    /// Optional detail message.
    #[serde(default)]
    pub message: Option<String>,
    /// Optional percent complete (0..=100).
    #[serde(default)]
    pub percent: Option<u8>,
}

impl OperationProgress {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        validate_text("step", &self.step, 128, false)?;
        validate_optional_text("host", &self.host, MAX_ID_LEN, false)?;
        validate_optional_text("message", &self.message, MAX_TEXT_LEN, true)?;
        if self.percent.is_some_and(|percent| percent > 100) {
            return Err(ProtocolFailure::InvalidMessage(
                "progress percent must be 0..=100".into(),
            ));
        }
        Ok(())
    }
}

/// Operation result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationResult {
    /// Operation id.
    pub operation_id: String,
    /// Caller idempotency key.
    pub idempotency_key: String,
    /// Completion time.
    pub completed_at: Timestamp,
    /// Result payload (catalog-schema-compatible JSON).
    pub result: Value,
    /// Optional duration.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

impl OperationResult {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        validate_text("idempotency_key", &self.idempotency_key, MAX_ID_LEN, false)?;
        validate_value("result", &self.result)
    }
}

/// Operation error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationError {
    /// Operation id.
    pub operation_id: String,
    /// Stable protocol error body.
    pub error: ProtocolErrorBody,
}

impl OperationError {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        self.error.validate()
    }
}

/// Safe cancellation request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationCancel {
    /// Operation id.
    pub operation_id: String,
    /// Request time.
    pub requested_at: Timestamp,
    /// Optional reason.
    #[serde(default)]
    pub reason: Option<String>,
}

impl OperationCancel {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        validate_optional_text("reason", &self.reason, MAX_TEXT_LEN, true)
    }
}

/// Operation cancelled at a safe point.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OperationCancelled {
    /// Operation id.
    pub operation_id: String,
    /// Cancellation time.
    pub cancelled_at: Timestamp,
    /// Whether cancellation occurred at a safe point.
    pub safe_point: bool,
    /// Final state description.
    pub final_state: String,
}

impl OperationCancelled {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("operation_id", &self.operation_id, MAX_ID_LEN, false)?;
        validate_text("final_state", &self.final_state, MAX_TEXT_LEN, true)
    }
}

/// Event subscription request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventSubscribe {
    /// Subscription id.
    pub subscription_id: String,
    /// Stream name.
    pub stream: String,
    /// Optional replay cursor.
    #[serde(default)]
    pub after_cursor: Option<String>,
    /// Optional event kind filter.
    #[serde(default)]
    pub kinds: Vec<String>,
}

impl EventSubscribe {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("subscription_id", &self.subscription_id, MAX_ID_LEN, false)?;
        validate_text("stream", &self.stream, 128, false)?;
        validate_optional_text("after_cursor", &self.after_cursor, MAX_ID_LEN, false)?;
        validate_collection("kinds", self.kinds.len(), 128)?;
        for kind in &self.kinds {
            validate_text("kinds", kind, 128, false)?;
        }
        Ok(())
    }
}

/// Sequenced event message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventMessage {
    /// Subscription id.
    pub subscription_id: String,
    /// Monotonic sequence.
    pub sequence: u64,
    /// Event kind.
    pub kind: String,
    /// Event payload.
    pub payload: Value,
    /// Event time.
    pub at: Timestamp,
}

impl EventMessage {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("subscription_id", &self.subscription_id, MAX_ID_LEN, false)?;
        validate_text("kind", &self.kind, 128, false)?;
        validate_value("payload", &self.payload)
    }
}

/// Event unsubscribe request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventUnsubscribe {
    /// Subscription id.
    pub subscription_id: String,
}

impl EventUnsubscribe {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("subscription_id", &self.subscription_id, MAX_ID_LEN, false)
    }
}

/// Subscription accepted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionAccepted {
    /// Subscription id.
    pub subscription_id: String,
    /// Stream name.
    pub stream: String,
}

impl SubscriptionAccepted {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("subscription_id", &self.subscription_id, MAX_ID_LEN, false)?;
        validate_text("stream", &self.stream, 128, false)
    }
}

/// Subscription closed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionClosed {
    /// Subscription id.
    pub subscription_id: String,
    /// Close reason.
    pub reason: String,
}

impl SubscriptionClosed {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("subscription_id", &self.subscription_id, MAX_ID_LEN, false)?;
        validate_text("reason", &self.reason, 128, false)
    }
}

/// Artifact pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPull {
    /// Transfer id.
    pub transfer_id: String,
    /// Artifact id.
    pub artifact_id: String,
    /// Expected content hash.
    pub content_hash: String,
    /// Optional resume chunk index.
    #[serde(default)]
    pub resume_from_chunk: Option<u32>,
}

impl ArtifactPull {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("transfer_id", &self.transfer_id, MAX_ID_LEN, false)?;
        validate_text("artifact_id", &self.artifact_id, MAX_ID_LEN, false)?;
        validate_hash("content_hash", &self.content_hash)
    }
}

/// Artifact chunk data message (base64 payload, bounded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactChunkData {
    /// Transfer id.
    pub transfer_id: String,
    /// Artifact id.
    pub artifact_id: String,
    /// Chunk index.
    pub index: u32,
    /// Byte offset.
    pub offset: u64,
    /// Base64-encoded chunk bytes.
    pub data_base64: String,
    /// Chunk content hash.
    pub hash: String,
}

impl ArtifactChunkData {
    /// Validates fields and decoded chunk size.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("transfer_id", &self.transfer_id, MAX_ID_LEN, false)?;
        validate_text("artifact_id", &self.artifact_id, MAX_ID_LEN, false)?;
        validate_hash("hash", &self.hash)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&self.data_base64)
            .map_err(|_| {
                ProtocolFailure::InvalidMessage("artifact chunk is not valid base64".into())
            })?;
        if decoded.len() > MAX_ARTIFACT_CHUNK_BYTES {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "artifact chunk exceeds {MAX_ARTIFACT_CHUNK_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// Artifact verification request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVerify {
    /// Transfer id.
    pub transfer_id: String,
    /// Artifact id.
    pub artifact_id: String,
    /// Expected content hash.
    pub expected_hash: String,
}

impl ArtifactVerify {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("transfer_id", &self.transfer_id, MAX_ID_LEN, false)?;
        validate_text("artifact_id", &self.artifact_id, MAX_ID_LEN, false)?;
        validate_hash("expected_hash", &self.expected_hash)
    }
}

/// Artifact verification result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactVerifyResult {
    /// Transfer id.
    pub transfer_id: String,
    /// Artifact id.
    pub artifact_id: String,
    /// Verification outcome.
    pub verified: bool,
    /// Bytes received.
    pub bytes_received: u64,
    /// Optional error body.
    #[serde(default)]
    pub error: Option<ProtocolErrorBody>,
}

impl ArtifactVerifyResult {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("transfer_id", &self.transfer_id, MAX_ID_LEN, false)?;
        validate_text("artifact_id", &self.artifact_id, MAX_ID_LEN, false)?;
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}

/// Blob serve request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlobServe {
    /// Request id.
    pub request_id: String,
    /// Blob content hash.
    pub blob_hash: String,
    /// Optional chunk index selection.
    #[serde(default)]
    pub chunks: Option<Vec<u32>>,
}

impl BlobServe {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        validate_hash("blob_hash", &self.blob_hash)?;
        if let Some(chunks) = &self.chunks {
            validate_collection("chunks", chunks.len(), 100_000)?;
        }
        Ok(())
    }
}

/// Blob serve chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BlobServeChunk {
    /// Request id.
    pub request_id: String,
    /// Blob content hash.
    pub blob_hash: String,
    /// Chunk index.
    pub index: u32,
    /// Base64-encoded bytes.
    pub data_base64: String,
    /// Chunk content hash.
    pub hash: String,
}

impl BlobServeChunk {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        validate_hash("blob_hash", &self.blob_hash)?;
        validate_hash("hash", &self.hash)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&self.data_base64)
            .map_err(|_| {
                ProtocolFailure::InvalidMessage("blob chunk is not valid base64".into())
            })?;
        if decoded.len() > MAX_ARTIFACT_CHUNK_BYTES {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "blob chunk exceeds {MAX_ARTIFACT_CHUNK_BYTES} bytes"
            )));
        }
        Ok(())
    }
}

/// Authorized cache peer manifest request (namespace + store path; never a
/// hash-only oracle).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheManifestRequest {
    /// Request id echoed in the response/error.
    pub request_id: String,
    /// Cache namespace requested.
    pub namespace: CacheNamespace,
    /// Nix store path requested.
    pub store_path: String,
    /// Optional derivation store path hint for policy-gated build-through.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deriver: Option<String>,
}

impl CacheManifestRequest {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        self.namespace
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_nix_store_path(&self.store_path)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if let Some(deriver) = &self.deriver {
            nod_domain::cache::keys::validate_derivation_path(deriver)
                .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        }
        Ok(())
    }
}

/// Authorized cache peer manifest response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheManifestResponse {
    /// Request id echoed from the request.
    pub request_id: String,
    /// Namespace of the manifest.
    pub namespace: CacheNamespace,
    /// Store path of the manifest.
    pub store_path: String,
    /// Canonical manifest.
    pub manifest: CacheManifest,
    /// Canonical manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Serving tier (Tier 0, Tier 1b or Tier 2).
    pub tier: CacheTier,
}

impl CacheManifestResponse {
    /// Validates fields and manifest hash binding.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        self.namespace
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_nix_store_path(&self.store_path)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if !self.tier.is_peer_servable() {
            return Err(ProtocolFailure::InvalidMessage(
                "cache manifest response tier must be tier0 or tier2".into(),
            ));
        }
        if self.manifest.namespace != self.namespace || self.manifest.store_path != self.store_path
        {
            return Err(ProtocolFailure::InvalidMessage(
                "cache manifest response namespace/store path mismatch".into(),
            ));
        }
        self.manifest
            .validate(&CacheLimits::default())
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        let actual = self
            .manifest
            .manifest_hash()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if actual != self.manifest_hash {
            return Err(ProtocolFailure::InvalidMessage(
                "cache manifest response manifest_hash mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Authorized cache peer chunk stream request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheChunkRequest {
    /// Request id echoed in chunk/end/error messages.
    pub request_id: String,
    /// Cache namespace requested.
    pub namespace: CacheNamespace,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Requested chunk indices; empty requests all chunks.
    #[serde(default)]
    pub chunks: Vec<u32>,
}

impl CacheChunkRequest {
    /// Validates fields and bounds.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        self.namespace
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_nix_store_path(&self.store_path)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if self.chunks.len() > MAX_CACHE_CHUNK_QUERY_ENTRIES {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "cache chunk request exceeds {MAX_CACHE_CHUNK_QUERY_ENTRIES} indices"
            )));
        }
        let mut seen = BTreeSet::new();
        for index in &self.chunks {
            if !seen.insert(*index) {
                return Err(ProtocolFailure::InvalidMessage(
                    "cache chunk request contains duplicate indices".into(),
                ));
            }
        }
        Ok(())
    }
}

/// One verified raw chunk in a cache peer stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheChunkData {
    /// Request id.
    pub request_id: String,
    /// Namespace of the authorized manifest.
    pub namespace: CacheNamespace,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Chunk index in the manifest.
    pub chunk_index: u32,
    /// Raw BLAKE3 chunk content hash.
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
    /// Base64-encoded raw chunk bytes.
    pub data_base64: String,
}

impl CacheChunkData {
    /// Validates fields and bounded chunk payload.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        self.namespace
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_nix_store_path(&self.store_path)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if self.raw_len == 0 || self.raw_len > MAX_CACHE_CHUNK_WIRE_BYTES as u64 {
            return Err(ProtocolFailure::InvalidMessage(
                "cache chunk raw_len is outside the wire bound".into(),
            ));
        }
        if self.data_base64.len() > MAX_CACHE_CHUNK_WIRE_BYTES * 2 {
            return Err(ProtocolFailure::InvalidMessage(
                "cache chunk base64 payload exceeds bound".into(),
            ));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&self.data_base64)
            .map_err(|_| {
                ProtocolFailure::InvalidMessage("cache chunk is not valid base64".into())
            })?;
        if decoded.len() > MAX_CACHE_CHUNK_WIRE_BYTES {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "cache chunk exceeds {MAX_CACHE_CHUNK_WIRE_BYTES} bytes"
            )));
        }
        if decoded.len() as u64 != self.raw_len {
            return Err(ProtocolFailure::InvalidMessage(
                "cache chunk raw_len does not match decoded length".into(),
            ));
        }
        Ok(())
    }
}

/// Terminal marker for a cache peer chunk stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CacheChunkEnd {
    /// Request id.
    pub request_id: String,
    /// Chunks sent in the stream.
    pub chunks_sent: u32,
    /// Raw bytes sent in the stream.
    pub bytes_sent: u64,
}

impl CacheChunkEnd {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)
    }
}

/// One verified raw chunk in a store-path chunk stream (wire base64 form).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathChunkData {
    /// Request id.
    pub request_id: String,
    /// Authorization scope of the authorized manifest.
    pub scope: StorePathScope,
    /// Store path of the authorized manifest.
    pub store_path: String,
    /// Authorized manifest hash.
    pub manifest_hash: ArtifactHash,
    /// Chunk index in the manifest.
    pub chunk_index: u32,
    /// Raw BLAKE3 chunk content hash.
    pub content_hash: ArtifactHash,
    /// Raw chunk length in bytes.
    pub raw_len: u64,
    /// Base64-encoded raw chunk bytes.
    pub data_base64: String,
}

impl StorePathChunkData {
    /// Validates fields and bounded chunk payload.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)?;
        self.scope
            .validate()
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        validate_nix_store_path(&self.store_path)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
        if self.raw_len == 0 || self.raw_len > MAX_STORE_PATH_CHUNK_WIRE_BYTES as u64 {
            return Err(ProtocolFailure::InvalidMessage(
                "store-path chunk raw_len is outside the wire bound".into(),
            ));
        }
        if self.data_base64.len() > MAX_STORE_PATH_CHUNK_WIRE_BYTES * 2 {
            return Err(ProtocolFailure::InvalidMessage(
                "store-path chunk base64 payload exceeds bound".into(),
            ));
        }
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&self.data_base64)
            .map_err(|_| {
                ProtocolFailure::InvalidMessage("store-path chunk is not valid base64".into())
            })?;
        if decoded.len() > MAX_STORE_PATH_CHUNK_WIRE_BYTES {
            return Err(ProtocolFailure::InvalidMessage(format!(
                "store-path chunk exceeds {MAX_STORE_PATH_CHUNK_WIRE_BYTES} bytes"
            )));
        }
        if decoded.len() as u64 != self.raw_len {
            return Err(ProtocolFailure::InvalidMessage(
                "store-path chunk raw_len does not match decoded length".into(),
            ));
        }
        Ok(())
    }
}

/// Terminal marker for a store-path chunk stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StorePathChunkEnd {
    /// Request id.
    pub request_id: String,
    /// Chunks sent in the stream.
    pub chunks_sent: u32,
    /// Raw bytes sent in the stream.
    pub bytes_sent: u64,
}

impl StorePathChunkEnd {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("request_id", &self.request_id, MAX_ID_LEN, false)
    }
}

fn validate_store_path_chunk_page(
    page: &StorePathManifestChunkPage,
) -> Result<(), ProtocolFailure> {
    validate_text("request_id", &page.request_id, MAX_ID_LEN, false)?;
    page.scope
        .validate()
        .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
    validate_nix_store_path(&page.store_path)
        .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))?;
    let limits = StorePathLimits::default();
    if page.chunks.len() > limits.max_closure_page_entries {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "store-path manifest chunk page exceeds {} chunks",
            limits.max_closure_page_entries
        )));
    }
    if page.chunks.is_empty() && !page.complete {
        return Err(ProtocolFailure::InvalidMessage(
            "non-final store-path manifest chunk page must not be empty".into(),
        ));
    }
    let spec = ChunkingSpec::default();
    for chunk in &page.chunks {
        if chunk.raw_len == 0 || chunk.raw_len > u64::from(spec.max) {
            return Err(ProtocolFailure::InvalidMessage(
                "store-path manifest chunk length is outside defaults".into(),
            ));
        }
    }
    Ok(())
}

/// Build request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildRequest {
    /// Build id.
    pub build_id: String,
    /// Target host.
    pub host: String,
    /// Source reference (local repo or verified snapshot).
    pub source: String,
    /// Flake attribute to build.
    pub attribute: String,
    /// Optional target system.
    #[serde(default)]
    pub system: Option<String>,
    /// Opaque build options.
    #[serde(default)]
    pub options: BTreeMap<String, String>,
    /// Build deadline.
    pub deadline: Timestamp,
}

impl BuildRequest {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("build_id", &self.build_id, MAX_ID_LEN, false)?;
        validate_text("host", &self.host, MAX_ID_LEN, false)?;
        validate_text("source", &self.source, MAX_TEXT_LEN, false)?;
        validate_text("attribute", &self.attribute, MAX_TEXT_LEN, false)?;
        validate_optional_text("system", &self.system, 128, false)?;
        validate_collection("options", self.options.len(), 128)?;
        Ok(())
    }
}

/// Build result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuildResult {
    /// Build id.
    pub build_id: String,
    /// Whether the build succeeded.
    pub success: bool,
    /// Output path when successful.
    #[serde(default)]
    pub output_path: Option<String>,
    /// Closure paths produced.
    #[serde(default)]
    pub closure_paths: Vec<String>,
    /// Duration in milliseconds.
    #[serde(default)]
    pub duration_ms: Option<u64>,
    /// Optional error body.
    #[serde(default)]
    pub error: Option<ProtocolErrorBody>,
}

impl BuildResult {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("build_id", &self.build_id, MAX_ID_LEN, false)?;
        validate_optional_text("output_path", &self.output_path, MAX_TEXT_LEN, false)?;
        validate_collection("closure_paths", self.closure_paths.len(), 100_000)?;
        for path in &self.closure_paths {
            validate_text("closure_paths", path, MAX_TEXT_LEN, false)?;
        }
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}

/// Audit record message.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditRecord {
    /// Originating node id.
    pub node_id: NodeId,
    /// Monotonic audit sequence.
    pub sequence: u64,
    /// Signed audit entry payload.
    pub entry: Value,
    /// Node signature over the entry.
    pub signature: Signature,
}

impl AuditRecord {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.sequence == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "audit sequence must be greater than zero".into(),
            ));
        }
        if self.entry.get("seq").and_then(Value::as_u64) != Some(self.sequence) {
            return Err(ProtocolFailure::InvalidMessage(
                "audit entry sequence must match record sequence".into(),
            ));
        }
        validate_value("entry", &self.entry)
    }

    /// Canonical bytes covered by the forwarding node signature.
    pub fn signing_bytes(&self) -> Result<Vec<u8>, ProtocolFailure> {
        canonicalize_value(&self.entry)
            .map_err(|error| ProtocolFailure::InvalidMessage(error.to_string()))
    }

    /// Verifies the node signature over the audit entry.
    pub fn verify_signature(&self, expected_node: Option<NodeId>) -> Result<(), ProtocolFailure> {
        self.validate()?;
        if let Some(expected) = expected_node {
            if self.node_id != expected {
                return Err(ProtocolFailure::InvalidMessage(
                    "audit record node id mismatch".into(),
                ));
            }
        }
        let bytes = self.signing_bytes()?;
        if !self.node_id.verify(&bytes, &self.signature) {
            return Err(ProtocolFailure::InvalidMessage(
                "invalid audit record signature".into(),
            ));
        }
        Ok(())
    }
}

/// Audit forwarding batch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditForward {
    /// Batch id.
    pub batch_id: String,
    /// Originating node id.
    pub node_id: NodeId,
    /// First sequence in batch.
    pub from_sequence: u64,
    /// Last sequence in batch.
    pub to_sequence: u64,
    /// Records in sequence order.
    pub records: Vec<AuditRecord>,
}

impl AuditForward {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("batch_id", &self.batch_id, MAX_ID_LEN, false)?;
        validate_collection("records", self.records.len(), 1024)?;
        if self.records.is_empty() {
            return Err(ProtocolFailure::InvalidMessage(
                "audit forward batch must contain at least one record".into(),
            ));
        }
        if self.from_sequence == 0 || self.to_sequence < self.from_sequence {
            return Err(ProtocolFailure::InvalidMessage(
                "invalid audit sequence range".into(),
            ));
        }
        let mut expected = self.from_sequence;
        for record in &self.records {
            record.validate()?;
            if record.node_id != self.node_id || record.sequence != expected {
                return Err(ProtocolFailure::InvalidMessage(
                    "audit records must be contiguous and from the batch node".into(),
                ));
            }
            expected = expected.saturating_add(1);
        }
        if expected != self.to_sequence.saturating_add(1) {
            return Err(ProtocolFailure::InvalidMessage(
                "audit record count does not match the batch sequence range".into(),
            ));
        }
        Ok(())
    }
}

impl AuditForward {
    /// Verifies every record signature and node binding.
    pub fn verify_signatures(&self, expected_node: Option<NodeId>) -> Result<(), ProtocolFailure> {
        self.validate()?;
        for record in &self.records {
            record.verify_signature(expected_node)?;
        }
        Ok(())
    }
}

/// Audit forwarding acknowledgement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuditAck {
    /// Batch id.
    pub batch_id: String,
    /// Highest acknowledged sequence.
    pub through_sequence: u64,
    /// Whether the batch was accepted.
    pub accepted: bool,
    /// Optional error body.
    #[serde(default)]
    pub error: Option<ProtocolErrorBody>,
}

impl AuditAck {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("batch_id", &self.batch_id, MAX_ID_LEN, false)?;
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}

/// Signed desired-state update.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DesiredStateUpdate {
    /// Monotonic version.
    pub version: u64,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Desired-state revision.
    pub revision: String,
    /// Desired-state document.
    pub desired_state: Value,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl DesiredStateUpdate {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 || self.authority_epoch == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "desired-state version/authority_epoch must be greater than zero".into(),
            ));
        }
        validate_text("revision", &self.revision, MAX_ID_LEN, false)?;
        validate_value("desired_state", &self.desired_state)?;
        validate_optional_text("tenant", &self.tenant, 256, false)?;
        validate_optional_text("trust_domain", &self.trust_domain, 256, false)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the update.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Signed lease renewal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseRenew {
    /// Lease id.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Lease holder node id.
    pub holder: NodeId,
    /// Lease TTL in seconds.
    pub ttl_secs: u64,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl LeaseRenew {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("lease_id", &self.lease_id, MAX_ID_LEN, false)?;
        if self.authority_epoch == 0 || self.ttl_secs == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "lease authority_epoch/ttl_secs must be greater than zero".into(),
            ));
        }
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the renewal.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Signed lease revocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseRevoke {
    /// Lease id.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Revocation reason.
    pub reason: String,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry.
    pub expires_at: Timestamp,
    /// Nonce.
    pub nonce: Nonce,
    /// Signer node id.
    pub signer: NodeId,
    /// Signature over all fields except `signature`.
    pub signature: Signature,
}

impl LeaseRevoke {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("lease_id", &self.lease_id, MAX_ID_LEN, false)?;
        if self.authority_epoch == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "lease authority_epoch must be greater than zero".into(),
            ));
        }
        validate_text("reason", &self.reason, MAX_TEXT_LEN, true)?;
        validate_timestamp_order(self.issued_at, self.expires_at)
    }

    /// Signs the revocation.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), ProtocolFailure> {
        if keypair.node_id() != self.signer {
            return Err(ProtocolFailure::InvalidMessage("signer mismatch".into()));
        }
        self.validate()?;
        self.signature = sign_fields(self, keypair, &["signature"])?;
        Ok(())
    }

    /// Verifies signature and time window.
    pub fn verify(&self, now: Timestamp) -> Result<(), ProtocolFailure> {
        self.validate()?;
        verify_fields(self, &self.signer, &self.signature, &["signature"])?;
        check_window(self.issued_at, self.expires_at, now)
    }
}

/// Desired-state update acknowledgement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DesiredStateAck {
    /// Accepted desired-state version.
    pub version: u64,
    /// Authority epoch of the accepted update.
    pub authority_epoch: u64,
    /// Accepted desired-state revision.
    pub revision: String,
    /// Whether the update was accepted.
    pub accepted: bool,
    /// Optional error body when rejected.
    #[serde(default)]
    pub error: Option<ProtocolErrorBody>,
}

impl DesiredStateAck {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        if self.version == 0 || self.authority_epoch == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "desired-state ack version/authority_epoch must be greater than zero".into(),
            ));
        }
        validate_text("revision", &self.revision, MAX_ID_LEN, false)?;
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}

/// Lease renewal/revocation acknowledgement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LeaseAck {
    /// Lease id.
    pub lease_id: String,
    /// Authority epoch.
    pub authority_epoch: u64,
    /// Whether the lease operation was accepted.
    pub accepted: bool,
    /// Optional error body when rejected.
    #[serde(default)]
    pub error: Option<ProtocolErrorBody>,
}

impl LeaseAck {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("lease_id", &self.lease_id, MAX_ID_LEN, false)?;
        if self.authority_epoch == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "lease ack authority_epoch must be greater than zero".into(),
            ));
        }
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}

/// Health probe request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HealthProbe {
    /// Probe id.
    pub probe_id: String,
    /// Target host/service.
    pub target: String,
    /// Timeout in milliseconds.
    pub timeout_ms: u64,
}

impl HealthProbe {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("probe_id", &self.probe_id, MAX_ID_LEN, false)?;
        validate_text("target", &self.target, MAX_ID_LEN, false)?;
        if self.timeout_ms == 0 {
            return Err(ProtocolFailure::InvalidMessage(
                "health probe timeout_ms must be greater than zero".into(),
            ));
        }
        Ok(())
    }
}

/// Health probe result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HealthResult {
    /// Probe id.
    pub probe_id: String,
    /// Health verdict.
    pub healthy: bool,
    /// Optional detail.
    #[serde(default)]
    pub detail: Option<String>,
    /// Check time.
    pub checked_at: Timestamp,
    /// Optional duration.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

impl HealthResult {
    /// Validates fields.
    pub fn validate(&self) -> Result<(), ProtocolFailure> {
        validate_text("probe_id", &self.probe_id, MAX_ID_LEN, false)?;
        validate_optional_text("detail", &self.detail, MAX_TEXT_LEN, true)
    }
}

fn validate_hash(field: &str, value: &str) -> Result<(), ProtocolFailure> {
    if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ProtocolFailure::InvalidMessage(format!(
            "{field} must be 64 hex characters"
        )));
    }
    Ok(())
}

/// Encodes and validates an envelope as a length-prefixed frame.
pub fn encode_envelope(envelope: &Envelope) -> Result<Vec<u8>, ProtocolFailure> {
    envelope.validate()?;
    crate::codec::encode_frame(envelope)
}

/// Decodes and validates one envelope frame.
pub fn decode_envelope(bytes: &[u8]) -> Result<Envelope, ProtocolFailure> {
    let envelope: Envelope = crate::codec::decode_single_frame(bytes)?;
    envelope.validate()?;
    Ok(envelope)
}

/// Default JSON limits used for protocol validation tests.
pub fn default_limits() -> &'static nod_domain::canonical::JsonLimits {
    &PROTOCOL_JSON_LIMITS
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ProtocolErrorKind;
    use nod_domain::artifact::{ArtifactHash, ArtifactKind};
    use nod_domain::capability::{NodeCapabilitySet, NodeLimits};
    use nod_domain::time::from_unix_secs;

    fn key(seed: u8) -> NodeKeypair {
        NodeKeypair::from_secret_bytes([seed; 32])
    }

    fn now() -> Timestamp {
        from_unix_secs(1_700_000_000)
    }

    fn envelope(message: Message) -> Envelope {
        Envelope {
            protocol_version: 1,
            message_id: "msg-1".into(),
            correlation_id: None,
            sent_at: now(),
            message,
        }
    }

    #[test]
    fn envelope_round_trips_and_validates() {
        let message = Message::Heartbeat(Heartbeat {
            node_id: key(1).node_id(),
            sequence: 1,
            sent_at: now(),
        });
        let env = envelope(message);
        let frame = encode_envelope(&env).unwrap();
        let decoded = decode_envelope(&frame).unwrap();
        assert_eq!(decoded, env);
        assert!(env.validate().is_ok());
    }

    #[test]
    fn signed_updates_verify_and_reject_tampering_or_expiry() {
        let signer = key(2);
        let mut update = ConfigUpdate {
            version: 1,
            config_digest: "a".repeat(64),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([1; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        update.sign(&signer).unwrap();
        update.verify(now()).unwrap();
        update.config_digest = "b".repeat(64);
        assert!(update.verify(now()).is_err());

        let mut policy = PolicyUpdate {
            version: 1,
            policy: PolicyDocument::from_toml_str("version = 1\ndefault = \"allow\"\n").unwrap(),
            tenant: None,
            trust_domain: None,
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([2; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        policy.sign(&signer).unwrap();
        policy.verify(now()).unwrap();
        assert_eq!(
            policy.verify(from_unix_secs(1_700_000_601)),
            Err(ProtocolFailure::Timeout)
        );

        let mut trust = TrustUpdate {
            version: 1,
            trust_anchors: vec![key(3).node_id()],
            revocation_list_version: Some(1),
            revocation_digest: None,
            tenant: None,
            trust_domain: None,
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([3; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        trust.sign(&signer).unwrap();
        trust.verify(now()).unwrap();

        let mut desired = DesiredStateUpdate {
            version: 1,
            authority_epoch: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            revision: "rev1".into(),
            desired_state: serde_json::json!({"resources": []}),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([4; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        desired.sign(&signer).unwrap();
        desired.verify(now()).unwrap();

        let mut lease = LeaseRenew {
            lease_id: "lease-1".into(),
            authority_epoch: 1,
            holder: signer.node_id(),
            ttl_secs: 60,
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([5; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        lease.sign(&signer).unwrap();
        lease.verify(now()).unwrap();

        let mut revoke = LeaseRevoke {
            lease_id: "lease-1".into(),
            authority_epoch: 1,
            reason: "operator".into(),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([6; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        revoke.sign(&signer).unwrap();
        revoke.verify(now()).unwrap();
    }

    #[test]
    fn gitops_permit_and_ack_round_trip_sign_and_validate() {
        use nod_domain::node_config::GitOpsPullAction;
        use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck, PullArtifactSource};

        let signer = key(7);
        let mut permit = GitOpsPermit {
            permit_id: "permit-1".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target-a".into(),
            action: GitOpsPullAction::Switch,
            expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-target"),
            artifact_sources: vec![PullArtifactSource {
                node_id: signer.node_id(),
                source_ticket: "nod-iroh:v1:ticket".into(),
                manifest_hash: "b".repeat(64),
            }],
            authority_epoch: 1,
            sequence: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([8; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        permit.sign(&signer).unwrap();
        permit.verify(now()).unwrap();
        let env = envelope(Message::GitOpsPermit(Box::new(permit.clone())));
        let frame = encode_envelope(&env).unwrap();
        let decoded = decode_envelope(&frame).unwrap();
        assert_eq!(decoded, env);
        let ack = Message::GitOpsPermitAck(GitOpsPermitAck::accepted(&permit));
        let env = envelope(ack);
        let decoded = decode_envelope(&encode_envelope(&env).unwrap()).unwrap();
        assert_eq!(decoded, env);
        let rejected = Message::GitOpsPermitAck(GitOpsPermitAck::rejected(
            &permit,
            "gitops.permit_stale_sequence",
            "sequence 1 is stale",
        ));
        let env = envelope(rejected);
        decode_envelope(&encode_envelope(&env).unwrap()).unwrap();

        let mut tampered = permit.clone();
        tampered.sequence = 2;
        assert!(tampered.verify(now()).is_err());
        let mut invalid = permit;
        invalid.artifact_sources.clear();
        assert!(Message::GitOpsPermit(Box::new(invalid)).validate().is_err());
    }

    #[test]
    fn gitops_permit_feature_is_optional_for_nod_node_1_compatibility() {
        use crate::semantics::negotiate_features;
        use crate::GIT_OPS_PERMIT_FEATURE;
        let available = vec![
            "capabilities-v1".to_string(),
            "cache-peer-v1".to_string(),
            GIT_OPS_PERMIT_FEATURE.to_string(),
        ];
        let required = vec!["capabilities-v1".to_string()];
        let old_peer = vec!["capabilities-v1".to_string()];
        let negotiated = negotiate_features(&old_peer, &required, &available).unwrap();
        assert_eq!(negotiated, vec!["capabilities-v1".to_string()]);
        assert!(!negotiated
            .iter()
            .any(|feature| feature == GIT_OPS_PERMIT_FEATURE));
        let new_peer = vec![
            "capabilities-v1".to_string(),
            GIT_OPS_PERMIT_FEATURE.to_string(),
        ];
        let negotiated = negotiate_features(&new_peer, &required, &available).unwrap();
        assert!(negotiated
            .iter()
            .any(|feature| feature == GIT_OPS_PERMIT_FEATURE));
    }

    #[test]
    fn operation_request_validates_actor_chain_and_arguments() {
        let request = OperationRequest {
            operation_id: "op-1".into(),
            idempotency_key: "key-1".into(),
            capability: NodeCapabilityId::parse("exec.activate").unwrap(),
            capability_version: Some("1".into()),
            target: "web-1".into(),
            arguments: serde_json::json!({"hosts": ["web-1"]}),
            actor_chain: vec![Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )],
            delegation_grant: None,
            plan_hash: Some("plan-1".into()),
            approval_assertion: None,
            authority_epoch: Some(1),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            nonce: Nonce::from_bytes([9; 32]),
            signer: key(1).node_id(),
            deadline: from_unix_secs(1_700_000_060),
            signature: Signature::from_bytes([0; 64]),
        };
        request.validate().unwrap();
        let mut empty = request.clone();
        empty.actor_chain.clear();
        assert!(empty.validate().is_err());
        let mut bad_key = request.clone();
        bad_key.idempotency_key = "bad|key".into();
        assert!(bad_key.validate().is_err());
        let mut bad_progress = OperationProgress {
            operation_id: "op-1".into(),
            sequence: 1,
            step: "plan".into(),
            host: None,
            message: None,
            percent: Some(101),
        };
        assert!(bad_progress.validate().is_err());
        bad_progress.percent = Some(100);
        bad_progress.validate().unwrap();
    }

    #[test]
    fn artifact_chunks_are_bounded_and_base64_validated() {
        let data = base64::engine::general_purpose::STANDARD.encode(b"hello");
        let chunk = ArtifactChunkData {
            transfer_id: "t-1".into(),
            artifact_id: "a-1".into(),
            index: 0,
            offset: 0,
            data_base64: data,
            hash: "a".repeat(64),
        };
        chunk.validate().unwrap();
        let mut bad = chunk.clone();
        bad.data_base64 = "not base64!".into();
        assert!(bad.validate().is_err());
        let mut oversized = chunk;
        oversized.data_base64 =
            base64::engine::general_purpose::STANDARD
                .encode(vec![0u8; MAX_ARTIFACT_CHUNK_BYTES + 1]);
        assert!(oversized.validate().is_err());
    }

    #[test]
    fn manifest_checks_contiguous_chunks() {
        let manifest = ArtifactManifest {
            artifact_id: "a-1".into(),
            version: 1,
            kind: ArtifactKind::generic(),
            content_hash: ArtifactHash::parse_hex(&"a".repeat(64)).unwrap(),
            size_bytes: 10,
            chunks: vec![
                ArtifactChunk {
                    index: 0,
                    offset: 0,
                    length: 4,
                    hash: ArtifactHash::parse_hex(&"b".repeat(64)).unwrap(),
                },
                ArtifactChunk {
                    index: 1,
                    offset: 4,
                    length: 6,
                    hash: ArtifactHash::parse_hex(&"c".repeat(64)).unwrap(),
                },
            ],
            nix_store_path: None,
            nix: None,
            serving_node_id: NodeKeypair::from_secret_bytes([3; 32]).node_id(),
            manifest_signature: None,
            created_at: now(),
            metadata: BTreeMap::new(),
        };
        manifest.validate().unwrap();
        let mut gap = manifest.clone();
        gap.chunks[1].offset = 5;
        assert!(gap.validate().is_err());
        let mut sum = manifest;
        sum.size_bytes = 11;
        assert!(sum.validate().is_err());
    }

    #[test]
    fn error_body_sanitizes_secret_like_details() {
        let body = ProtocolErrorBody::new(ProtocolErrorKind::Auth, "auth.denied", "denied", false)
            .with_details(serde_json::json!({
                "token": "secret-token",
                "password": "pw",
                "reason": "expired",
                "nested": {"secret_key": "x", "safe": 1}
            }));
        let sanitized = body.sanitized();
        let details = sanitized.details.unwrap();
        assert!(details.get("token").is_none());
        assert!(details.get("password").is_none());
        assert_eq!(details["reason"], "expired");
        assert!(details["nested"].get("secret_key").is_none());
        assert_eq!(details["nested"]["safe"], 1);
    }

    #[test]
    fn protocol_message_set_covers_required_types() {
        // Constructing one envelope for a representative subset ensures the
        // schema list and enum stay in sync; schema tests cover every type.
        let descriptors = NodeCapabilitySet::builtin().descriptors();
        let hello = crate::handshake::create_hello(
            &key(1),
            vec![1],
            None,
            None,
            BTreeMap::new(),
            descriptors,
            vec![],
            NodeLimits::default(),
            Nonce::from_bytes([1; 32]),
            from_unix_secs(1_700_000_060),
        )
        .unwrap();
        let env = envelope(Message::Hello(hello));
        encode_envelope(&env).unwrap();
    }
    #[test]
    fn operation_request_and_audit_records_verify_signatures() {
        let signer = key(7);
        let now_ts = now();
        let mut request = OperationRequest {
            operation_id: "op-signed".into(),
            idempotency_key: "key-signed".into(),
            capability: NodeCapabilityId::parse("exec.probe").unwrap(),
            capability_version: None,
            target: "web-1".into(),
            arguments: serde_json::json!({}),
            actor_chain: vec![Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )],
            delegation_grant: None,
            plan_hash: None,
            approval_assertion: None,
            authority_epoch: Some(1),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            nonce: Nonce::from_bytes([17; 32]),
            signer: signer.node_id(),
            deadline: from_unix_secs(now_ts.timestamp() as u64 + 60),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(&signer).unwrap();
        request.verify_signature(now_ts).unwrap();
        let mut tampered = request.clone();
        tampered.target = "web-2".into();
        assert!(tampered.verify_signature(now_ts).is_err());
        assert!(request
            .verify_signature(from_unix_secs(now_ts.timestamp() as u64 + 61))
            .is_err());

        let entry = serde_json::json!({
            "host": "atlas",
            "operation": "deploy",
            "outcome": "completed",
            "seq": 1
        });
        let bytes = canonicalize_value(&entry).unwrap();
        let record = AuditRecord {
            node_id: signer.node_id(),
            sequence: 1,
            entry: entry.clone(),
            signature: signer.sign(&bytes),
        };
        record.verify_signature(Some(signer.node_id())).unwrap();
        let mut tampered_record = record;
        tampered_record.entry["host"] = serde_json::json!("tampered");
        assert!(tampered_record.verify_signature(None).is_err());
    }
    #[test]
    fn build_graph_feature_is_optional_and_messages_validate_canonical_envelopes() {
        use crate::semantics::negotiate_versions;
        use crate::{BUILD_GRAPH_FEATURE, SUPPORTED_PROTOCOL_VERSIONS};
        let available = vec![
            "capabilities-v1".to_string(),
            BUILD_GRAPH_FEATURE.to_string(),
        ];
        let required = vec!["capabilities-v1".to_string()];
        let old_peer = vec!["capabilities-v1".to_string()];
        let negotiated =
            crate::semantics::negotiate_features(&old_peer, &required, &available).unwrap();
        assert!(!negotiated
            .iter()
            .any(|feature| feature == BUILD_GRAPH_FEATURE));
        let new_peer = vec![
            "capabilities-v1".to_string(),
            BUILD_GRAPH_FEATURE.to_string(),
        ];
        let negotiated =
            crate::semantics::negotiate_features(&new_peer, &required, &available).unwrap();
        assert!(negotiated
            .iter()
            .any(|feature| feature == BUILD_GRAPH_FEATURE));
        assert_eq!(
            negotiate_versions(&[1, 2], SUPPORTED_PROTOCOL_VERSIONS).unwrap(),
            1
        );

        let signer = key(9);
        let mut ack = BuildStepResultAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: nod_domain::build::CampaignId::parse("campaign-1").unwrap(),
            step_id: nod_domain::build::StepId::parse("leaf").unwrap(),
            attempt: 1,
            lease_id: Some(nod_domain::build::LeaseId::parse("lease-1").unwrap()),
            fencing_token: Some(1),
            accepted: true,
            duplicate: false,
            code: None,
            message: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([7; 32]),
            coordinator_node_id: signer.node_id(),
            signature: None,
        };
        ack.sign(&signer).unwrap();
        let env = envelope(Message::BuildStepResultAck(ack.clone()));
        let frame = encode_envelope(&env).unwrap();
        assert_eq!(decode_envelope(&frame).unwrap(), env);
        let mut invalid = ack;
        invalid.attempt = 0;
        assert!(Message::BuildStepResultAck(invalid).validate().is_err());
        let cancelled = BuildCancel {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            lease_id: nod_domain::build::LeaseId::parse("lease-1").unwrap(),
            campaign_id: nod_domain::build::CampaignId::parse("campaign-1").unwrap(),
            step_ids: Vec::new(),
            coordinator_node_id: signer.node_id(),
            authority_id: nod_domain::build::AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            reason: "cancel".into(),
            tenant: None,
            trust_domain: None,
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([8; 32]),
            signature: None,
        };
        assert!(Message::BuildCancel(Box::new(cancelled))
            .validate()
            .is_err());
    }
}
