//! Customer-held release authorization documents, release ordering state and
//! the closed customer-held remote-path classification (ADR-091).
//!
//! Pure domain: canonical signing bytes, Ed25519 verification, release state
//! transitions and policy validation with no filesystem or network access.

use std::collections::BTreeSet;
use std::fmt;
use std::str::FromStr;

use chrono::{Duration, Timelike};
use schemars::{json_schema, JsonSchema, Schema, SchemaGenerator};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::artifact::ArtifactHash;
use crate::canonical::canonical_json_without_fields;
use crate::errors::NodError;
use crate::identity::{NodeId, NodeKeypair, Nonce, Signature};
use crate::node_config::GitOpsPullAction;
use crate::permit::GitOpsPermit;
use crate::store_path::validate_nix_store_path;
use crate::time::Timestamp;
use crate::trust::MAX_CLOCK_SKEW_SECS;

/// Schema version of `ReleaseAuthorization` and `BuilderReleaseStatement`.
pub const RELEASE_AUTHORIZATION_SCHEMA_VERSION: u32 = 1;
/// Schema version of `<state>/private/release-authorizations.json`.
pub const RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION: u32 = 1;
/// Domain separator prefixed to canonical authorization signing bytes.
pub const RELEASE_AUTHORIZATION_DOMAIN: &[u8] = b"nod.release-authorization.v1\0";
/// Domain separator prefixed to canonical builder-statement signing bytes.
pub const BUILDER_RELEASE_STATEMENT_DOMAIN: &[u8] = b"nod.builder-release-statement.v1\0";
/// Maximum target entries in one authorization.
pub const MAX_AUTHORIZATION_ENTRIES: usize = 4096;
/// Maximum queued authorization documents retained in target state.
pub const MAX_QUEUED_AUTHORIZATIONS: usize = 64;
/// Maximum length of bounded text fields.
pub const MAX_AUTHORIZATION_TEXT: usize = 256;
/// Maximum summary length in a builder release statement.
pub const MAX_STATEMENT_SUMMARY: usize = 4096;
/// Maximum checks in a builder release statement.
pub const MAX_STATEMENT_CHECKS: usize = 64;
/// Maximum check name length.
pub const MAX_STATEMENT_CHECK_NAME: usize = 128;
/// Maximum check detail length.
pub const MAX_STATEMENT_CHECK_DETAIL: usize = 512;
/// Maximum undo description length.
pub const MAX_STATEMENT_UNDO_DESCRIPTION: usize = 512;
/// Default local validity cap in days.
pub const DEFAULT_MAX_VALIDITY_DAYS: u32 = 30;
/// Maximum local validity cap in days.
pub const MAX_MAX_VALIDITY_DAYS: u32 = 365;
/// Minimum configured authorization keys in customer-held mode.
pub const MIN_AUTHORIZATION_KEYS: usize = 2;
/// Maximum configured authorization keys in customer-held mode.
pub const MAX_AUTHORIZATION_KEYS: usize = 16;
/// Wire algorithm id accepted in version 1.
pub const ED25519_ALGORITHM: &str = "ed25519";
/// Read-only capabilities allowed remotely in customer-held mode.
pub const CUSTOMER_HELD_READ_ONLY_CAPABILITIES: &[&str] = &[
    "exec.status",
    "exec.health",
    "exec.probe",
    "exec.generations",
    "exec.events",
];

/// Typed authorization failures with stable `authorization.*` codes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AuthorizationError {
    /// Customer-held permit carried no authorization document.
    #[error("release authorization is required for a customer-held target")]
    Missing,
    /// Structurally invalid document or fields.
    #[error("invalid release authorization: {0}")]
    Invalid(String),
    /// Unsupported document schema version.
    #[error("unsupported release authorization schema version {0}")]
    UnsupportedVersion(u64),
    /// Unsupported signature algorithm id.
    #[error("unsupported authorization signature algorithm `{0}`")]
    UnsupportedAlgorithm(String),
    /// Version 1 requires exactly one signature entry.
    #[error("authorization requires exactly one signature entry in v1 (found {0})")]
    SignatureCount(usize),
    /// Ed25519 signature verification failed.
    #[error("authorization signature verification failed")]
    SignatureInvalid,
    /// Signer is not in the current configured authorization key set.
    #[error("authorization signer is not authorized")]
    SignerUnauthorized,
    /// Tenant/trust-domain binding mismatch.
    #[error("authorization tenant/trust-domain binding mismatch")]
    BindingMismatch,
    /// No entry for the local target host.
    #[error("authorization has no entry for this target host")]
    TargetMismatch,
    /// Authorization closure differs from the permit closure.
    #[error("authorization closure does not match the permit closure")]
    ClosureMismatch,
    /// Authorization digest differs from the permit digest.
    #[error("authorization closure digest does not match the permit digest")]
    DigestMismatch,
    /// Action is not included in the authorization actions.
    #[error("authorization does not allow action `{0}`")]
    ActionNotAllowed(String),
    /// Authorization expired.
    #[error("authorization has expired")]
    Expired,
    /// Authorization is issued too far in the future.
    #[error("authorization is not valid yet")]
    NotYetValid,
    /// Validity exceeds local policy or is non-positive.
    #[error("authorization validity exceeds the configured maximum or is not positive")]
    ValidityExceeded,
    /// Release number is lower than the persisted highest release.
    #[error("authorization release {provided} is lower than accepted release {highest}")]
    ReleaseDowngrade {
        /// Provided release.
        provided: u64,
        /// Persisted highest release.
        highest: u64,
    },
    /// Equal release with a different binding.
    #[error("authorization release {0} conflicts with the accepted binding")]
    ReleaseConflict(u64),
    /// Rollback permit in customer-held mode.
    #[error("rollback permits are refused in customer-held mode")]
    RollbackRefused,
    /// Remote path outside the ADR-091 section 4 closed list.
    #[error("remote path is closed in customer-held mode: {0}")]
    RemotePathClosed(String),
    /// Corrupt, unsupported or incoherent authorization state.
    #[error("invalid release authorization state: {0}")]
    StateInvalid(String),
    /// Local rollback after a `Degraded` verdict failed.
    #[error("local rollback failed: {0}")]
    LocalRollbackFailed(String),
}

impl AuthorizationError {
    /// Stable machine code.
    pub fn code(&self) -> &'static str {
        match self {
            AuthorizationError::Missing => "authorization.missing",
            AuthorizationError::Invalid(_) => "authorization.invalid",
            AuthorizationError::UnsupportedVersion(_) => "authorization.unsupported_version",
            AuthorizationError::UnsupportedAlgorithm(_) => "authorization.unsupported_algorithm",
            AuthorizationError::SignatureCount(_) => "authorization.signature_count",
            AuthorizationError::SignatureInvalid => "authorization.signature_invalid",
            AuthorizationError::SignerUnauthorized => "authorization.signer_unauthorized",
            AuthorizationError::BindingMismatch => "authorization.binding_mismatch",
            AuthorizationError::TargetMismatch => "authorization.target_mismatch",
            AuthorizationError::ClosureMismatch => "authorization.closure_mismatch",
            AuthorizationError::DigestMismatch => "authorization.digest_mismatch",
            AuthorizationError::ActionNotAllowed(_) => "authorization.action_not_allowed",
            AuthorizationError::Expired => "authorization.expired",
            AuthorizationError::NotYetValid => "authorization.not_yet_valid",
            AuthorizationError::ValidityExceeded => "authorization.validity_exceeded",
            AuthorizationError::ReleaseDowngrade { .. } => "authorization.release_downgrade",
            AuthorizationError::ReleaseConflict(_) => "authorization.release_conflict",
            AuthorizationError::RollbackRefused => "authorization.rollback_refused",
            AuthorizationError::RemotePathClosed(_) => "authorization.remote_path_closed",
            AuthorizationError::StateInvalid(_) => "authorization.state_invalid",
            AuthorizationError::LocalRollbackFailed(_) => "authorization.local_rollback_failed",
        }
    }
}

impl From<AuthorizationError> for NodError {
    fn from(error: AuthorizationError) -> Self {
        NodError::Authorization {
            code: error.code().to_string(),
            detail: error.to_string(),
        }
    }
}

/// Ed25519 public key used for customer authorization signing, kept as a
/// type-level namespace distinct from node identity ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthorizationKeyId(NodeId);

impl AuthorizationKeyId {
    /// Wraps a validated Ed25519 public key.
    pub fn new(node_id: NodeId) -> Self {
        Self(node_id)
    }

    /// Parses 64 lowercase hex public key characters.
    pub fn parse_hex(value: &str) -> Result<Self, AuthorizationError> {
        NodeId::parse_hex(value)
            .map(Self)
            .map_err(|error| AuthorizationError::Invalid(error.to_string()))
    }

    /// The underlying public key node id.
    pub fn node_id(&self) -> NodeId {
        self.0
    }

    /// Lowercase hex encoding (64 characters).
    pub fn to_hex(&self) -> String {
        self.0.to_hex()
    }

    /// Verifies an Ed25519 signature over `message`.
    pub fn verify(&self, message: &[u8], signature: &Signature) -> bool {
        self.0.verify(message, signature)
    }
}

impl fmt::Display for AuthorizationKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for AuthorizationKeyId {
    type Err = AuthorizationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_hex(value)
    }
}

impl Serialize for AuthorizationKeyId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for AuthorizationKeyId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        AuthorizationKeyId::parse_hex(&value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for AuthorizationKeyId {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "AuthorizationKeyId".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        concat!(module_path!(), "::AuthorizationKeyId").into()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "type": "string",
            "pattern": "^[0-9a-f]{64}$",
            "description": "Customer authorization Ed25519 public key encoded as 64 lowercase hex characters."
        })
    }
}

/// One target entry in a release authorization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AuthorizationEntry {
    /// Target host name.
    pub target_host: String,
    /// Verified closure store path.
    pub closure: String,
    /// BLAKE3 closure digest (64 lowercase hex).
    pub closure_digest: String,
}

impl AuthorizationEntry {
    /// Validates bounded fields, store path and digest.
    pub fn validate_fields(&self) -> Result<(), AuthorizationError> {
        validate_text(
            "entry target_host",
            &self.target_host,
            MAX_AUTHORIZATION_TEXT,
        )?;
        validate_nix_store_path(&self.closure)
            .map_err(|error| AuthorizationError::Invalid(format!("entry closure: {error}")))?;
        validate_digest_text("entry closure_digest", &self.closure_digest)?;
        Ok(())
    }
}

/// One signature entry over the canonical document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SignatureEntry {
    /// Signing public key.
    pub signer: AuthorizationKeyId,
    /// Algorithm identifier; version 1 accepts only `ed25519`.
    pub algorithm: String,
    /// Ed25519 signature bytes.
    pub signature: Signature,
}

impl SignatureEntry {
    /// Validates the algorithm id.
    pub fn validate_algorithm(&self) -> Result<(), AuthorizationError> {
        if self.algorithm != ED25519_ALGORITHM {
            return Err(AuthorizationError::UnsupportedAlgorithm(
                self.algorithm.clone(),
            ));
        }
        Ok(())
    }
}

/// Customer-signed release authorization (`schema_version = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorization {
    /// Document schema version.
    pub schema_version: u32,
    /// Unique authorization id for logs/status/audit.
    pub authorization_id: String,
    /// Fresh signing nonce.
    pub nonce: Nonce,
    /// Customer-controlled release counter (strictly increasing).
    pub release: u64,
    /// Informational source revision.
    pub revision: String,
    /// Optional tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Optional trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Target entries.
    pub entries: Vec<AuthorizationEntry>,
    /// Allowed activation actions (non-empty unique subset of switch/test/boot).
    pub actions: Vec<GitOpsPullAction>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Signature entries.
    pub signatures: Vec<SignatureEntry>,
}

impl ReleaseAuthorization {
    /// Validates structural fields except signature count/algorithm.
    pub fn validate_content(&self) -> Result<(), AuthorizationError> {
        if self.schema_version != RELEASE_AUTHORIZATION_SCHEMA_VERSION {
            return Err(AuthorizationError::UnsupportedVersion(u64::from(
                self.schema_version,
            )));
        }
        validate_text(
            "authorization_id",
            &self.authorization_id,
            MAX_AUTHORIZATION_TEXT,
        )?;
        validate_text("revision", &self.revision, MAX_AUTHORIZATION_TEXT)?;
        validate_optional_text("tenant", self.tenant.as_deref())?;
        validate_optional_text("trust_domain", self.trust_domain.as_deref())?;
        if self.release == 0 {
            return Err(AuthorizationError::Invalid(
                "release must be greater than zero".into(),
            ));
        }
        if self.entries.is_empty() {
            return Err(AuthorizationError::Invalid(
                "entries must contain at least one target".into(),
            ));
        }
        if self.entries.len() > MAX_AUTHORIZATION_ENTRIES {
            return Err(AuthorizationError::Invalid(format!(
                "entries exceeds {MAX_AUTHORIZATION_ENTRIES} targets"
            )));
        }
        let mut hosts = BTreeSet::new();
        for entry in &self.entries {
            entry.validate_fields()?;
            if !hosts.insert(entry.target_host.as_str()) {
                return Err(AuthorizationError::Invalid(format!(
                    "duplicate target_host `{}`",
                    entry.target_host
                )));
            }
        }
        validate_actions(&self.actions)?;
        validate_timestamp("issued_at", self.issued_at)?;
        validate_timestamp("expires_at", self.expires_at)?;
        Ok(())
    }

    /// Validates structure, signature count and algorithm ids.
    pub fn validate_fields(&self) -> Result<(), AuthorizationError> {
        self.validate_content()?;
        if self.signatures.len() != 1 {
            return Err(AuthorizationError::SignatureCount(self.signatures.len()));
        }
        self.signatures[0].validate_algorithm()?;
        Ok(())
    }

    /// Canonical domain-separated signing bytes (top-level `signatures`
    /// removed).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, AuthorizationError> {
        let canonical = canonical_json_without_fields(self, &["signatures"])
            .map_err(|error| AuthorizationError::Invalid(error.to_string()))?;
        Ok(domain_separated(RELEASE_AUTHORIZATION_DOMAIN, &canonical))
    }

    /// BLAKE3 digest (64 lowercase hex) of the domain-separated signing bytes.
    pub fn digest(&self) -> Result<String, AuthorizationError> {
        Ok(ArtifactHash::of_bytes(&self.signing_bytes()?).to_hex())
    }

    /// Signs the document with one Ed25519 keypair.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), AuthorizationError> {
        self.validate_content()?;
        let signer = AuthorizationKeyId::new(keypair.node_id());
        let bytes = self.signing_bytes()?;
        let signature = keypair.sign(&bytes);
        self.signatures = vec![SignatureEntry {
            signer,
            algorithm: ED25519_ALGORITHM.to_string(),
            signature,
        }];
        self.validate_fields()
    }

    /// Verifies structure, signer membership, signature, binding and time
    /// against local policy at `now`.
    pub fn verify_document(
        &self,
        policy: &AuthorizationPolicy,
        now: Timestamp,
    ) -> Result<VerifiedAuthorization, AuthorizationError> {
        self.validate_fields()?;
        let signature = &self.signatures[0];
        if !policy.keys.contains(&signature.signer) {
            return Err(AuthorizationError::SignerUnauthorized);
        }
        let bytes = self.signing_bytes()?;
        if !signature.signer.verify(&bytes, &signature.signature) {
            return Err(AuthorizationError::SignatureInvalid);
        }
        self.check_binding(policy)?;
        self.check_time(policy, now)?;
        Ok(VerifiedAuthorization {
            authorization_id: self.authorization_id.clone(),
            release: self.release,
            digest: self.digest()?,
            signer: signature.signer,
            algorithm: signature.algorithm.clone(),
            issued_at: self.issued_at,
            expires_at: self.expires_at,
        })
    }

    fn check_binding(&self, policy: &AuthorizationPolicy) -> Result<(), AuthorizationError> {
        if self.tenant != policy.tenant || self.trust_domain != policy.trust_domain {
            return Err(AuthorizationError::BindingMismatch);
        }
        Ok(())
    }

    fn check_time(
        &self,
        policy: &AuthorizationPolicy,
        now: Timestamp,
    ) -> Result<(), AuthorizationError> {
        let seconds = (self.expires_at - self.issued_at).num_seconds();
        let cap = i64::from(policy.max_validity_days) * 86_400;
        if seconds <= 0 || seconds > cap {
            return Err(AuthorizationError::ValidityExceeded);
        }
        if self.issued_at > now + Duration::seconds(MAX_CLOCK_SKEW_SECS) {
            return Err(AuthorizationError::NotYetValid);
        }
        if now >= self.expires_at {
            return Err(AuthorizationError::Expired);
        }
        Ok(())
    }

    /// Returns the single entry for `target_host`.
    pub fn entry_for(&self, target_host: &str) -> Result<&AuthorizationEntry, AuthorizationError> {
        let matches: Vec<&AuthorizationEntry> = self
            .entries
            .iter()
            .filter(|entry| entry.target_host == target_host)
            .collect();
        match matches.as_slice() {
            [entry] => Ok(entry),
            _ => Err(AuthorizationError::TargetMismatch),
        }
    }

    /// Builds the persisted binding for `target_host`.
    pub fn binding_for(&self, target_host: &str) -> Result<ReleaseBinding, AuthorizationError> {
        let entry = self.entry_for(target_host)?;
        Ok(ReleaseBinding {
            target_host: target_host.to_string(),
            closure: entry.closure.clone(),
            closure_digest: entry.closure_digest.clone(),
            actions: sorted_actions(&self.actions),
            tenant: self.tenant.clone(),
            trust_domain: self.trust_domain.clone(),
        })
    }
}

/// Builds an authorization from a verified builder statement.
pub fn authorization_from_statement(
    statement: &BuilderReleaseStatement,
    release: u64,
    authorization_id: String,
    nonce: Nonce,
    issued_at: Timestamp,
    expires_at: Timestamp,
) -> ReleaseAuthorization {
    ReleaseAuthorization {
        schema_version: RELEASE_AUTHORIZATION_SCHEMA_VERSION,
        authorization_id,
        nonce,
        release,
        revision: statement.revision.clone(),
        tenant: statement.tenant.clone(),
        trust_domain: statement.trust_domain.clone(),
        entries: statement.targets.clone(),
        actions: statement.actions.clone(),
        issued_at,
        expires_at,
        signatures: Vec::new(),
    }
}

/// Verified authorization metadata returned by `verify_document`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAuthorization {
    /// Authorization id.
    pub authorization_id: String,
    /// Release counter.
    pub release: u64,
    /// Canonical BLAKE3 digest (64 lowercase hex).
    pub digest: String,
    /// Verified signer key.
    pub signer: AuthorizationKeyId,
    /// Algorithm id.
    pub algorithm: String,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
}

/// Checks an authorization against a permit and local target host after the
/// permit itself has been structurally verified.
pub fn check_permit(
    permit: &GitOpsPermit,
    local_host: &str,
    authorization: &ReleaseAuthorization,
    policy: &AuthorizationPolicy,
    now: Timestamp,
) -> Result<VerifiedAuthorization, AuthorizationError> {
    let verified = authorization.verify_document(policy, now)?;
    let entry = authorization.entry_for(local_host)?;
    if entry.closure != permit.expected_closure {
        return Err(AuthorizationError::ClosureMismatch);
    }
    if entry.closure_digest != permit.expected_closure_digest {
        return Err(AuthorizationError::DigestMismatch);
    }
    if !authorization.actions.contains(&permit.action) {
        return Err(AuthorizationError::ActionNotAllowed(
            permit.action.as_str().to_string(),
        ));
    }
    Ok(verified)
}

/// Local authorization verification policy derived from validated config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AuthorizationPolicy {
    /// Configured authorization public keys.
    pub keys: Vec<AuthorizationKeyId>,
    /// Effective local validity cap in days.
    pub max_validity_days: u32,
    /// Local tenant binding, when configured.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Local trust-domain binding, when configured.
    #[serde(default)]
    pub trust_domain: Option<String>,
}

impl AuthorizationPolicy {
    /// Effective validity cap from `Option<u32>` (default 30, range 1..=365).
    pub fn effective_max_validity_days(value: Option<u32>) -> u32 {
        value.unwrap_or(DEFAULT_MAX_VALIDITY_DAYS)
    }
}

/// Persisted binding for a release floor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBinding {
    /// Target host binding.
    pub target_host: String,
    /// Authorized closure.
    pub closure: String,
    /// Authorized closure digest.
    pub closure_digest: String,
    /// Authorized action set (compared as a sorted set).
    pub actions: Vec<GitOpsPullAction>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
}

impl ReleaseBinding {
    /// Validates fields.
    pub fn validate_fields(&self) -> Result<(), AuthorizationError> {
        validate_text(
            "binding target_host",
            &self.target_host,
            MAX_AUTHORIZATION_TEXT,
        )?;
        validate_nix_store_path(&self.closure)
            .map_err(|error| AuthorizationError::Invalid(format!("binding closure: {error}")))?;
        validate_digest_text("binding closure_digest", &self.closure_digest)?;
        validate_actions(&self.actions)?;
        validate_optional_text("binding tenant", self.tenant.as_deref())?;
        validate_optional_text("binding trust_domain", self.trust_domain.as_deref())?;
        Ok(())
    }

    /// Compares two bindings with `actions` treated as a sorted set.
    pub fn same_binding(&self, other: &ReleaseBinding) -> bool {
        self.target_host == other.target_host
            && self.closure == other.closure
            && self.closure_digest == other.closure_digest
            && self.tenant == other.tenant
            && self.trust_domain == other.trust_domain
            && sorted_actions(&self.actions) == sorted_actions(&other.actions)
    }
}

/// Last accepted authorization metadata persisted in state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LastAuthorization {
    /// Authorization id.
    pub authorization_id: String,
    /// Canonical BLAKE3 digest.
    pub authorization_digest: String,
    /// Release counter.
    pub release: u64,
    /// Revision.
    pub revision: String,
    /// Signer public key.
    pub signer: AuthorizationKeyId,
    /// Algorithm id.
    pub algorithm: String,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Expiry time.
    pub expires_at: Timestamp,
    /// Acceptance time.
    pub accepted_at: Timestamp,
}

/// One queued authorization keyed by permit id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueuedReleaseAuthorization {
    /// Permit the authorization travels with.
    pub permit_id: String,
    /// Canonical authorization digest.
    pub authorization_digest: String,
    /// Full authorization document.
    pub authorization: ReleaseAuthorization,
}

/// Release ordering result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseOrder {
    /// Higher release; advance the floor.
    Advance,
    /// Same release and same binding; retry/catch-up.
    Equal,
}

/// Persisted private target authorization state (`release-authorizations.json` v1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseAuthorizationState {
    /// Schema version.
    pub schema_version: u32,
    /// Target host binding.
    pub target_host: String,
    /// Highest accepted release (0 when none).
    pub highest_release: u64,
    /// Binding of the highest accepted release.
    #[serde(default)]
    pub highest_release_binding: Option<ReleaseBinding>,
    /// Last accepted authorization metadata.
    #[serde(default)]
    pub last_authorization: Option<LastAuthorization>,
    /// Queued authorizations keyed by permit id (bounded).
    #[serde(default)]
    pub queued: Vec<QueuedReleaseAuthorization>,
    /// Last state update time.
    pub updated_at: Timestamp,
}

impl ReleaseAuthorizationState {
    /// Creates an empty v1 state for `target_host`.
    pub fn new(target_host: impl Into<String>, now: Timestamp) -> Self {
        Self {
            schema_version: RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION,
            target_host: target_host.into(),
            highest_release: 0,
            highest_release_binding: None,
            last_authorization: None,
            queued: Vec::new(),
            updated_at: now,
        }
    }

    /// Validates schema, coherence and bounded queued documents.
    pub fn validate(&self) -> Result<(), AuthorizationError> {
        if self.schema_version != RELEASE_AUTHORIZATION_STATE_SCHEMA_VERSION {
            return Err(AuthorizationError::StateInvalid(format!(
                "unsupported schema version {}",
                self.schema_version
            )));
        }
        validate_state_text("target_host", &self.target_host)?;
        if self.highest_release == 0 {
            if self.highest_release_binding.is_some() || self.last_authorization.is_some() {
                return Err(AuthorizationError::StateInvalid(
                    "empty release floor must not carry a binding or last authorization".into(),
                ));
            }
        } else {
            let binding = self.highest_release_binding.as_ref().ok_or_else(|| {
                AuthorizationError::StateInvalid(
                    "highest_release_binding is required when highest_release > 0".into(),
                )
            })?;
            binding
                .validate_fields()
                .map_err(|error| AuthorizationError::StateInvalid(error.to_string()))?;
            if binding.target_host != self.target_host {
                return Err(AuthorizationError::StateInvalid(
                    "highest_release_binding target_host does not match state target_host".into(),
                ));
            }
            let last = self.last_authorization.as_ref().ok_or_else(|| {
                AuthorizationError::StateInvalid(
                    "last_authorization is required when highest_release > 0".into(),
                )
            })?;
            validate_state_text(
                "last_authorization.authorization_id",
                &last.authorization_id,
            )?;
            validate_digest_text(
                "last_authorization.authorization_digest",
                &last.authorization_digest,
            )
            .map_err(|error| AuthorizationError::StateInvalid(error.to_string()))?;
            validate_state_text("last_authorization.revision", &last.revision)?;
            if last.algorithm != ED25519_ALGORITHM {
                return Err(AuthorizationError::StateInvalid(
                    "last_authorization algorithm must be ed25519".into(),
                ));
            }
            if last.release != self.highest_release {
                return Err(AuthorizationError::StateInvalid(
                    "last_authorization release does not match highest_release".into(),
                ));
            }
        }
        if self.queued.len() > MAX_QUEUED_AUTHORIZATIONS {
            return Err(AuthorizationError::StateInvalid(format!(
                "queued authorizations exceed {MAX_QUEUED_AUTHORIZATIONS} entries"
            )));
        }
        let mut permit_ids = BTreeSet::new();
        for entry in &self.queued {
            validate_state_text("queued permit_id", &entry.permit_id)?;
            if !permit_ids.insert(entry.permit_id.as_str()) {
                return Err(AuthorizationError::StateInvalid(format!(
                    "duplicate queued permit id `{}`",
                    entry.permit_id
                )));
            }
            validate_digest_text("queued authorization_digest", &entry.authorization_digest)
                .map_err(|error| AuthorizationError::StateInvalid(error.to_string()))?;
            entry
                .authorization
                .validate_fields()
                .map_err(|error| AuthorizationError::StateInvalid(error.to_string()))?;
            let digest = entry
                .authorization
                .digest()
                .map_err(|error| AuthorizationError::StateInvalid(error.to_string()))?;
            if digest != entry.authorization_digest {
                return Err(AuthorizationError::StateInvalid(format!(
                    "queued authorization digest mismatch for permit `{}`",
                    entry.permit_id
                )));
            }
        }
        Ok(())
    }

    /// Checks release ordering against the persisted floor.
    pub fn check_order(
        &self,
        release: u64,
        binding: &ReleaseBinding,
    ) -> Result<ReleaseOrder, AuthorizationError> {
        if release < self.highest_release {
            return Err(AuthorizationError::ReleaseDowngrade {
                provided: release,
                highest: self.highest_release,
            });
        }
        if release == self.highest_release {
            let existing = self.highest_release_binding.as_ref().ok_or_else(|| {
                AuthorizationError::StateInvalid(
                    "state has a release floor without a binding".into(),
                )
            })?;
            if existing.same_binding(binding) {
                return Ok(ReleaseOrder::Equal);
            }
            return Err(AuthorizationError::ReleaseConflict(release));
        }
        Ok(ReleaseOrder::Advance)
    }

    /// Records an accepted authorization, advancing or confirming the floor.
    pub fn record_acceptance(
        &mut self,
        authorization: &ReleaseAuthorization,
        verified: &VerifiedAuthorization,
        binding: ReleaseBinding,
        now: Timestamp,
    ) {
        if verified.release > self.highest_release {
            self.highest_release = verified.release;
            self.highest_release_binding = Some(binding);
        }
        self.last_authorization = Some(LastAuthorization {
            authorization_id: verified.authorization_id.clone(),
            authorization_digest: verified.digest.clone(),
            release: verified.release,
            revision: authorization.revision.clone(),
            signer: verified.signer,
            algorithm: verified.algorithm.clone(),
            issued_at: verified.issued_at,
            expires_at: verified.expires_at,
            accepted_at: now,
        });
        self.updated_at = now;
    }

    /// Adds or replaces a queued authorization entry, bounded to 64 entries.
    pub fn queue_authorization(
        &mut self,
        permit_id: &str,
        authorization: &ReleaseAuthorization,
        now: Timestamp,
    ) -> Result<(), AuthorizationError> {
        let digest = authorization.digest()?;
        self.queued.retain(|entry| entry.permit_id != permit_id);
        while self.queued.len() >= MAX_QUEUED_AUTHORIZATIONS {
            self.queued.remove(0);
        }
        self.queued.push(QueuedReleaseAuthorization {
            permit_id: permit_id.to_string(),
            authorization_digest: digest,
            authorization: authorization.clone(),
        });
        self.updated_at = now;
        Ok(())
    }

    /// Looks up a queued authorization for a permit.
    pub fn queued_for(&self, permit_id: &str) -> Option<&QueuedReleaseAuthorization> {
        self.queued
            .iter()
            .find(|entry| entry.permit_id == permit_id)
    }

    /// Removes a queued authorization for a completed/removed permit.
    pub fn remove_queued(&mut self, permit_id: &str, now: Timestamp) -> bool {
        let before = self.queued.len();
        self.queued.retain(|entry| entry.permit_id != permit_id);
        if self.queued.len() != before {
            self.updated_at = now;
            true
        } else {
            false
        }
    }

    /// Prunes queued entries whose permit id is not in `pending`.
    pub fn prune_queued(&mut self, pending: &BTreeSet<String>, now: Timestamp) -> bool {
        let before = self.queued.len();
        self.queued
            .retain(|entry| pending.contains(&entry.permit_id));
        if self.queued.len() != before {
            self.updated_at = now;
            true
        } else {
            false
        }
    }
}

/// Builder release statement check status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatementCheckStatus {
    /// Check passed.
    Passed,
    /// Check failed.
    Failed,
    /// Check skipped.
    Skipped,
    /// Check result unknown.
    Unknown,
}

/// Builder identity in a release statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderIdentity {
    /// Builder node id (Ed25519 public key).
    pub node_id: NodeId,
    /// Optional builder display label.
    #[serde(default)]
    pub label: Option<String>,
}

/// One check reported by the builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatementCheck {
    /// Check name (1..=128).
    pub name: String,
    /// Check status.
    pub status: StatementCheckStatus,
    /// Bounded detail (0..=512).
    #[serde(default)]
    pub detail: String,
}

/// Undo information reported by the builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatementUndo {
    /// Whether the release can be undone.
    pub available: bool,
    /// Plain-language description (0..=512).
    #[serde(default)]
    pub description: String,
}

/// Trusted-builder signed release statement (signer input contract).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BuilderReleaseStatement {
    /// Document schema version.
    pub schema_version: u32,
    /// Statement id.
    pub statement_id: String,
    /// Builder identity.
    pub builder: BuilderIdentity,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Optional tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Optional trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Source revision.
    pub revision: String,
    /// Plain-language summary of what changes.
    pub summary: String,
    /// Who prepared the release.
    pub prepared_by: String,
    /// Planned activation actions.
    pub actions: Vec<GitOpsPullAction>,
    /// Target entries (host, closure, digest).
    pub targets: Vec<AuthorizationEntry>,
    /// Builder-reported checks.
    #[serde(default)]
    pub checks: Vec<StatementCheck>,
    /// Undo information.
    pub undo: StatementUndo,
    /// Builder signature entries.
    pub signatures: Vec<SignatureEntry>,
}

impl BuilderReleaseStatement {
    /// Validates structural fields except signature count/algorithm.
    pub fn validate_content(&self) -> Result<(), AuthorizationError> {
        if self.schema_version != RELEASE_AUTHORIZATION_SCHEMA_VERSION {
            return Err(AuthorizationError::UnsupportedVersion(u64::from(
                self.schema_version,
            )));
        }
        validate_text("statement_id", &self.statement_id, MAX_AUTHORIZATION_TEXT)?;
        if let Some(label) = &self.builder.label {
            validate_text("builder label", label, MAX_AUTHORIZATION_TEXT)?;
        }
        validate_timestamp("issued_at", self.issued_at)?;
        validate_optional_text("tenant", self.tenant.as_deref())?;
        validate_optional_text("trust_domain", self.trust_domain.as_deref())?;
        validate_text("revision", &self.revision, MAX_AUTHORIZATION_TEXT)?;
        validate_text("summary", &self.summary, MAX_STATEMENT_SUMMARY)?;
        validate_text("prepared_by", &self.prepared_by, MAX_AUTHORIZATION_TEXT)?;
        validate_actions(&self.actions)?;
        if self.targets.is_empty() {
            return Err(AuthorizationError::Invalid(
                "builder statement must list at least one target".into(),
            ));
        }
        if self.targets.len() > MAX_AUTHORIZATION_ENTRIES {
            return Err(AuthorizationError::Invalid(format!(
                "builder statement targets exceed {MAX_AUTHORIZATION_ENTRIES} entries"
            )));
        }
        let mut hosts = BTreeSet::new();
        for target in &self.targets {
            target.validate_fields()?;
            if !hosts.insert(target.target_host.as_str()) {
                return Err(AuthorizationError::Invalid(format!(
                    "duplicate target_host `{}` in builder statement",
                    target.target_host
                )));
            }
        }
        if self.checks.len() > MAX_STATEMENT_CHECKS {
            return Err(AuthorizationError::Invalid(format!(
                "builder statement checks exceed {MAX_STATEMENT_CHECKS} entries"
            )));
        }
        for check in &self.checks {
            validate_text("check name", &check.name, MAX_STATEMENT_CHECK_NAME)?;
            validate_bounded_text(
                "check detail",
                &check.detail,
                MAX_STATEMENT_CHECK_DETAIL,
                true,
            )?;
        }
        validate_bounded_text(
            "undo description",
            &self.undo.description,
            MAX_STATEMENT_UNDO_DESCRIPTION,
            true,
        )?;
        Ok(())
    }

    /// Validates structure, signature count and algorithm ids.
    pub fn validate_fields(&self) -> Result<(), AuthorizationError> {
        self.validate_content()?;
        if self.signatures.len() != 1 {
            return Err(AuthorizationError::SignatureCount(self.signatures.len()));
        }
        self.signatures[0].validate_algorithm()?;
        Ok(())
    }

    /// Canonical domain-separated signing bytes (`signatures` removed).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, AuthorizationError> {
        let canonical = canonical_json_without_fields(self, &["signatures"])
            .map_err(|error| AuthorizationError::Invalid(error.to_string()))?;
        Ok(domain_separated(
            BUILDER_RELEASE_STATEMENT_DOMAIN,
            &canonical,
        ))
    }

    /// BLAKE3 digest of the domain-separated signing bytes.
    pub fn digest(&self) -> Result<String, AuthorizationError> {
        Ok(ArtifactHash::of_bytes(&self.signing_bytes()?).to_hex())
    }

    /// Signs the statement with the builder keypair.
    pub fn sign(&mut self, keypair: &NodeKeypair) -> Result<(), AuthorizationError> {
        if keypair.node_id() != self.builder.node_id {
            return Err(AuthorizationError::SignerUnauthorized);
        }
        self.validate_content()?;
        let signer = AuthorizationKeyId::new(keypair.node_id());
        let bytes = self.signing_bytes()?;
        let signature = keypair.sign(&bytes);
        self.signatures = vec![SignatureEntry {
            signer,
            algorithm: ED25519_ALGORITHM.to_string(),
            signature,
        }];
        self.validate_fields()
    }

    /// Verifies structure, signature and the pinned builder key set at `now`.
    pub fn verify(
        &self,
        pinned_builder_keys: &[NodeId],
        now: Timestamp,
    ) -> Result<VerifiedBuilderStatement, AuthorizationError> {
        self.validate_fields()?;
        let signature = &self.signatures[0];
        if signature.signer.node_id() != self.builder.node_id {
            return Err(AuthorizationError::SignerUnauthorized);
        }
        if !pinned_builder_keys.contains(&self.builder.node_id) {
            return Err(AuthorizationError::SignerUnauthorized);
        }
        let bytes = self.signing_bytes()?;
        if !signature.signer.verify(&bytes, &signature.signature) {
            return Err(AuthorizationError::SignatureInvalid);
        }
        if self.issued_at > now + Duration::seconds(MAX_CLOCK_SKEW_SECS) {
            return Err(AuthorizationError::NotYetValid);
        }
        Ok(VerifiedBuilderStatement {
            statement_id: self.statement_id.clone(),
            builder_node_id: self.builder.node_id,
            digest: self.digest()?,
            targets: self.targets.len(),
        })
    }
}

/// Verified builder statement metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBuilderStatement {
    /// Statement id.
    pub statement_id: String,
    /// Verified builder node id.
    pub builder_node_id: NodeId,
    /// Canonical statement digest.
    pub digest: String,
    /// Target count.
    pub targets: usize,
}

/// Parses a release authorization JSON document with the stable error
/// precedence: untyped version check first, then strict typed parsing.
pub fn parse_authorization_bytes(bytes: &[u8]) -> Result<ReleaseAuthorization, AuthorizationError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| AuthorizationError::Invalid(error.to_string()))?;
    parse_authorization_value(value)
}

/// Parses a release authorization JSON value (version check then strict type).
pub fn parse_authorization_value(
    value: serde_json::Value,
) -> Result<ReleaseAuthorization, AuthorizationError> {
    check_untyped_schema_version(&value)?;
    serde_json::from_value::<ReleaseAuthorization>(value)
        .map_err(|error| AuthorizationError::Invalid(error.to_string()))
}

/// Parses a builder release statement JSON document with the same precedence.
pub fn parse_builder_statement_bytes(
    bytes: &[u8],
) -> Result<BuilderReleaseStatement, AuthorizationError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| AuthorizationError::Invalid(error.to_string()))?;
    parse_builder_statement_value(value)
}

/// Parses a builder release statement JSON value (version check then strict type).
pub fn parse_builder_statement_value(
    value: serde_json::Value,
) -> Result<BuilderReleaseStatement, AuthorizationError> {
    check_untyped_schema_version(&value)?;
    serde_json::from_value::<BuilderReleaseStatement>(value)
        .map_err(|error| AuthorizationError::Invalid(error.to_string()))
}

fn check_untyped_schema_version(value: &serde_json::Value) -> Result<(), AuthorizationError> {
    let Some(object) = value.as_object() else {
        return Err(AuthorizationError::Invalid(
            "authorization document must be a JSON object".into(),
        ));
    };
    match object.get("schema_version") {
        Some(serde_json::Value::Number(number)) => match number.as_u64() {
            Some(1) => Ok(()),
            Some(version) => Err(AuthorizationError::UnsupportedVersion(version)),
            None => Err(AuthorizationError::Invalid(
                "schema_version must be a positive integer".into(),
            )),
        },
        Some(_) => Err(AuthorizationError::Invalid(
            "schema_version must be a positive integer".into(),
        )),
        None => Err(AuthorizationError::Invalid("missing schema_version".into())),
    }
}

/// Inbound path classification input for the customer-held closed gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundPath {
    /// Signed target pull permit (any action; rollback is refused by target
    /// verification).
    GitOpsPermit(GitOpsPullAction),
    /// Signed operation request capability.
    Operation(String),
    /// Signed platform policy update.
    PolicyUpdate,
    /// Signed trust-anchor update.
    TrustUpdate,
    /// Signed revocation list.
    KeyRevocation,
    /// Signed desired-state update (recorded, never activates).
    DesiredStateUpdate,
    /// Lease renewal (recorded, never activates).
    LeaseRenew,
    /// Lease revocation (recorded, never activates).
    LeaseRevoke,
    /// Any distributed-build message.
    Build,
    /// Any other message, named for diagnostics.
    Closed(&'static str),
}

/// Closed-gate decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathDecision {
    /// Permit path; target verification enforces authorization.
    Permit,
    /// Allowed read-only operation request (still requires policy grant).
    ReadOnlyOperation,
    /// Policy/trust/revocation signed by an authorization key.
    Governance,
    /// Desired state/lease recorded without activation.
    AuthorityRecord,
    /// Path refused closed before policy evaluation.
    Refuse,
}

impl PathDecision {
    /// Whether the path is allowed by the closed list.
    pub fn is_allowed(self) -> bool {
        !matches!(self, PathDecision::Refuse)
    }
}

/// Classifies an inbound path in customer-held mode (ADR-091 section 4).
///
/// The list is closed: anything not explicitly allowed is refused before
/// policy evaluation.
pub fn classify_customer_held(path: InboundPath) -> PathDecision {
    match path {
        InboundPath::GitOpsPermit(_) => PathDecision::Permit,
        InboundPath::Operation(capability) => {
            if CUSTOMER_HELD_READ_ONLY_CAPABILITIES.contains(&capability.as_str()) {
                PathDecision::ReadOnlyOperation
            } else {
                PathDecision::Refuse
            }
        }
        InboundPath::PolicyUpdate | InboundPath::TrustUpdate | InboundPath::KeyRevocation => {
            PathDecision::Governance
        }
        InboundPath::DesiredStateUpdate | InboundPath::LeaseRenew | InboundPath::LeaseRevoke => {
            PathDecision::AuthorityRecord
        }
        InboundPath::Build | InboundPath::Closed(_) => PathDecision::Refuse,
    }
}

fn domain_separated(prefix: &[u8], canonical: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(prefix.len() + canonical.len());
    out.extend_from_slice(prefix);
    out.extend_from_slice(canonical);
    out
}

fn sorted_actions(actions: &[GitOpsPullAction]) -> Vec<GitOpsPullAction> {
    let mut sorted = actions.to_vec();
    sorted.sort_by_key(|action| action.as_str());
    sorted.dedup();
    sorted
}

fn validate_actions(actions: &[GitOpsPullAction]) -> Result<(), AuthorizationError> {
    if actions.is_empty() {
        return Err(AuthorizationError::Invalid(
            "actions must contain at least one action".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    for action in actions {
        if *action == GitOpsPullAction::Rollback {
            return Err(AuthorizationError::Invalid(
                "rollback is not a valid authorization action".into(),
            ));
        }
        if !seen.insert(action.as_str()) {
            return Err(AuthorizationError::Invalid(format!(
                "actions contains duplicate action `{}`",
                action.as_str()
            )));
        }
    }
    Ok(())
}

fn validate_digest_text(field: &str, value: &str) -> Result<(), AuthorizationError> {
    ArtifactHash::parse_hex(value)
        .map(|_| ())
        .map_err(|error| AuthorizationError::Invalid(format!("{field}: {error}")))
}

fn validate_timestamp(field: &str, value: Timestamp) -> Result<(), AuthorizationError> {
    if value.nanosecond() != 0 {
        return Err(AuthorizationError::Invalid(format!(
            "{field} must be a whole-second UTC timestamp"
        )));
    }
    Ok(())
}

fn validate_text(field: &str, value: &str, max_len: usize) -> Result<(), AuthorizationError> {
    validate_bounded_text(field, value, max_len, false)
}

fn validate_bounded_text(
    field: &str,
    value: &str,
    max_len: usize,
    allow_empty: bool,
) -> Result<(), AuthorizationError> {
    if (!allow_empty && value.is_empty())
        || value.trim() != value
        || value.len() > max_len
        || value.chars().any(char::is_control)
    {
        return Err(AuthorizationError::Invalid(format!(
            "{field} must be {}1..={max_len} trimmed characters without control characters",
            if allow_empty { "0..=" } else { "" }
        )));
    }
    if allow_empty && value.len() > max_len {
        return Err(AuthorizationError::Invalid(format!(
            "{field} exceeds {max_len} bytes"
        )));
    }
    Ok(())
}

fn validate_optional_text(field: &str, value: Option<&str>) -> Result<(), AuthorizationError> {
    if let Some(value) = value {
        validate_text(field, value, MAX_AUTHORIZATION_TEXT)?;
    }
    Ok(())
}

fn validate_state_text(field: &str, value: &str) -> Result<(), AuthorizationError> {
    if value.trim().is_empty() || value.trim() != value || value.len() > MAX_AUTHORIZATION_TEXT {
        return Err(AuthorizationError::StateInvalid(format!(
            "state {field} is empty, untrimmed or too long"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
