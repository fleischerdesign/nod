//! Generic principals, signed requests, delegation grants and approval
//! assertions for node-to-node control-plane authorization.
//!
//! Authorization is never negotiated by a peer: a request is authorized only
//! when its signature, trust anchor, tenant/trust-domain binding, scope and
//! (when delegated) grant all verify. Replay and single-use enforcement are
//! pure state machines supplied by callers.

use std::collections::BTreeMap;
use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::actor::Actor;
use crate::canonical::canonical_json_without_fields;
use crate::capability::NodeCapabilityId;
use crate::errors::NodError;
use crate::identity::{IdentityError, NodeId, NodeKeypair, Nonce, Signature, TrustAnchors};
use crate::time::Timestamp;

/// Maximum clock skew tolerated for issued-at checks.
pub const MAX_CLOCK_SKEW_SECS: i64 = 60;
/// Default maximum entries in a replay/consumed-grant cache.
pub const DEFAULT_REPLAY_CAPACITY: usize = 8192;

/// Principal kind in an actor chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    /// Local OS user.
    LocalUser,
    /// Local agent token identity.
    LocalAgent,
    /// Platform tenant principal.
    Platform,
    /// Node peer principal.
    Node,
}

/// Generic actor/principal identity used by signed requests and grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Principal {
    /// Principal kind.
    pub kind: PrincipalKind,
    /// Subject identifier (user, agent, platform subject or node id hex).
    pub id: String,
    /// Tenant binding, when applicable.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Platform roles.
    #[serde(default)]
    pub roles: Vec<String>,
    /// Numeric uid for local users.
    #[serde(default)]
    pub uid: Option<u32>,
    /// Owner OS user for local agents.
    #[serde(default)]
    pub owner_user: Option<String>,
    /// Supplementary OS groups for local users.
    #[serde(default)]
    pub groups: Vec<String>,
    /// Node id for node principals.
    #[serde(default)]
    pub node_id: Option<NodeId>,
}

impl Principal {
    /// Local OS user principal.
    pub fn local_user(user: impl Into<String>, uid: Option<u32>, groups: Vec<String>) -> Self {
        Self {
            kind: PrincipalKind::LocalUser,
            id: user.into(),
            tenant: None,
            roles: Vec::new(),
            uid,
            owner_user: None,
            groups,
            node_id: None,
        }
    }

    /// Local agent principal.
    pub fn local_agent(agent: impl Into<String>, owner_user: Option<String>) -> Self {
        Self {
            kind: PrincipalKind::LocalAgent,
            id: agent.into(),
            tenant: None,
            roles: Vec::new(),
            uid: None,
            owner_user,
            groups: Vec::new(),
            node_id: None,
        }
    }

    /// Platform tenant principal (`platform:<tenant>/<subject>`).
    pub fn platform(
        tenant: impl Into<String>,
        subject: impl Into<String>,
        roles: Vec<String>,
    ) -> Self {
        Self {
            kind: PrincipalKind::Platform,
            id: subject.into(),
            tenant: Some(tenant.into()),
            roles,
            uid: None,
            owner_user: None,
            groups: Vec::new(),
            node_id: None,
        }
    }

    /// Node peer principal (`node:<id>`).
    pub fn node(node_id: NodeId, tenant: Option<String>) -> Self {
        Self {
            kind: PrincipalKind::Node,
            id: node_id.to_hex(),
            tenant,
            roles: Vec::new(),
            uid: None,
            owner_user: None,
            groups: Vec::new(),
            node_id: Some(node_id),
        }
    }

    /// Stable display identifier (`user:alice`, `platform:acme/alice`, `node:<hex>`).
    pub fn display_id(&self) -> String {
        match self.kind {
            PrincipalKind::LocalUser => format!("user:{}", self.id),
            PrincipalKind::LocalAgent => format!("agent:{}", self.id),
            PrincipalKind::Platform => format!(
                "platform:{}/{}",
                self.tenant.as_deref().unwrap_or(""),
                self.id
            ),
            PrincipalKind::Node => format!("node:{}", self.id),
        }
    }

    /// Tenant binding, when the principal is tenant-bound.
    pub fn tenant(&self) -> Option<&str> {
        self.tenant.as_deref()
    }

    /// Whether a policy pattern is syntactically valid for a principal.
    ///
    /// In addition to local actor patterns (`user:`, `uid:`, `group:`,
    /// `agent:`), platform and peer principals use `platform:<tenant>/<subject>`,
    /// `platform:<tenant>/*`, `platform:*`, `node:<id>`, `node:*` and
    /// `role:<role>`.
    pub fn is_valid_pattern(pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern == "*" || pattern == "platform:*" || pattern == "node:*" {
            return true;
        }
        if let Some(rest) = pattern.strip_prefix("platform:") {
            let Some((tenant, subject)) = rest.split_once('/') else {
                return false;
            };
            return !tenant.is_empty()
                && !subject.is_empty()
                && !tenant.chars().any(char::is_whitespace)
                && !subject.chars().any(char::is_whitespace);
        }
        if let Some(role) = pattern.strip_prefix("role:") {
            return !role.is_empty() && !role.chars().any(char::is_whitespace);
        }
        if let Some(node) = pattern.strip_prefix("node:") {
            return node.len() == 64
                && node
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
        }
        Actor::is_valid_pattern(pattern)
    }

    /// Whether this principal matches one policy pattern.
    pub fn matches_pattern(&self, pattern: &str) -> bool {
        let pattern = pattern.trim();
        if pattern == "*" {
            return true;
        }
        if pattern == "platform:*" {
            return self.kind == PrincipalKind::Platform;
        }
        if pattern == "node:*" {
            return self.kind == PrincipalKind::Node;
        }
        if let Some(rest) = pattern.strip_prefix("platform:") {
            if self.kind != PrincipalKind::Platform {
                return false;
            }
            let Some((tenant, subject)) = rest.split_once('/') else {
                return false;
            };
            return self.tenant.as_deref() == Some(tenant)
                && (subject == "*" || self.id == subject);
        }
        if let Some(role) = pattern.strip_prefix("role:") {
            return !role.is_empty()
                && self
                    .roles
                    .iter()
                    .any(|candidate| candidate.eq_ignore_ascii_case(role));
        }
        if let Some(node) = pattern.strip_prefix("node:") {
            return self.kind == PrincipalKind::Node
                && self.node_id.is_some_and(|id| id.to_hex() == node);
        }
        match self.kind {
            PrincipalKind::LocalUser => {
                if let Some(name) = pattern.strip_prefix("user:") {
                    return self.id == name;
                }
                if let Some(uid) = pattern.strip_prefix("uid:") {
                    return uid.parse::<u32>().ok() == self.uid;
                }
                if let Some(group) = pattern.strip_prefix("group:") {
                    return self.groups.iter().any(|candidate| candidate == group);
                }
                false
            }
            PrincipalKind::LocalAgent => {
                if let Some(agent) = pattern.strip_prefix("agent:") {
                    return agent == "*" || self.id == agent;
                }
                false
            }
            PrincipalKind::Platform | PrincipalKind::Node => false,
        }
    }

    /// Whether any pattern matches this principal.
    pub fn matches_any(&self, patterns: &[String]) -> bool {
        patterns.iter().any(|pattern| self.matches_pattern(pattern))
    }

    /// Builds a principal from a local authenticated actor.
    pub fn from_actor(actor: &Actor) -> Self {
        match &actor.agent {
            Some(agent) => Self {
                kind: PrincipalKind::LocalAgent,
                id: agent.clone(),
                tenant: None,
                roles: Vec::new(),
                uid: Some(actor.uid),
                owner_user: Some(actor.user.clone()),
                groups: actor.groups.clone(),
                node_id: None,
            },
            None => Self::local_user(actor.user.clone(), Some(actor.uid), actor.groups.clone()),
        }
    }

    /// Converts a local principal back into an actor, when applicable.
    pub fn as_actor(&self) -> Option<Actor> {
        match self.kind {
            PrincipalKind::LocalUser => Some(Actor {
                uid: self.uid.unwrap_or(u32::MAX),
                user: self.id.clone(),
                groups: self.groups.clone(),
                agent: None,
            }),
            PrincipalKind::LocalAgent => Some(Actor {
                uid: self.uid.unwrap_or(u32::MAX),
                user: self.owner_user.clone().unwrap_or_else(|| self.id.clone()),
                groups: self.groups.clone(),
                agent: Some(self.id.clone()),
            }),
            PrincipalKind::Platform | PrincipalKind::Node => None,
        }
    }

    /// Validates principal fields and kind-specific invariants.
    pub fn validate(&self) -> Result<(), TrustError> {
        if self.id.trim().is_empty() || self.id.len() > 256 {
            return Err(TrustError::InvalidInput(
                "principal id must be 1..=256 characters".into(),
            ));
        }
        if self.id.chars().any(char::is_whitespace) {
            return Err(TrustError::InvalidInput(
                "principal id must not contain whitespace".into(),
            ));
        }
        match self.kind {
            PrincipalKind::LocalUser => {
                if self.tenant.is_some() || self.node_id.is_some() {
                    return Err(TrustError::InvalidInput(
                        "local user principal must not carry tenant or node id".into(),
                    ));
                }
            }
            PrincipalKind::LocalAgent => {
                if self.tenant.is_some() || self.node_id.is_some() {
                    return Err(TrustError::InvalidInput(
                        "local agent principal must not carry tenant or node id".into(),
                    ));
                }
            }
            PrincipalKind::Platform => {
                let Some(tenant) = &self.tenant else {
                    return Err(TrustError::InvalidInput(
                        "platform principal requires a tenant".into(),
                    ));
                };
                if tenant.trim().is_empty() || self.node_id.is_some() {
                    return Err(TrustError::InvalidInput(
                        "platform principal requires a non-empty tenant and no node id".into(),
                    ));
                }
                if self.roles.iter().any(|role| role.trim().is_empty()) {
                    return Err(TrustError::InvalidInput(
                        "platform roles must not be empty".into(),
                    ));
                }
            }
            PrincipalKind::Node => {
                let Some(node_id) = self.node_id else {
                    return Err(TrustError::InvalidInput(
                        "node principal requires node_id".into(),
                    ));
                };
                if self.id != node_id.to_hex() {
                    return Err(TrustError::InvalidInput(
                        "node principal id must equal node_id hex".into(),
                    ));
                }
                if self.roles.len() > 64 || self.groups.len() > 64 {
                    return Err(TrustError::InvalidInput(
                        "principal roles/groups exceed limit".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

impl fmt::Display for Principal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_id())
    }
}

/// Expected scope and bindings for verifying a grant/request/approval.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestScope {
    /// Expected capability.
    pub capability: Option<NodeCapabilityId>,
    /// Expected target.
    pub target: Option<String>,
    /// Expected operation name.
    pub operation: Option<String>,
    /// Expected plan hash.
    pub plan_hash: Option<String>,
    /// Expected tenant.
    pub tenant: Option<String>,
    /// Expected trust domain.
    pub trust_domain: Option<String>,
    /// Expected authority epoch.
    pub authority_epoch: Option<u64>,
}

/// Errors from trust, signature, grant and replay verification.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TrustError {
    /// Signature verification failed.
    #[error("invalid signature")]
    InvalidSignature,
    /// Signer/issuer is not a configured trust anchor.
    #[error("unknown trust anchor")]
    UnknownAnchor,
    /// Deadline or expiry passed.
    #[error("request or grant has expired")]
    Expired,
    /// Issued-at is too far in the future.
    #[error("request or grant is not valid yet")]
    NotYetValid,
    /// Nonce replay detected.
    #[error("nonce replay detected")]
    Replay,
    /// Replay cache is full.
    #[error("replay cache is full")]
    ReplayCacheFull,
    /// A grant is required for a non-anchor signer.
    #[error("delegation grant required for non-anchor signer")]
    GrantRequired,
    /// A single-use grant was already consumed.
    #[error("delegation grant was already used")]
    DuplicateGrant,
    /// Tenant mismatch.
    #[error("tenant mismatch")]
    WrongTenant,
    /// Trust-domain mismatch.
    #[error("trust-domain mismatch")]
    WrongTrustDomain,
    /// Scope (capability/target/operation/epoch) mismatch.
    #[error("request scope mismatch")]
    ScopeMismatch,
    /// Plan hash mismatch.
    #[error("plan hash mismatch")]
    PlanMismatch,
    /// Approval assertion invalid or self-approved.
    #[error("approval assertion invalid: {0}")]
    ApprovalInvalid(String),
    /// Invalid input.
    #[error("invalid trust input: {0}")]
    InvalidInput(String),
    /// Identity error converted into a trust error.
    #[error("identity error: {0}")]
    Identity(String),
}

impl From<IdentityError> for TrustError {
    fn from(error: IdentityError) -> Self {
        TrustError::Identity(error.to_string())
    }
}

impl From<TrustError> for NodError {
    fn from(error: TrustError) -> Self {
        match error {
            TrustError::WrongTenant
            | TrustError::WrongTrustDomain
            | TrustError::ScopeMismatch
            | TrustError::PlanMismatch => NodError::refused(error.to_string()),
            TrustError::InvalidInput(_) => NodError::config(error.to_string()),
            TrustError::ApprovalInvalid(message) => {
                let reason = if message.contains("distinct") {
                    "self_approval"
                } else {
                    "invalid"
                };
                NodError::policy_with_reason("policy.approval_invalid", message, reason)
            }
            _ => NodError::auth(error.to_string()),
        }
    }
}

fn check_time_window(
    issued_at: Timestamp,
    expires_at: Timestamp,
    now: Timestamp,
) -> Result<(), TrustError> {
    if expires_at <= issued_at {
        return Err(TrustError::InvalidInput(
            "expiry must be after issued_at".into(),
        ));
    }
    if now < issued_at && (issued_at - now).num_seconds() > MAX_CLOCK_SKEW_SECS {
        return Err(TrustError::NotYetValid);
    }
    if now >= expires_at {
        return Err(TrustError::Expired);
    }
    Ok(())
}

fn scope_capability_matches(
    expected: Option<&NodeCapabilityId>,
    actual: &NodeCapabilityId,
) -> bool {
    expected.is_none_or(|wanted| wanted == actual)
}

/// Signed delegation grant from a trusted anchor to a subject principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DelegationGrant {
    /// Unique grant id (single-use replay key when `single_use`).
    pub grant_id: String,
    /// Issuer principal.
    pub issuer: Principal,
    /// Issuer node id / trust anchor.
    pub issuer_node_id: NodeId,
    /// Delegate subject principal.
    pub subject: Principal,
    /// Capability the grant is scoped to.
    pub capability: NodeCapabilityId,
    /// Target host/fleet the grant is scoped to.
    pub target: String,
    /// Optional operation name scope.
    #[serde(default)]
    pub operation: Option<String>,
    /// Optional plan hash scope.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Optional authority epoch scope.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Grant issue time.
    pub issued_at: Timestamp,
    /// Grant expiry.
    pub expires_at: Timestamp,
    /// Fresh grant nonce.
    pub nonce: Nonce,
    /// Whether the grant may be consumed once.
    #[serde(default)]
    pub single_use: bool,
    /// Issuer signature.
    pub signature: Signature,
}

impl DelegationGrant {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, TrustError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| TrustError::InvalidInput(error.to_string()))
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), TrustError> {
        if self.grant_id.trim().is_empty() || self.grant_id.len() > 256 {
            return Err(TrustError::InvalidInput(
                "grant_id must be 1..=256 characters".into(),
            ));
        }
        if self.target.trim().is_empty() || self.target.len() > 256 {
            return Err(TrustError::InvalidInput(
                "grant target must be 1..=256 characters".into(),
            ));
        }
        self.issuer.validate()?;
        self.subject.validate()?;
        if self.issuer_node_id.to_hex() != self.issuer.id
            && self.issuer.kind != PrincipalKind::Platform
            && self.issuer.kind != PrincipalKind::LocalUser
            && self.issuer.kind != PrincipalKind::LocalAgent
        {
            return Err(TrustError::InvalidInput(
                "grant issuer_node_id does not match issuer principal".into(),
            ));
        }
        if self.expires_at <= self.issued_at {
            return Err(TrustError::InvalidInput(
                "grant expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the grant with the issuer key.
    pub fn sign(&mut self, issuer_key: &NodeKeypair) -> Result<(), TrustError> {
        if self.issuer_node_id != issuer_key.node_id() {
            return Err(TrustError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = issuer_key.sign(&bytes);
        Ok(())
    }

    /// Verifies signature, anchor, time window and scope.
    pub fn verify(
        &self,
        anchors: &TrustAnchors,
        scope: &RequestScope,
        now: Timestamp,
    ) -> Result<(), TrustError> {
        self.validate_fields()?;
        if !anchors.contains(&self.issuer_node_id) {
            return Err(TrustError::UnknownAnchor);
        }
        let bytes = self.signing_bytes()?;
        if !self.issuer_node_id.verify(&bytes, &self.signature) {
            return Err(TrustError::InvalidSignature);
        }
        check_time_window(self.issued_at, self.expires_at, now)?;
        if !scope_capability_matches(scope.capability.as_ref(), &self.capability) {
            return Err(TrustError::ScopeMismatch);
        }
        if let Some(target) = &scope.target {
            if target != &self.target {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(operation) = &scope.operation {
            if self.operation.as_deref() != Some(operation.as_str()) {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(plan_hash) = &scope.plan_hash {
            if self.plan_hash.as_deref() != Some(plan_hash.as_str()) {
                return Err(TrustError::PlanMismatch);
            }
        }
        if let Some(epoch) = scope.authority_epoch {
            if self.authority_epoch != Some(epoch) {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(tenant) = &scope.tenant {
            if self.tenant.as_deref() != Some(tenant.as_str()) {
                return Err(TrustError::WrongTenant);
            }
        }
        if let Some(domain) = &scope.trust_domain {
            if self.trust_domain.as_deref() != Some(domain.as_str()) {
                return Err(TrustError::WrongTrustDomain);
            }
        }
        Ok(())
    }
}

/// Signed approval assertion for a capability/plan hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ApprovalAssertion {
    /// Unique approval id.
    pub approval_id: String,
    /// Optional requester principal for self-approval rejection.
    #[serde(default)]
    pub requester: Option<Principal>,
    /// Approver principal.
    pub approver: Principal,
    /// Approved capability.
    pub capability: NodeCapabilityId,
    /// Approved plan hash.
    pub plan_hash: String,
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
    /// Fresh assertion nonce.
    pub nonce: Nonce,
    /// Approver signing node id / anchor.
    pub signer: NodeId,
    /// Signature over the assertion fields.
    pub signature: Signature,
}

impl ApprovalAssertion {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, TrustError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| TrustError::InvalidInput(error.to_string()))
    }

    /// Signs the assertion with the approver key.
    pub fn sign(&mut self, signer_key: &NodeKeypair) -> Result<(), TrustError> {
        if self.signer != signer_key.node_id() {
            return Err(TrustError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = signer_key.sign(&bytes);
        Ok(())
    }

    /// Validates structural fields.
    pub fn validate_fields(&self) -> Result<(), TrustError> {
        if self.approval_id.trim().is_empty() || self.approval_id.len() > 256 {
            return Err(TrustError::InvalidInput(
                "approval_id must be 1..=256 characters".into(),
            ));
        }
        if self.plan_hash.trim().is_empty() || self.plan_hash.len() > 256 {
            return Err(TrustError::InvalidInput(
                "approval plan_hash must be 1..=256 characters".into(),
            ));
        }
        self.approver.validate()?;
        if let Some(requester) = &self.requester {
            requester.validate()?;
        }
        if self.expires_at <= self.issued_at {
            return Err(TrustError::InvalidInput(
                "approval expires_at must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Verifies signature, anchor, time, scope, and distinct approver.
    pub fn verify(
        &self,
        anchors: &TrustAnchors,
        scope: &RequestScope,
        now: Timestamp,
    ) -> Result<(), TrustError> {
        self.validate_fields()?;
        if !anchors.contains(&self.signer) {
            return Err(TrustError::UnknownAnchor);
        }
        let bytes = self.signing_bytes()?;
        if !self.signer.verify(&bytes, &self.signature) {
            return Err(TrustError::InvalidSignature);
        }
        check_time_window(self.issued_at, self.expires_at, now)?;
        if let Some(requester) = &self.requester {
            if requester.display_id() == self.approver.display_id() {
                return Err(TrustError::ApprovalInvalid(
                    "approver must be distinct from requester".into(),
                ));
            }
        }
        if !scope_capability_matches(scope.capability.as_ref(), &self.capability) {
            return Err(TrustError::ScopeMismatch);
        }
        if let Some(plan_hash) = &scope.plan_hash {
            if plan_hash != &self.plan_hash {
                return Err(TrustError::PlanMismatch);
            }
        }
        if let Some(tenant) = &scope.tenant {
            if self.tenant.as_deref() != Some(tenant.as_str()) {
                return Err(TrustError::WrongTenant);
            }
        }
        if let Some(domain) = &scope.trust_domain {
            if self.trust_domain.as_deref() != Some(domain.as_str()) {
                return Err(TrustError::WrongTrustDomain);
            }
        }
        Ok(())
    }
}

/// Signed request from a platform/coordinator/node/local principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SignedRequest {
    /// Request id.
    pub request_id: String,
    /// Operation name.
    pub operation: String,
    /// Required capability.
    pub capability: NodeCapabilityId,
    /// Target host/fleet.
    pub target: String,
    /// Optional plan hash.
    #[serde(default)]
    pub plan_hash: Option<String>,
    /// Optional authority epoch.
    #[serde(default)]
    pub authority_epoch: Option<u64>,
    /// Tenant binding.
    #[serde(default)]
    pub tenant: Option<String>,
    /// Trust-domain binding.
    #[serde(default)]
    pub trust_domain: Option<String>,
    /// Actor chain from authority to requester.
    pub actor_chain: Vec<Principal>,
    /// Optional delegation grant.
    #[serde(default)]
    pub delegation_grant: Option<DelegationGrant>,
    /// Optional signed approval assertion.
    #[serde(default)]
    pub approval_assertion: Option<ApprovalAssertion>,
    /// Issue time.
    pub issued_at: Timestamp,
    /// Request deadline.
    pub deadline: Timestamp,
    /// Fresh request nonce.
    pub nonce: Nonce,
    /// Signing node id.
    pub signer: NodeId,
    /// Signature over the request fields.
    pub signature: Signature,
}

/// Result of successful signed-request verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedRequest {
    /// Request id.
    pub request_id: String,
    /// Verified signer node id.
    pub signer: NodeId,
    /// Verified grant id, when a grant authorized the request.
    pub grant_id: Option<String>,
    /// Whether the verified grant is single-use.
    pub single_use_grant: bool,
    /// Verified approval id, when supplied.
    pub approval_id: Option<String>,
}

impl SignedRequest {
    /// Canonical signing bytes (all fields except `signature`).
    pub fn signing_bytes(&self) -> Result<Vec<u8>, TrustError> {
        canonical_json_without_fields(self, &["signature"])
            .map_err(|error| TrustError::InvalidInput(error.to_string()))
    }

    /// Validates structural fields and actor-chain consistency.
    pub fn validate_fields(&self) -> Result<(), TrustError> {
        if self.request_id.trim().is_empty() || self.request_id.len() > 256 {
            return Err(TrustError::InvalidInput(
                "request_id must be 1..=256 characters".into(),
            ));
        }
        if self.operation.trim().is_empty() || self.operation.len() > 256 {
            return Err(TrustError::InvalidInput(
                "operation must be 1..=256 characters".into(),
            ));
        }
        if self.target.trim().is_empty() || self.target.len() > 256 {
            return Err(TrustError::InvalidInput(
                "target must be 1..=256 characters".into(),
            ));
        }
        if self.actor_chain.is_empty() || self.actor_chain.len() > 32 {
            return Err(TrustError::InvalidInput(
                "actor_chain must contain 1..=32 principals".into(),
            ));
        }
        for principal in &self.actor_chain {
            principal.validate()?;
            if let Some(tenant) = principal.tenant() {
                if self.tenant.as_deref() != Some(tenant) {
                    return Err(TrustError::WrongTenant);
                }
            }
        }
        if self.deadline <= self.issued_at {
            return Err(TrustError::InvalidInput(
                "request deadline must be after issued_at".into(),
            ));
        }
        Ok(())
    }

    /// Signs the request with `signer_key`.
    pub fn sign(&mut self, signer_key: &NodeKeypair) -> Result<(), TrustError> {
        if self.signer != signer_key.node_id() {
            return Err(TrustError::InvalidSignature);
        }
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        self.signature = signer_key.sign(&bytes);
        Ok(())
    }

    /// Builds the scope represented by this request.
    pub fn scope(&self) -> RequestScope {
        RequestScope {
            capability: Some(self.capability.clone()),
            target: Some(self.target.clone()),
            operation: Some(self.operation.clone()),
            plan_hash: self.plan_hash.clone(),
            tenant: self.tenant.clone(),
            trust_domain: self.trust_domain.clone(),
            authority_epoch: self.authority_epoch,
        }
    }

    /// Verifies signature, anchor/delegation, scope, tenant, deadline and
    /// optional approval assertion.
    pub fn verify(
        &self,
        anchors: &TrustAnchors,
        expected: &RequestScope,
        now: Timestamp,
    ) -> Result<VerifiedRequest, TrustError> {
        self.validate_fields()?;
        let bytes = self.signing_bytes()?;
        if !self.signer.verify(&bytes, &self.signature) {
            return Err(TrustError::InvalidSignature);
        }
        self.verify_claims(anchors, expected, now)
    }

    /// Verifies all claims after an outer transport/message signature has
    /// already been verified over different wire fields.
    pub fn verify_claims(
        &self,
        anchors: &TrustAnchors,
        expected: &RequestScope,
        now: Timestamp,
    ) -> Result<VerifiedRequest, TrustError> {
        self.validate_fields()?;
        check_time_window(self.issued_at, self.deadline, now)?;

        if let Some(expected_capability) = &expected.capability {
            if expected_capability != &self.capability {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(expected_target) = &expected.target {
            if expected_target != &self.target {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(expected_operation) = &expected.operation {
            if expected_operation != &self.operation {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(expected_plan) = &expected.plan_hash {
            if self.plan_hash.as_deref() != Some(expected_plan.as_str()) {
                return Err(TrustError::PlanMismatch);
            }
        }
        if let Some(expected_epoch) = expected.authority_epoch {
            if self.authority_epoch != Some(expected_epoch) {
                return Err(TrustError::ScopeMismatch);
            }
        }
        if let Some(expected_tenant) = &expected.tenant {
            if self.tenant.as_deref() != Some(expected_tenant.as_str()) {
                return Err(TrustError::WrongTenant);
            }
        }
        if let Some(expected_domain) = &expected.trust_domain {
            if self.trust_domain.as_deref() != Some(expected_domain.as_str()) {
                return Err(TrustError::WrongTrustDomain);
            }
        }

        let scope = self.scope();
        let direct_authority = anchors.contains(&self.signer);
        let mut grant_id = None;
        let mut single_use_grant = false;
        if let Some(grant) = &self.delegation_grant {
            grant.verify(anchors, &scope, now)?;
            if !self.actor_chain.contains(&grant.subject) {
                return Err(TrustError::ScopeMismatch);
            }
            grant_id = Some(grant.grant_id.clone());
            single_use_grant = grant.single_use;
        } else if !direct_authority {
            return Err(TrustError::GrantRequired);
        }
        if !direct_authority {
            let last = self
                .actor_chain
                .last()
                .ok_or_else(|| TrustError::InvalidInput("empty actor chain".into()))?;
            let Some(grant) = &self.delegation_grant else {
                return Err(TrustError::GrantRequired);
            };
            if last != &grant.subject {
                return Err(TrustError::ScopeMismatch);
            }
            if last.kind != PrincipalKind::Node {
                return Err(TrustError::ScopeMismatch);
            }
            if last.node_id != Some(self.signer) {
                return Err(TrustError::InvalidSignature);
            }
        }
        let approval_id = if let Some(assertion) = &self.approval_assertion {
            assertion.verify(anchors, &scope, now)?;
            Some(assertion.approval_id.clone())
        } else {
            None
        };

        Ok(VerifiedRequest {
            request_id: self.request_id.clone(),
            signer: self.signer,
            grant_id,
            single_use_grant,
            approval_id,
        })
    }
}

/// Bounded nonce replay guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayGuard {
    capacity: usize,
    entries: BTreeMap<Nonce, Timestamp>,
}

impl ReplayGuard {
    /// Creates a guard retaining at most `capacity` active nonces.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: BTreeMap::new(),
        }
    }

    /// Records `nonce` until `expires_at`; rejects duplicates.
    pub fn check_and_record(
        &mut self,
        nonce: Nonce,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), TrustError> {
        self.prune(now);
        if self.entries.contains_key(&nonce) {
            return Err(TrustError::Replay);
        }
        if self.entries.len() >= self.capacity {
            return Err(TrustError::ReplayCacheFull);
        }
        self.entries.insert(nonce, expires_at);
        Ok(())
    }

    /// Removes expired nonce entries.
    pub fn prune(&mut self, now: Timestamp) {
        self.entries.retain(|_, expires_at| *expires_at > now);
    }

    /// Number of active entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the guard has no entries.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Bounded single-use grant consumption set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumedGrantSet {
    capacity: usize,
    entries: BTreeMap<String, Timestamp>,
}

impl ConsumedGrantSet {
    /// Creates a set retaining at most `capacity` active grant ids.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: BTreeMap::new(),
        }
    }

    /// Consumes a single-use grant id until its expiry.
    pub fn consume(
        &mut self,
        grant_id: &str,
        expires_at: Timestamp,
        now: Timestamp,
    ) -> Result<(), TrustError> {
        self.prune(now);
        if self.entries.contains_key(grant_id) {
            return Err(TrustError::DuplicateGrant);
        }
        if self.entries.len() >= self.capacity {
            return Err(TrustError::ReplayCacheFull);
        }
        self.entries.insert(grant_id.to_string(), expires_at);
        Ok(())
    }

    /// Removes expired grant ids.
    pub fn prune(&mut self, now: Timestamp) {
        self.entries.retain(|_, expires_at| *expires_at > now);
    }

    /// Number of active entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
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

    fn scope() -> RequestScope {
        RequestScope {
            capability: Some(NodeCapabilityId::parse("exec.activate").unwrap()),
            target: Some("web-1".into()),
            operation: Some("deploy_apply".into()),
            plan_hash: Some("plan-123".into()),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: Some(7),
        }
    }

    fn grant(issuer: &NodeKeypair, subject: Principal) -> DelegationGrant {
        let mut grant = DelegationGrant {
            grant_id: "grant-1".into(),
            issuer: Principal::platform("acme", "coordinator", vec!["coordinator".into()]),
            issuer_node_id: issuer.node_id(),
            subject,
            capability: NodeCapabilityId::parse("exec.activate").unwrap(),
            target: "web-1".into(),
            operation: Some("deploy_apply".into()),
            plan_hash: Some("plan-123".into()),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: Some(7),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([1; 32]),
            single_use: true,
            signature: Signature::from_bytes([0; 64]),
        };
        grant.sign(issuer).unwrap();
        grant
    }

    fn request(
        signer: &NodeKeypair,
        chain: Vec<Principal>,
        grant: Option<DelegationGrant>,
    ) -> SignedRequest {
        let mut request = SignedRequest {
            request_id: "req-1".into(),
            operation: "deploy_apply".into(),
            capability: NodeCapabilityId::parse("exec.activate").unwrap(),
            target: "web-1".into(),
            plan_hash: Some("plan-123".into()),
            authority_epoch: Some(7),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            actor_chain: chain,
            delegation_grant: grant,
            approval_assertion: None,
            issued_at: now(),
            deadline: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([2; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(signer).unwrap();
        request
    }

    #[test]
    fn principal_display_and_validation() {
        let node = key(1).node_id();
        let platform = Principal::platform("acme", "alice", vec!["operator".into()]);
        assert_eq!(platform.display_id(), "platform:acme/alice");
        platform.validate().unwrap();
        let node_principal = Principal::node(node, Some("acme".into()));
        assert_eq!(node_principal.display_id(), format!("node:{node}"));
        node_principal.validate().unwrap();
        let local = Principal::local_user("alice", Some(1000), vec!["wheel".into()]);
        assert_eq!(local.display_id(), "user:alice");
        local.validate().unwrap();
        let bad = Principal {
            kind: PrincipalKind::Platform,
            id: "alice".into(),
            tenant: None,
            roles: vec![],
            uid: None,
            owner_user: None,
            groups: vec![],
            node_id: None,
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn direct_anchor_request_verifies_and_checks_scope_and_signature() {
        let issuer = key(10);
        let anchors = TrustAnchors::new([issuer.node_id()]);
        let chain = vec![Principal::platform(
            "acme",
            "alice",
            vec!["operator".into()],
        )];
        let request = request(&issuer, chain, None);
        let verified = request.verify(&anchors, &scope(), now()).unwrap();
        assert_eq!(verified.signer, issuer.node_id());
        assert!(verified.grant_id.is_none());

        let mut wrong = request.clone();
        wrong.signature = Signature::from_bytes([9; 64]);
        assert_eq!(
            wrong.verify(&anchors, &scope(), now()),
            Err(TrustError::InvalidSignature)
        );

        let mut wrong_plan = scope();
        wrong_plan.plan_hash = Some("other".into());
        assert_eq!(
            request.verify(&anchors, &wrong_plan, now()),
            Err(TrustError::PlanMismatch)
        );

        let mut wrong_tenant = scope();
        wrong_tenant.tenant = Some("other".into());
        assert_eq!(
            request.verify(&anchors, &wrong_tenant, now()),
            Err(TrustError::WrongTenant)
        );

        assert_eq!(
            request.verify(&anchors, &scope(), from_unix_secs(1_700_000_301)),
            Err(TrustError::Expired)
        );
    }

    #[test]
    fn non_anchor_peer_requires_valid_delegation_grant() {
        let issuer = key(10);
        let peer = key(20);
        let anchors = TrustAnchors::new([issuer.node_id()]);
        let peer_principal = Principal::node(peer.node_id(), Some("acme".into()));
        let chain = vec![
            Principal::platform("acme", "coordinator", vec!["coordinator".into()]),
            peer_principal.clone(),
        ];

        let without_grant = request(&peer, chain.clone(), None);
        assert_eq!(
            without_grant.verify(&anchors, &scope(), now()),
            Err(TrustError::GrantRequired)
        );

        let valid_grant = grant(&issuer, peer_principal.clone());
        let with_grant = request(&peer, chain.clone(), Some(valid_grant.clone()));
        let verified = with_grant.verify(&anchors, &scope(), now()).unwrap();
        assert_eq!(verified.grant_id.as_deref(), Some("grant-1"));
        assert!(verified.single_use_grant);

        // Wrong tenant in grant is rejected.
        let mut wrong_grant = valid_grant.clone();
        wrong_grant.tenant = Some("other".into());
        wrong_grant.sign(&issuer).unwrap();
        let bad = request(&peer, chain.clone(), Some(wrong_grant));
        assert_eq!(
            bad.verify(&anchors, &scope(), now()),
            Err(TrustError::WrongTenant)
        );

        // A non-anchor signer cannot delegate a grant to a non-node subject.
        let platform_subject = Principal::platform("acme", "delegated", vec!["operator".into()]);
        let platform_grant = grant(&issuer, platform_subject.clone());
        let bad = request(&peer, vec![platform_subject], Some(platform_grant));
        assert_eq!(
            bad.verify(&anchors, &scope(), now()),
            Err(TrustError::ScopeMismatch)
        );

        // Unknown grant issuer is rejected.
        let other_issuer = key(11);
        let untrusted_grant = grant(&other_issuer, peer_principal);
        let bad = request(&peer, chain, Some(untrusted_grant));
        assert_eq!(
            bad.verify(&anchors, &scope(), now()),
            Err(TrustError::UnknownAnchor)
        );
    }

    #[test]
    fn approval_assertion_verifies_and_rejects_self_approval() {
        let issuer = key(10);
        let approver = key(11);
        let anchors = TrustAnchors::new([issuer.node_id(), approver.node_id()]);
        let requester = Principal::platform("acme", "alice", vec!["operator".into()]);
        let mut assertion = ApprovalAssertion {
            approval_id: "approval-1".into(),
            requester: Some(requester.clone()),
            approver: Principal::platform("acme", "bob", vec!["approver".into()]),
            capability: NodeCapabilityId::parse("exec.activate").unwrap(),
            plan_hash: "plan-123".into(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([4; 32]),
            signer: approver.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        assertion.sign(&approver).unwrap();
        assertion.verify(&anchors, &scope(), now()).unwrap();

        let mut self_approved = assertion.clone();
        self_approved.approver = requester;
        self_approved.sign(&approver).unwrap();
        assert!(matches!(
            self_approved.verify(&anchors, &scope(), now()),
            Err(TrustError::ApprovalInvalid(_))
        ));

        let mut request = request(
            &issuer,
            vec![Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )],
            None,
        );
        request.approval_assertion = Some(assertion);
        request.sign(&issuer).unwrap();
        let verified = request.verify(&anchors, &scope(), now()).unwrap();
        assert_eq!(verified.approval_id.as_deref(), Some("approval-1"));
    }

    #[test]
    fn signed_request_nonce_is_replay_protected() {
        let issuer = key(10);
        let anchors = TrustAnchors::new([issuer.node_id()]);
        let request = request(
            &issuer,
            vec![Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )],
            None,
        );
        let mut guard = ReplayGuard::new(8);
        guard
            .check_and_record(request.nonce, request.deadline, now())
            .unwrap();
        request.verify(&anchors, &scope(), now()).unwrap();
        assert_eq!(
            guard.check_and_record(request.nonce, request.deadline, now()),
            Err(TrustError::Replay)
        );
    }

    #[test]
    fn replay_guard_and_consumed_grants_are_bounded_and_expire() {
        let mut guard = ReplayGuard::new(2);
        let nonce = Nonce::from_bytes([5; 32]);
        guard
            .check_and_record(nonce, from_unix_secs(1_700_000_100), now())
            .unwrap();
        assert_eq!(
            guard.check_and_record(nonce, from_unix_secs(1_700_000_100), now()),
            Err(TrustError::Replay)
        );
        guard
            .check_and_record(
                Nonce::from_bytes([6; 32]),
                from_unix_secs(1_700_000_100),
                now(),
            )
            .unwrap();
        assert_eq!(
            guard.check_and_record(
                Nonce::from_bytes([7; 32]),
                from_unix_secs(1_700_000_100),
                now()
            ),
            Err(TrustError::ReplayCacheFull)
        );
        guard.prune(from_unix_secs(1_700_000_100));
        assert!(guard.is_empty());

        let mut consumed = ConsumedGrantSet::new(2);
        consumed
            .consume("grant-1", from_unix_secs(1_700_000_100), now())
            .unwrap();
        assert_eq!(
            consumed.consume("grant-1", from_unix_secs(1_700_000_100), now()),
            Err(TrustError::DuplicateGrant)
        );
        consumed.prune(from_unix_secs(1_700_000_100));
        assert!(consumed.is_empty());
    }
    #[test]
    fn principal_patterns_and_local_actor_round_trip() {
        let platform = Principal::platform("acme", "alice", vec!["operator".into()]);
        assert!(platform.matches_pattern("platform:acme/alice"));
        assert!(platform.matches_pattern("platform:acme/*"));
        assert!(platform.matches_pattern("platform:*"));
        assert!(platform.matches_pattern("role:operator"));
        assert!(!platform.matches_pattern("node:*"));
        assert!(Principal::is_valid_pattern("node:*"));
        assert!(Principal::is_valid_pattern("role:admin"));
        assert!(!Principal::is_valid_pattern("node:abc"));
        assert!(!Principal::is_valid_pattern("platform:acme"));

        let actor = Actor {
            uid: 1000,
            user: "alice".into(),
            groups: vec!["ops".into()],
            agent: None,
        };
        let principal = Principal::from_actor(&actor);
        assert!(principal.matches_pattern("user:alice"));
        assert!(principal.matches_pattern("uid:1000"));
        assert!(principal.matches_pattern("group:ops"));
        assert_eq!(principal.as_actor().unwrap(), actor);

        let agent_actor = Actor {
            uid: 1000,
            user: "alice".into(),
            groups: vec![],
            agent: Some("ci".into()),
        };
        let agent = Principal::from_actor(&agent_actor);
        assert!(agent.matches_pattern("agent:ci"));
        assert!(agent.matches_pattern("agent:*"));
        assert_eq!(agent.as_actor().unwrap(), agent_actor);
    }
}
