//! Remote/platform security service: signed request authorization, platform
//! policy updates, approval assertion consumption, identity changes and
//! desired-state authority/lease enforcement.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;

use nod_domain::audit::{AuditEntry, AuditOperation};
use nod_domain::authority::{
    DesiredStateIntent, DesiredStateRecord, LeaseRenewIntent, LeaseRevokeIntent,
};
use nod_domain::canonical::canonicalize_value;
use nod_domain::errors::NodError;
use nod_domain::governance::{PolicyDecision, PolicyHost, PolicySet, SignedPolicyLayer};
use nod_domain::host::NodePeer;
use nod_domain::identity::{
    IdentityState, NodeId, Nonce, RevocationList, RotationStatement, TrustAnchors,
};
use nod_domain::node_config::{AuthorityConfig, AuthorityKind, NodeConfig};
use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck};
use nod_domain::ports::approval_store::{
    ApprovalAssertionPort, ApprovalError, AssertionConsumption,
};
use nod_domain::ports::authority::AuthorityStateStorePort;
use nod_domain::ports::build::BuildProtocolHandlerPort;
use nod_domain::ports::enrollment::{EnrollmentGatePort, EnrollmentProtocolHandlerPort, GateState};
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::policy_loader::PlatformPolicyStorePort;
use nod_domain::release_authorization::{
    check_permit, classify_customer_held, AuthorizationError, AuthorizationKeyId,
    AuthorizationPolicy, InboundPath, PathDecision, VerifiedAuthorization,
};
use nod_domain::time::Timestamp;
use nod_domain::trust::{
    ApprovalAssertion, ConsumedGrantSet, Principal, PrincipalKind, ReplayGuard, RequestScope,
    SignedRequest, TrustError, VerifiedRequest, DEFAULT_REPLAY_CAPACITY,
};
use nod_protocol::messages::{
    AuditAck, AuditForward, DesiredStateUpdate, LeaseRenew, LeaseRevoke, TrustUpdate,
};
use nod_protocol::REMOTE_ENROLLMENT_FEATURE;
use sha2::{Digest, Sha256};

use crate::audit::AuditService;
use crate::governance::policy_capability_for_node;
use crate::pull::PullPermitRuntime;
use crate::release_authorization::strip_authorization;

/// Security context shared with the node protocol server.
pub struct NodeProtocolSecurity {
    /// Remote security service.
    pub service: Arc<RemoteSecurityService>,
    /// Current composed policy set.
    pub policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
    /// Daemon audit service for security events.
    pub audit: Option<Arc<AuditService>>,
    /// Offline audit forwarding service.
    pub audit_forwarder: Option<Arc<AuditForwardService>>,
    /// Optional daemon event sink for permit lifecycle events.
    pub event_sink: Option<Arc<dyn EventSink>>,
    /// Optional distributed build protocol handler (builder worker/coordinator).
    pub build_handler: Option<Arc<dyn BuildProtocolHandlerPort>>,
    /// Optional remote enrollment protocol handler.
    pub enrollment_handler: Option<Arc<dyn EnrollmentProtocolHandlerPort>>,
}

/// Peer admission decision computed at handshake verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeerAdmission {
    /// Normal full session (trust anchor or active registry device).
    Full,
    /// Customer-held delivery/scheduling peer (closed gate restricts paths).
    DeliveryPeer,
    /// One-exchange enrollment-only session.
    Limited,
    /// Refused handshake with a typed error.
    Refused(NodError),
}

impl std::fmt::Debug for NodeProtocolSecurity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeProtocolSecurity")
            .finish_non_exhaustive()
    }
}

/// Application service enforcing I6 remote identity, policy, approvals,
/// audit and authority/lease rules.
pub struct RemoteSecurityService {
    identity_store: Arc<dyn IdentityStateStorePort>,
    authority_store: Arc<dyn AuthorityStateStorePort>,
    assertion_store: Arc<dyn ApprovalAssertionPort>,
    platform_policy_store: Arc<dyn PlatformPolicyStorePort>,
    audit: Option<Arc<AuditService>>,
    node_tenant: Option<String>,
    node_trust_domain: Option<String>,
    policy_anchors: TrustAnchors,
    node_tags: Vec<String>,
    node_roles: Vec<String>,
    local_node_id: Option<NodeId>,
    authority: Option<AuthorityConfig>,
    pull_permits: Option<Arc<PullPermitRuntime>>,
    enrollment_gate: RwLock<Option<Arc<dyn EnrollmentGatePort>>>,
    replay: Mutex<ReplayGuard>,
    grants: Mutex<ConsumedGrantSet>,
}

impl std::fmt::Debug for RemoteSecurityService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteSecurityService")
            .finish_non_exhaustive()
    }
}

impl RemoteSecurityService {
    /// Builds the service over persistence ports and node configuration.
    pub fn new(
        identity_store: Arc<dyn IdentityStateStorePort>,
        authority_store: Arc<dyn AuthorityStateStorePort>,
        assertion_store: Arc<dyn ApprovalAssertionPort>,
        platform_policy_store: Arc<dyn PlatformPolicyStorePort>,
        audit: Option<Arc<AuditService>>,
        node_config: &NodeConfig,
    ) -> Result<Self, NodError> {
        let policy_anchors = if node_config.policy.trust_anchors.is_empty() {
            TrustAnchors::default()
        } else {
            TrustAnchors::parse(&node_config.policy.trust_anchors)
                .map_err(|error| NodError::config(format!("policy.trust_anchors: {error}")))?
        };
        Ok(Self {
            identity_store,
            authority_store,
            assertion_store,
            platform_policy_store,
            audit,
            node_tenant: node_config.trust.tenant.clone(),
            node_trust_domain: node_config.trust.trust_domain.clone(),
            policy_anchors,
            node_tags: node_config.tags.clone(),
            node_roles: node_config.roles.clone(),
            local_node_id: node_config.pinned_node_id()?,
            authority: node_config.authority.clone(),
            pull_permits: None,
            enrollment_gate: RwLock::new(None),
            replay: Mutex::new(ReplayGuard::new(DEFAULT_REPLAY_CAPACITY)),
            grants: Mutex::new(ConsumedGrantSet::new(DEFAULT_REPLAY_CAPACITY)),
        })
    }

    /// Binds the read-only enrollment registry gate.
    pub fn set_enrollment_gate(&self, gate: Arc<dyn EnrollmentGatePort>) {
        if let Ok(mut slot) = self.enrollment_gate.write() {
            *slot = Some(gate);
        }
    }

    /// Builder form of [`Self::set_enrollment_gate`].
    pub fn with_enrollment_gate(self, gate: Arc<dyn EnrollmentGatePort>) -> Self {
        self.set_enrollment_gate(gate);
        self
    }

    /// Binds the target pull-permit runtime used to verify and queue permits.
    pub fn with_pull_permits(mut self, runtime: Arc<PullPermitRuntime>) -> Self {
        self.pull_permits = Some(runtime);
        self
    }

    /// The bound target pull-permit runtime, when configured.
    pub fn pull_permits(&self) -> Option<Arc<PullPermitRuntime>> {
        self.pull_permits.clone()
    }

    /// Whether this node runs in customer-held deployment authorization mode.
    pub fn is_customer_held(&self) -> bool {
        self.authority
            .as_ref()
            .is_some_and(|authority| authority.kind == AuthorityKind::CustomerHeld)
    }

    fn delivery_peer_id(&self) -> Option<NodeId> {
        if !self.is_customer_held() {
            return None;
        }
        let authority = self.authority.as_ref()?;
        authority
            .coordinator_node_id
            .as_deref()
            .and_then(|value| NodeId::parse_hex(value).ok())
    }

    fn authorization_signers(&self) -> Result<Option<TrustAnchors>, NodError> {
        if !self.is_customer_held() {
            return Ok(None);
        }
        let authority = self
            .authority
            .as_ref()
            .ok_or_else(|| NodError::config("customer-held authority configuration is missing"))?;
        let keys = authority.authorization_key_ids()?;
        Ok(Some(TrustAnchors::new(keys)))
    }

    fn authorization_policy(&self, state: &IdentityState) -> Result<AuthorizationPolicy, NodError> {
        let authority = self
            .authority
            .as_ref()
            .filter(|authority| authority.kind == AuthorityKind::CustomerHeld)
            .ok_or_else(|| NodError::config("customer-held authority configuration is missing"))?;
        let (tenant, trust_domain) = self.expected_bindings(state);
        Ok(AuthorizationPolicy {
            keys: authority
                .authorization_key_ids()?
                .into_iter()
                .map(AuthorizationKeyId::new)
                .collect(),
            max_validity_days: authority.max_validity_days_effective(),
            tenant,
            trust_domain,
        })
    }

    /// Builds the protocol security context with a shared policy slot.
    pub fn protocol_context(
        service: Arc<Self>,
        policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
        audit: Option<Arc<AuditService>>,
        audit_forwarder: Option<Arc<AuditForwardService>>,
    ) -> Arc<NodeProtocolSecurity> {
        Self::protocol_context_with_events(service, policy_slot, audit, audit_forwarder, None)
    }

    /// Builds the protocol security context including an optional event sink.
    pub fn protocol_context_with_events(
        service: Arc<Self>,
        policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
        audit: Option<Arc<AuditService>>,
        audit_forwarder: Option<Arc<AuditForwardService>>,
        event_sink: Option<Arc<dyn EventSink>>,
    ) -> Arc<NodeProtocolSecurity> {
        Self::protocol_context_with_build_handler(
            service,
            policy_slot,
            audit,
            audit_forwarder,
            event_sink,
            None,
        )
    }

    /// Builds the protocol security context including the distributed build
    /// protocol handler.
    pub fn protocol_context_with_build_handler(
        service: Arc<Self>,
        policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
        audit: Option<Arc<AuditService>>,
        audit_forwarder: Option<Arc<AuditForwardService>>,
        event_sink: Option<Arc<dyn EventSink>>,
        build_handler: Option<Arc<dyn BuildProtocolHandlerPort>>,
    ) -> Arc<NodeProtocolSecurity> {
        Self::protocol_context_with_handlers(
            service,
            policy_slot,
            audit,
            audit_forwarder,
            event_sink,
            build_handler,
            None,
        )
    }

    /// Builds the protocol security context including optional distributed
    /// build and remote enrollment protocol handlers.
    #[allow(clippy::too_many_arguments)]
    pub fn protocol_context_with_handlers(
        service: Arc<Self>,
        policy_slot: Arc<RwLock<Option<Arc<PolicySet>>>>,
        audit: Option<Arc<AuditService>>,
        audit_forwarder: Option<Arc<AuditForwardService>>,
        event_sink: Option<Arc<dyn EventSink>>,
        build_handler: Option<Arc<dyn BuildProtocolHandlerPort>>,
        enrollment_handler: Option<Arc<dyn EnrollmentProtocolHandlerPort>>,
    ) -> Arc<NodeProtocolSecurity> {
        Arc::new(NodeProtocolSecurity {
            service,
            policy_slot,
            audit,
            audit_forwarder,
            event_sink,
            build_handler,
            enrollment_handler,
        })
    }

    fn expected_bindings(&self, state: &IdentityState) -> (Option<String>, Option<String>) {
        (
            state
                .trust
                .tenant
                .clone()
                .or_else(|| self.node_tenant.clone()),
            state
                .trust
                .trust_domain
                .clone()
                .or_else(|| self.node_trust_domain.clone()),
        )
    }

    fn check_control_nonce(
        &self,
        nonce: Nonce,
        deadline: Timestamp,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.replay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .check_and_record(nonce, deadline, now)
            .map_err(|error| match error {
                TrustError::Replay => NodError::policy(
                    "policy.replay",
                    "control message nonce replay detected",
                    false,
                ),
                other => NodError::from(other),
            })
    }

    fn check_binding(
        &self,
        state: &IdentityState,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
    ) -> Result<(), NodError> {
        let (expected_tenant, expected_domain) = self.expected_bindings(state);
        if let Some(expected) = expected_tenant {
            if tenant != Some(expected.as_str()) {
                return Err(NodError::from(TrustError::WrongTenant));
            }
        } else if tenant.is_some() {
            return Err(NodError::from(TrustError::WrongTenant));
        }
        if let Some(expected) = expected_domain {
            if trust_domain != Some(expected.as_str()) {
                return Err(NodError::from(TrustError::WrongTrustDomain));
            }
        } else if trust_domain.is_some() {
            return Err(NodError::from(TrustError::WrongTrustDomain));
        }
        Ok(())
    }

    fn gate_state(&self, node_id: &NodeId) -> Option<GateState> {
        let gate = self
            .enrollment_gate
            .read()
            .ok()
            .and_then(|slot| slot.clone());
        gate.map(|gate| gate.admission(node_id))
    }

    fn check_signer_lifecycle(
        &self,
        state: &IdentityState,
        node_id: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        if state.trust.is_revoked(&node_id, now) {
            return Err(NodError::auth("signer key is revoked"));
        }
        if let Some(record) = state.enrollment.node(&node_id) {
            if record.status != nod_domain::identity::EnrollmentStatus::Active {
                return Err(NodError::auth("signer enrollment is not active"));
            }
        }
        match self.gate_state(&node_id) {
            Some(GateState::Active) => return Ok(()),
            Some(GateState::Revoked) => {
                return Err(NodError::enrollment(
                    nod_domain::enrollment::EnrollmentError::KeyRevoked,
                ))
            }
            _ => {}
        }
        if self.is_customer_held()
            && (self.delivery_peer_id() == Some(node_id) || state.trust.accepts_node(&node_id, now))
        {
            // The delivery peer is accepted only through the closed gate and
            // is never a trust anchor; skip the anchor requirement here.
            return Ok(());
        }
        if !state.trust.accepts_node(&node_id, now) {
            return Err(NodError::auth(
                "signer is not a configured trust anchor or accepted node",
            ));
        }
        Ok(())
    }

    /// Verifies the handshake peer and returns its session admission decision.
    pub fn verify_peer_handshake_admission(
        &self,
        node_id: NodeId,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
        features: &[String],
        now: Timestamp,
    ) -> Result<PeerAdmission, NodError> {
        let state = self.identity_store.load()?;
        self.check_binding(&state, tenant, trust_domain)?;
        if state.trust.is_revoked(&node_id, now) {
            return Err(NodError::auth("signer key is revoked"));
        }
        if let Some(record) = state.enrollment.node(&node_id) {
            if record.status != nod_domain::identity::EnrollmentStatus::Active {
                return Err(NodError::auth("signer enrollment is not active"));
            }
        }
        let feature = features
            .iter()
            .any(|value| value == REMOTE_ENROLLMENT_FEATURE);
        let gate_state = self.gate_state(&node_id);
        let customer_held = self.is_customer_held();
        if customer_held && self.delivery_peer_id() == Some(node_id) {
            match gate_state {
                Some(GateState::Revoked) => {
                    return Ok(PeerAdmission::Refused(NodError::enrollment(
                        nod_domain::enrollment::EnrollmentError::KeyRevoked,
                    )))
                }
                Some(GateState::Pending) | Some(GateState::Rejected) | Some(GateState::Expired) => {
                    return Ok(PeerAdmission::Refused(NodError::auth(
                        "enrollment sessions are not accepted in customer-held mode",
                    )))
                }
                _ => return Ok(PeerAdmission::DeliveryPeer),
            }
        }
        match gate_state {
            Some(GateState::Active) => return Ok(PeerAdmission::Full),
            Some(GateState::Revoked) => {
                return Ok(PeerAdmission::Refused(NodError::enrollment(
                    nod_domain::enrollment::EnrollmentError::KeyRevoked,
                )))
            }
            Some(GateState::Pending) | Some(GateState::Rejected) | Some(GateState::Expired) => {
                if feature && !customer_held {
                    return Ok(PeerAdmission::Limited);
                }
                return Ok(PeerAdmission::Refused(NodError::auth(
                    "signer enrollment is not active",
                )));
            }
            Some(GateState::Unknown) | None => {}
        }
        if state.trust.accepts_node(&node_id, now) {
            return Ok(PeerAdmission::Full);
        }
        if gate_state == Some(GateState::Unknown) && feature {
            if customer_held {
                return Ok(PeerAdmission::Refused(NodError::auth(
                    "enrollment sessions are not accepted in customer-held mode",
                )));
            }
            return Ok(PeerAdmission::Limited);
        }
        Ok(PeerAdmission::Refused(NodError::auth(
            "signer is not a configured trust anchor or accepted node",
        )))
    }

    /// Verifies the handshake peer against the node trust/enrollment state.
    pub fn verify_peer_handshake(
        &self,
        node_id: NodeId,
        tenant: Option<&str>,
        trust_domain: Option<&str>,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let state = self.identity_store.load()?;
        self.check_binding(&state, tenant, trust_domain)?;
        self.check_signer_lifecycle(&state, node_id, now)
    }

    fn policy_host(&self, target: &str) -> Vec<PolicyHost> {
        vec![PolicyHost {
            name: target.to_string(),
            tags: self.node_tags.clone(),
            roles: self.node_roles.clone(),
        }]
    }

    fn evaluate_remote_policy(
        &self,
        policy: Option<&PolicySet>,
        principal: &Principal,
        request: &SignedRequest,
        now: Timestamp,
    ) -> Result<(bool, nod_domain::governance::PolicyConstraints), NodError> {
        let Some(policy) = policy else {
            return Err(NodError::policy(
                "policy.denied",
                "remote access requires an explicit policy grant",
                false,
            ));
        };
        let hosts = self.policy_host(&request.target);
        let raw = request.capability.as_str();
        let mapped = policy_capability_for_node(raw);
        let candidates: Vec<&str> = if mapped == raw {
            vec![raw]
        } else {
            vec![raw, mapped]
        };
        match policy.evaluate_peer_candidates(principal, &candidates, &hosts, now) {
            PolicyDecision::Allow { constraints } => Ok((false, constraints)),
            PolicyDecision::RequireApproval { constraints } => Ok((true, constraints)),
            PolicyDecision::Deny {
                code,
                reason,
                retry_at,
            } => {
                let retryable = code == "policy.window_closed";
                Err(NodError::Policy {
                    code,
                    detail: reason,
                    retryable,
                    reason: None,
                    next_open: retry_at,
                })
            }
        }
    }

    fn validate_assertion(
        &self,
        policy: Option<&PolicySet>,
        principal: &Principal,
        assertion: &ApprovalAssertion,
    ) -> Result<(), NodError> {
        if assertion.approver.kind == PrincipalKind::LocalAgent {
            return Err(NodError::policy_with_reason(
                "policy.approval_invalid",
                "agent principal cannot approve capabilities",
                "agent_not_allowed",
            ));
        }
        if let Some(policy) = policy {
            if !policy.principal_is_approver(&assertion.approver) {
                return Err(approval_error(ApprovalError::NotApprover(
                    assertion.approver.display_id(),
                )));
            }
        } else {
            return Err(approval_error(ApprovalError::PolicyRequired));
        }
        if assertion.approver.display_id() == principal.display_id() {
            return Err(approval_error(ApprovalError::SelfApproval(
                assertion.approver.display_id(),
            )));
        }
        if let Some(requester) = &assertion.requester {
            if requester.display_id() != principal.display_id() {
                return Err(NodError::policy_with_reason(
                    "policy.approval_invalid",
                    format!(
                        "approval requester '{}' does not match the acting principal '{}'",
                        requester.display_id(),
                        principal.display_id()
                    ),
                    "requester_mismatch",
                ));
            }
        }
        Ok(())
    }

    async fn consume_assertion(
        &self,
        principal: &Principal,
        assertion: &ApprovalAssertion,
        now: Timestamp,
    ) -> Result<(), NodError> {
        self.assertion_store
            .consume_assertion(AssertionConsumption {
                approval_id: assertion.approval_id.clone(),
                capability: assertion.capability.to_string(),
                plan_hash: Some(assertion.plan_hash.clone()),
                expires_at: assertion.expires_at,
                consumed_at: now,
            })
            .await
            .map_err(approval_error)?;
        self.audit_event(
            AuditOperation::approval(),
            Some(principal),
            format!(
                "platform approval consumed id={} capability={} approver={}",
                assertion.approval_id,
                assertion.capability,
                assertion.approver.display_id()
            ),
        )
        .await?;
        Ok(())
    }

    /// Verifies and authorizes one signed remote request.
    pub async fn authorize_signed_request(
        &self,
        request: &SignedRequest,
        policy: Option<&PolicySet>,
        peer: Option<NodeId>,
        now: Timestamp,
    ) -> Result<VerifiedRequest, NodError> {
        self.authorize_signed_request_inner(request, policy, peer, now, true)
            .await
    }

    /// Verifies and authorizes a request whose outer message signature was
    /// already checked (for example an OperationRequest signed over wire
    /// fields rather than the domain SignedRequest shape).
    pub async fn authorize_signed_request_claims(
        &self,
        request: &SignedRequest,
        policy: Option<&PolicySet>,
        peer: Option<NodeId>,
        now: Timestamp,
    ) -> Result<VerifiedRequest, NodError> {
        self.authorize_signed_request_inner(request, policy, peer, now, false)
            .await
    }

    async fn authorize_signed_request_inner(
        &self,
        request: &SignedRequest,
        policy: Option<&PolicySet>,
        peer: Option<NodeId>,
        now: Timestamp,
        verify_outer_signature: bool,
    ) -> Result<VerifiedRequest, NodError> {
        let state = self.identity_store.load()?;
        let anchors = if self.is_customer_held() {
            let capability = request.capability.as_str().to_string();
            if classify_customer_held(InboundPath::Operation(capability.clone()))
                != PathDecision::ReadOnlyOperation
            {
                return Err(NodError::authorization(
                    AuthorizationError::RemotePathClosed(format!(
                        "operation capability `{capability}` is closed in customer-held mode"
                    )),
                ));
            }
            let mut ids: Vec<NodeId> = state.trust.trust_anchors()?.iter().copied().collect();
            if let Some(delivery) = self.delivery_peer_id() {
                if !ids.contains(&delivery) {
                    ids.push(delivery);
                }
            }
            TrustAnchors::new(ids)
        } else {
            state.trust.trust_anchors()?
        };
        let (expected_tenant, expected_domain) = self.expected_bindings(&state);
        self.check_binding(
            &state,
            request.tenant.as_deref(),
            request.trust_domain.as_deref(),
        )?;
        if let Some(peer) = peer {
            if request.signer != peer {
                return Err(NodError::unauthorized(
                    "signed request signer does not match the authenticated peer",
                ));
            }
        }
        self.check_signer_lifecycle(&state, request.signer, now)?;
        if let Some(grant) = &request.delegation_grant {
            self.check_signer_lifecycle(&state, grant.issuer_node_id, now)?;
        }
        if let Some(assertion) = &request.approval_assertion {
            self.check_signer_lifecycle(&state, assertion.signer, now)?;
        }
        for principal in &request.actor_chain {
            if let Some(node_id) = principal.node_id {
                self.check_signer_lifecycle(&state, node_id, now)?;
            }
        }
        let scope = RequestScope {
            capability: Some(request.capability.clone()),
            target: Some(request.target.clone()),
            operation: None,
            plan_hash: request.plan_hash.clone(),
            tenant: expected_tenant.clone(),
            trust_domain: expected_domain.clone(),
            authority_epoch: request.authority_epoch,
        };
        if let Some(assertion) = &request.approval_assertion {
            assertion
                .verify(&anchors, &scope, now)
                .map_err(approval_assertion_error)?;
        }
        let verified = if verify_outer_signature {
            request.verify(&anchors, &scope, now)?
        } else {
            request.verify_claims(&anchors, &scope, now)?
        };
        let acting = request
            .actor_chain
            .last()
            .ok_or_else(|| NodError::config("signed request actor chain must not be empty"))?;
        let (requires_approval, constraints) =
            self.evaluate_remote_policy(policy, acting, request, now)?;
        if constraints.plan_required && request.plan_hash.is_none() {
            return Err(NodError::policy(
                "plan.required",
                format!("policy requires a plan hash for '{}'", request.capability),
                false,
            ));
        }
        if let Some(assertion) = &request.approval_assertion {
            if request.plan_hash.is_none() && constraints.plan_required {
                return Err(NodError::policy(
                    "plan.required",
                    "approval assertion requires a plan hash",
                    false,
                ));
            }
            self.validate_assertion(policy, acting, assertion)?;
        } else if requires_approval {
            return Err(NodError::policy(
                "policy.approval_required",
                "remote operation requires an approval assertion",
                false,
            ));
        }
        if let Some(epoch) = request.authority_epoch {
            let authority = self.authority_store.load()?;
            authority.validate_epoch(epoch)?;
        }
        self.replay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .check_and_record(request.nonce, request.deadline, now)
            .map_err(|error| match error {
                TrustError::Replay => {
                    NodError::policy("policy.replay", "request nonce replay detected", false)
                }
                other => NodError::from(other),
            })?;
        if verified.single_use_grant {
            if let Some(grant) = &request.delegation_grant {
                self.grants
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .consume(&grant.grant_id, grant.expires_at, now)
                    .map_err(|error| match error {
                        TrustError::DuplicateGrant => NodError::policy(
                            "policy.replay",
                            "delegation grant was already used",
                            false,
                        ),
                        other => NodError::from(other),
                    })?;
            }
        }
        if let Some(assertion) = &request.approval_assertion {
            self.consume_assertion(acting, assertion, now).await?;
        }
        Ok(verified)
    }

    /// Verifies and queues one signed target-side pull permit.
    ///
    /// Signature, tenant/trust-domain binding, authority signer, target
    /// binding, expiry, nonce replay, duplicate permit id and epoch/sequence
    /// monotonicity are enforced before the permit is persisted in the private
    /// queue. The acknowledgement confirms queueing, not execution.
    pub async fn accept_gitops_permit(
        &self,
        permit: &GitOpsPermit,
        peer: Option<NodeId>,
        now: Timestamp,
    ) -> Result<GitOpsPermitAck, NodError> {
        let runtime = self.pull_permits.clone().ok_or_else(|| {
            NodError::gitops(
                "gitops.pull_not_configured",
                "target pull permit executor is not configured on this node",
            )
        })?;
        if self.is_customer_held() {
            return self
                .accept_customer_held_gitops_permit(runtime, permit, peer, now)
                .await;
        }
        if !runtime.action_allowed(permit.action) {
            return Err(NodError::gitops(
                "gitops.permit_action_not_allowed",
                format!(
                    "action `{}` is not enabled in local gitops.pull.actions",
                    permit.action.as_str()
                ),
            ));
        }
        permit.verify(now)?;
        let state = self.identity_store.load()?;
        self.check_binding(
            &state,
            permit.tenant.as_deref(),
            permit.trust_domain.as_deref(),
        )
        .map_err(|error| {
            NodError::gitops(
                "gitops.permit_binding",
                format!("permit tenant/trust-domain binding failed: {error}"),
            )
        })?;
        if let Some(peer) = peer {
            if permit.signer != peer {
                return Err(NodError::gitops(
                    "gitops.permit_signer",
                    "permit signer does not match the authenticated peer",
                ));
            }
        }
        self.check_authority_signer(&state, permit.signer, now)
            .map_err(|error| {
                NodError::gitops(
                    "gitops.permit_signer",
                    format!("permit signer is not authorized: {error}"),
                )
            })?;
        if permit.target_host != runtime.target_host() {
            return Err(NodError::gitops(
                "gitops.permit_target_mismatch",
                format!(
                    "permit targets host `{}`, this node is `{}`",
                    permit.target_host,
                    runtime.target_host()
                ),
            ));
        }
        let _guard = runtime.lock().await;
        let mut permit_state = runtime.load_for_target().await?;
        permit_state.check_acceptance(permit)?;
        self.check_control_nonce(permit.nonce, permit.expires_at, now)?;
        permit_state.accept(permit.clone(), now);
        runtime.store().save(&permit_state).await?;
        runtime.notify();
        let signer = Principal::node(permit.signer, permit.tenant.clone());
        self.audit_event(
            AuditOperation::pull(),
            Some(&signer),
            format!(
                "pull permit accepted id={} target={} action={} sequence={} epoch={} plan_hash={}",
                permit.permit_id,
                permit.target_host,
                permit.action.as_str(),
                permit.sequence,
                permit.authority_epoch,
                permit.plan_hash
            ),
        )
        .await?;
        Ok(GitOpsPermitAck::accepted(permit))
    }

    async fn accept_customer_held_gitops_permit(
        &self,
        runtime: Arc<PullPermitRuntime>,
        permit: &GitOpsPermit,
        peer: Option<NodeId>,
        now: Timestamp,
    ) -> Result<GitOpsPermitAck, NodError> {
        match self
            .accept_customer_held_inner(runtime, permit, peer, now)
            .await
        {
            Ok((verified, authorization_id, revision)) => {
                let signer = Principal::node(permit.signer, permit.tenant.clone());
                self.audit_event(
                    AuditOperation::authorization(),
                    Some(&signer),
                    format!(
                        "release authorization accepted id={} digest={} release={} signer={} revision={} permit={} target={}",
                        authorization_id,
                        verified.digest,
                        verified.release,
                        verified.signer.to_hex(),
                        revision,
                        permit.permit_id,
                        permit.target_host
                    ),
                )
                .await?;
                self.audit_event(
                    AuditOperation::pull(),
                    Some(&signer),
                    format!(
                        "pull permit accepted id={} target={} action={} sequence={} epoch={} plan_hash={} release={}",
                        permit.permit_id,
                        permit.target_host,
                        permit.action.as_str(),
                        permit.sequence,
                        permit.authority_epoch,
                        permit.plan_hash,
                        verified.release
                    ),
                )
                .await?;
                Ok(GitOpsPermitAck::accepted(permit))
            }
            Err(error) => {
                let code = match &error {
                    NodError::Authorization { code, .. } => code.clone(),
                    NodError::GitOps { code, .. } => code.clone(),
                    NodError::Capability { code, .. } => code.clone(),
                    _ => "authorization.invalid".into(),
                };
                let detail = format!(
                    "release authorization rejected permit={} target={} code={} detail={}",
                    permit.permit_id, permit.target_host, code, error
                );
                let _ = self
                    .audit_event(AuditOperation::authorization(), None, detail)
                    .await;
                Err(error)
            }
        }
    }

    async fn accept_customer_held_inner(
        &self,
        runtime: Arc<PullPermitRuntime>,
        permit: &GitOpsPermit,
        peer: Option<NodeId>,
        now: Timestamp,
    ) -> Result<(VerifiedAuthorization, String, String), NodError> {
        if permit.action == nod_domain::node_config::GitOpsPullAction::Rollback {
            return Err(NodError::authorization(AuthorizationError::RollbackRefused));
        }
        let authorization = permit
            .release_authorization
            .as_ref()
            .ok_or_else(|| NodError::authorization(AuthorizationError::Missing))?;
        permit.verify(now)?;
        if !runtime.action_allowed(permit.action) {
            return Err(NodError::gitops(
                "gitops.permit_action_not_allowed",
                format!(
                    "action `{}` is not enabled in local gitops.pull.actions",
                    permit.action.as_str()
                ),
            ));
        }
        let state = self.identity_store.load()?;
        let policy = self.authorization_policy(&state)?;
        let verified = check_permit(permit, runtime.target_host(), authorization, &policy, now)
            .map_err(NodError::authorization)?;
        self.check_binding(
            &state,
            permit.tenant.as_deref(),
            permit.trust_domain.as_deref(),
        )
        .map_err(|error| {
            NodError::gitops(
                "gitops.permit_binding",
                format!("permit tenant/trust-domain binding failed: {error}"),
            )
        })?;
        if let Some(peer) = peer {
            if permit.signer != peer {
                return Err(NodError::gitops(
                    "gitops.permit_signer",
                    "permit signer does not match the authenticated peer",
                ));
            }
        }
        self.check_authority_signer(&state, permit.signer, now)
            .map_err(|error| {
                NodError::gitops(
                    "gitops.permit_signer",
                    format!("permit signer is not authorized: {error}"),
                )
            })?;
        if permit.target_host != runtime.target_host() {
            return Err(NodError::gitops(
                "gitops.permit_target_mismatch",
                format!(
                    "permit targets host `{}`, this node is `{}`",
                    permit.target_host,
                    runtime.target_host()
                ),
            ));
        }
        let binding = authorization
            .binding_for(runtime.target_host())
            .map_err(NodError::authorization)?;
        let _guard = runtime.lock().await;
        let mut permit_state = runtime.load_for_target().await?;
        permit_state.check_acceptance(permit)?;
        self.check_control_nonce(permit.nonce, permit.expires_at, now)?;
        let service = runtime.release_authorization().ok_or_else(|| {
            NodError::authorization(AuthorizationError::StateInvalid(
                "release authorization service is not bound".into(),
            ))
        })?;
        let mut authorization_state = service.load_state().await?;
        authorization_state
            .check_order(verified.release, &binding)
            .map_err(NodError::authorization)?;
        authorization_state.record_acceptance(authorization, &verified, binding, now);
        authorization_state
            .queue_authorization(&permit.permit_id, authorization, now)
            .map_err(NodError::authorization)?;
        // Persistence order: authorization state (release floor + queued
        // authorization) first, then the strip-signed permit queue.
        service.save_state(&authorization_state).await?;
        permit_state.accept(strip_authorization(permit), now);
        runtime.store().save(&permit_state).await?;
        runtime.notify();
        Ok((
            verified,
            authorization.authorization_id.clone(),
            authorization.revision.clone(),
        ))
    }

    /// Applies a signed platform policy update after verifying anchor,
    /// tenant/domain, expiry and monotonic version.
    pub async fn apply_policy_update(
        &self,
        layer: &SignedPolicyLayer,
        now: Timestamp,
    ) -> Result<SignedPolicyLayer, NodError> {
        let state = self.identity_store.load()?;
        let anchors = self.policy_verification_anchors(&state)?;
        if self.is_customer_held() && !anchors.contains(&layer.signer) {
            return Err(NodError::authorization(
                AuthorizationError::SignerUnauthorized,
            ));
        }
        let (tenant, trust_domain) = self.expected_bindings(&state);
        layer
            .verify(&anchors, tenant.as_deref(), trust_domain.as_deref(), now)
            .map_err(|error| {
                if self.is_customer_held() && matches!(error, TrustError::UnknownAnchor) {
                    NodError::authorization(AuthorizationError::SignerUnauthorized)
                } else {
                    error.into()
                }
            })?;
        if let Some(existing) = self.platform_policy_store.load()? {
            if layer.version <= existing.version {
                return Err(NodError::policy(
                    "policy.stale_version",
                    format!(
                        "platform policy version {} is not newer than accepted version {}",
                        layer.version, existing.version
                    ),
                    false,
                ));
            }
        }
        self.check_control_nonce(layer.nonce, layer.expires_at, now)?;
        self.platform_policy_store.save(layer)?;
        let signer = Principal::node(layer.signer, tenant.clone());
        self.audit_event(
            AuditOperation::policy(),
            Some(&signer),
            format!(
                "platform policy updated version={} digest={}",
                layer.version,
                layer.policy_digest()
            ),
        )
        .await?;
        Ok(layer.clone())
    }

    /// Loads and verifies the stored platform policy layer; stale/expired/
    /// invalid stored state fails closed.
    pub fn load_platform_layer(
        &self,
        now: Timestamp,
    ) -> Result<Option<SignedPolicyLayer>, NodError> {
        let Some(layer) = self.platform_policy_store.load()? else {
            return Ok(None);
        };
        let state = self.identity_store.load()?;
        let anchors = self.policy_verification_anchors(&state)?;
        if self.is_customer_held() && !anchors.contains(&layer.signer) {
            return Err(NodError::authorization(
                AuthorizationError::SignerUnauthorized,
            ));
        }
        let (tenant, trust_domain) = self.expected_bindings(&state);
        layer
            .verify(&anchors, tenant.as_deref(), trust_domain.as_deref(), now)
            .map_err(|error| {
                if self.is_customer_held() && matches!(error, TrustError::UnknownAnchor) {
                    NodError::authorization(AuthorizationError::SignerUnauthorized)
                } else {
                    error.into()
                }
            })?;
        Ok(Some(layer))
    }

    fn policy_verification_anchors(&self, state: &IdentityState) -> Result<TrustAnchors, NodError> {
        if let Some(keys) = self.authorization_signers()? {
            return Ok(keys);
        }
        if self.policy_anchors.is_empty() {
            Ok(state.trust.trust_anchors()?)
        } else {
            Ok(self.policy_anchors.clone())
        }
    }

    /// Applies a signed trust-anchor update after verifying the current
    /// anchor signature, tenant/domain binding, version and nonce.
    pub async fn apply_trust_update(
        &self,
        update: &TrustUpdate,
        now: Timestamp,
    ) -> Result<(), NodError> {
        update
            .verify(now)
            .map_err(|error| NodError::auth(error.to_string()))?;
        let mut state = self.identity_store.load()?;
        let customer_held = self.is_customer_held();
        let authorization_keys = self.authorization_signers()?;
        let anchors = state.trust.trust_anchors()?;
        if customer_held {
            let keys = authorization_keys
                .as_ref()
                .ok_or_else(|| NodError::config("customer-held authorization keys are missing"))?;
            if !keys.contains(&update.signer) {
                return Err(NodError::authorization(
                    AuthorizationError::SignerUnauthorized,
                ));
            }
        } else if !anchors.contains(&update.signer) {
            return Err(NodError::unauthorized(
                "trust update signer is not a current trust anchor",
            ));
        }
        self.check_binding(
            &state,
            update.tenant.as_deref(),
            update.trust_domain.as_deref(),
        )?;
        self.check_control_nonce(update.nonce, update.expires_at, now)?;
        let next_anchors = TrustAnchors::new(update.trust_anchors.iter().copied());
        if customer_held {
            let keys = authorization_keys.as_ref().expect("checked above");
            let overlaps_authorization_key =
                update.trust_anchors.iter().any(|id| keys.contains(id));
            let overlaps_coordinator = self
                .delivery_peer_id()
                .is_some_and(|id| next_anchors.contains(&id));
            let overlaps_local = self
                .local_node_id
                .is_some_and(|id| next_anchors.contains(&id));
            if overlaps_authorization_key || overlaps_coordinator || overlaps_local {
                return Err(NodError::authorization(AuthorizationError::Invalid(
                    "customer-held trust update anchors must not include the coordinator, authorization keys or local node id".into(),
                )));
            }
        }
        state.trust.apply_trust_update(
            update.version,
            &next_anchors,
            update.revocation_list_version,
            now,
        )?;
        self.identity_store.save(&state)?;
        let signer = Principal::node(update.signer, state.trust.tenant.clone());
        self.audit_event(
            AuditOperation::identity(),
            Some(&signer),
            format!(
                "trust anchors updated version={} anchors={}",
                update.version,
                update.trust_anchors.len()
            ),
        )
        .await?;
        Ok(())
    }

    /// Applies a dual-signed key rotation to local identity state.
    pub async fn apply_rotation(
        &self,
        statement: &RotationStatement,
        now: Timestamp,
    ) -> Result<(), NodError> {
        statement.verify(now).map_err(NodError::from)?;
        self.check_control_nonce(statement.nonce, statement.expires_at, now)?;
        let mut state = self.identity_store.load()?;
        state.trust.apply_rotation(statement, now)?;
        self.identity_store.save(&state)?;
        let signer = Principal::node(statement.new_node_id, state.trust.tenant.clone());
        self.audit_event(
            AuditOperation::identity(),
            Some(&signer),
            format!(
                "key rotation applied hostname={} old={} new={} sequence={}",
                statement.hostname,
                statement.old_node_id,
                statement.new_node_id,
                statement.sequence
            ),
        )
        .await?;
        Ok(())
    }

    /// Applies a signed revocation list to local identity state.
    pub async fn apply_revocation_list(
        &self,
        list: &RevocationList,
        now: Timestamp,
    ) -> Result<(), NodError> {
        let mut state = self.identity_store.load()?;
        if let Some(keys) = self.authorization_signers()? {
            if !keys.contains(&list.issuer) {
                return Err(NodError::authorization(
                    AuthorizationError::SignerUnauthorized,
                ));
            }
            state
                .trust
                .apply_revocation_list_with_issuers(list, &keys, now)?;
        } else {
            state.trust.apply_revocation_list(list, now)?;
        }
        self.identity_store.save(&state)?;
        let signer = Principal::node(list.issuer, state.trust.tenant.clone());
        self.audit_event(
            AuditOperation::identity(),
            Some(&signer),
            format!(
                "revocation list applied version={} entries={}",
                list.version,
                list.entries.len()
            ),
        )
        .await?;
        Ok(())
    }

    fn check_authority_signer(
        &self,
        state: &IdentityState,
        signer: NodeId,
        now: Timestamp,
    ) -> Result<(), NodError> {
        if self.is_customer_held() {
            if state.trust.is_revoked(&signer, now) {
                return Err(NodError::auth("signer key is revoked"));
            }
            let expected = self
                .delivery_peer_id()
                .ok_or_else(|| NodError::config("authority coordinator node id missing"))?;
            if signer != expected {
                return Err(NodError::authorization(
                    AuthorizationError::SignerUnauthorized,
                ));
            }
            return Ok(());
        }
        self.check_signer_lifecycle(state, signer, now)?;
        let anchors = state.trust.trust_anchors()?;
        if let Some(authority) = &self.authority {
            match authority.kind {
                AuthorityKind::Coordinator => {
                    let expected = authority
                        .coordinator_node_id
                        .as_deref()
                        .ok_or_else(|| NodError::config("authority coordinator node id missing"))?;
                    let expected = NodeId::parse_hex(expected)
                        .map_err(|error| NodError::config(error.to_string()))?;
                    if signer != expected {
                        return Err(NodError::unauthorized(
                            "desired-state update signer is not the configured coordinator",
                        ));
                    }
                }
                AuthorityKind::Platform => {
                    if !anchors.contains(&signer) {
                        return Err(NodError::unauthorized(
                            "platform authority signer is not a trust anchor",
                        ));
                    }
                    if let Some(tenant) = &authority.tenant {
                        let (expected_tenant, _) = self.expected_bindings(state);
                        if expected_tenant.as_deref() != Some(tenant.as_str()) {
                            return Err(NodError::from(TrustError::WrongTenant));
                        }
                    }
                }
                AuthorityKind::LocalGitops => {
                    if !anchors.contains(&signer) {
                        return Err(NodError::unauthorized(
                            "local gitops signer is not a trust anchor",
                        ));
                    }
                }
                AuthorityKind::CustomerHeld => {
                    let expected = authority
                        .coordinator_node_id
                        .as_deref()
                        .ok_or_else(|| NodError::config("authority coordinator node id missing"))?;
                    let expected = NodeId::parse_hex(expected)
                        .map_err(|error| NodError::config(error.to_string()))?;
                    if signer != expected {
                        return Err(NodError::authorization(
                            nod_domain::release_authorization::AuthorizationError::SignerUnauthorized,
                        ));
                    }
                }
            }
        } else if !anchors.contains(&signer) {
            return Err(NodError::unauthorized(
                "desired-state update signer is not a trust anchor",
            ));
        }
        Ok(())
    }

    /// Applies a signed desired-state update.
    pub async fn apply_desired_state(
        &self,
        update: &DesiredStateUpdate,
        now: Timestamp,
    ) -> Result<DesiredStateRecord, NodError> {
        update
            .verify(now)
            .map_err(|error| NodError::auth(error.to_string()))?;
        self.check_control_nonce(update.nonce, update.expires_at, now)?;
        let state = self.identity_store.load()?;
        self.check_binding(
            &state,
            update.tenant.as_deref(),
            update.trust_domain.as_deref(),
        )?;
        self.check_authority_signer(&state, update.signer, now)?;
        let bytes = canonicalize_value(&update.desired_state)
            .map_err(|error| NodError::config(error.to_string()))?;
        let digest = sha256_hex(&bytes);
        let mut authority = self.authority_store.load()?;
        if authority.tenant.is_none() && authority.trust_domain.is_none() {
            let (tenant, domain) = self.expected_bindings(&state);
            authority.tenant = tenant;
            authority.trust_domain = domain;
        }
        let record = authority.apply_desired_state(
            DesiredStateIntent {
                version: update.version,
                authority_epoch: update.authority_epoch,
                tenant: update.tenant.clone(),
                trust_domain: update.trust_domain.clone(),
                revision: update.revision.clone(),
                digest: digest.clone(),
                signer: update.signer,
            },
            now,
        )?;
        self.authority_store.save(&authority)?;
        let signer = Principal::node(update.signer, update.tenant.clone());
        self.audit_event(
            AuditOperation::authority(),
            Some(&signer),
            format!(
                "desired state applied version={} epoch={} revision={} digest={}",
                update.version, update.authority_epoch, update.revision, digest
            ),
        )
        .await?;
        Ok(record)
    }

    /// Applies a signed lease renewal/acquire.
    pub async fn renew_lease(&self, renew: &LeaseRenew, now: Timestamp) -> Result<(), NodError> {
        renew
            .verify(now)
            .map_err(|error| NodError::auth(error.to_string()))?;
        self.check_control_nonce(renew.nonce, renew.expires_at, now)?;
        let state = self.identity_store.load()?;
        self.check_authority_signer(&state, renew.signer, now)?;
        let mut authority = self.authority_store.load()?;
        if authority.tenant.is_none() && authority.trust_domain.is_none() {
            let (tenant, domain) = self.expected_bindings(&state);
            authority.tenant = tenant;
            authority.trust_domain = domain;
        }
        authority.apply_lease_renew(
            LeaseRenewIntent {
                lease_id: renew.lease_id.clone(),
                authority_epoch: renew.authority_epoch,
                holder: renew.holder,
                issued_at: renew.issued_at,
                expires_at: renew.expires_at,
                signer: renew.signer,
            },
            now,
        )?;
        self.authority_store.save(&authority)?;
        let signer = Principal::node(renew.signer, authority.tenant.clone());
        self.audit_event(
            AuditOperation::authority(),
            Some(&signer),
            format!(
                "lease renewed id={} holder={} epoch={} expires_at={}",
                renew.lease_id, renew.holder, renew.authority_epoch, renew.expires_at
            ),
        )
        .await?;
        Ok(())
    }

    /// Applies a signed lease revocation.
    pub async fn revoke_lease(&self, revoke: &LeaseRevoke, now: Timestamp) -> Result<(), NodError> {
        revoke
            .verify(now)
            .map_err(|error| NodError::auth(error.to_string()))?;
        self.check_control_nonce(revoke.nonce, revoke.expires_at, now)?;
        let state = self.identity_store.load()?;
        self.check_authority_signer(&state, revoke.signer, now)?;
        let mut authority = self.authority_store.load()?;
        authority.apply_lease_revoke(
            LeaseRevokeIntent {
                lease_id: revoke.lease_id.clone(),
                authority_epoch: revoke.authority_epoch,
                reason: revoke.reason.clone(),
                signer: revoke.signer,
            },
            now,
        )?;
        self.authority_store.save(&authority)?;
        let signer = Principal::node(revoke.signer, authority.tenant.clone());
        self.audit_event(
            AuditOperation::authority(),
            Some(&signer),
            format!(
                "lease revoked id={} epoch={} reason={}",
                revoke.lease_id, revoke.authority_epoch, revoke.reason
            ),
        )
        .await?;
        Ok(())
    }

    async fn audit_event(
        &self,
        operation: AuditOperation,
        principal: Option<&Principal>,
        detail: String,
    ) -> Result<(), NodError> {
        let Some(audit) = &self.audit else {
            return Ok(());
        };
        let entry = AuditEntry::new("local", operation, "completed").with_detail(detail);
        audit.record_principal(principal, entry).await?;
        Ok(())
    }
}

fn approval_error(error: ApprovalError) -> NodError {
    NodError::policy_with_reason("policy.approval_invalid", error.to_string(), error.reason())
}

fn approval_assertion_error(error: TrustError) -> NodError {
    let reason = match &error {
        TrustError::Expired => "expired",
        TrustError::NotYetValid => "not_yet_valid",
        TrustError::UnknownAnchor => "unknown_anchor",
        TrustError::InvalidSignature => "invalid_signature",
        TrustError::ScopeMismatch => "capability_mismatch",
        TrustError::PlanMismatch => "plan_mismatch",
        TrustError::WrongTenant => "wrong_tenant",
        TrustError::WrongTrustDomain => "wrong_trust_domain",
        TrustError::ApprovalInvalid(message) if message.contains("distinct") => "self_approval",
        _ => "invalid",
    };
    NodError::policy_with_reason("policy.approval_invalid", error.to_string(), reason)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Bounded offline audit forwarding service.
pub struct AuditForwardService {
    keypair: Arc<nod_domain::identity::NodeKeypair>,
    outbox: Mutex<nod_domain::audit_forward::AuditOutbox>,
    received: Mutex<BTreeMap<NodeId, u64>>,
    collected: Mutex<Vec<(NodeId, AuditEntry)>>,
    accepted_batches: Mutex<u64>,
}

impl std::fmt::Debug for AuditForwardService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditForwardService")
            .finish_non_exhaustive()
    }
}

impl AuditForwardService {
    /// Builds a forwarding service for this node key with a bounded outbox.
    pub fn new(keypair: Arc<nod_domain::identity::NodeKeypair>, capacity: usize) -> Self {
        Self {
            keypair,
            outbox: Mutex::new(nod_domain::audit_forward::AuditOutbox::new(capacity)),
            received: Mutex::new(BTreeMap::new()),
            collected: Mutex::new(Vec::new()),
            accepted_batches: Mutex::new(0),
        }
    }

    /// Number of newly accepted forwarding batches.
    pub fn accepted_batches(&self) -> u64 {
        *self
            .accepted_batches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Highest accepted sequence per node.
    pub fn received_sequences(&self) -> BTreeMap<NodeId, u64> {
        self.received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Number of locally buffered records awaiting forwarding.
    pub fn outbox_len(&self) -> usize {
        self.outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Highest accepted forwarded sequence for `node_id`.
    pub fn received_sequence(&self, node_id: &NodeId) -> u64 {
        self.received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(node_id)
            .copied()
            .unwrap_or(0)
    }

    /// Accepted forwarded entries in receipt order (bounded to the newest 4096).
    pub fn collected_entries(&self) -> Vec<(NodeId, AuditEntry)> {
        self.collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Signs and enqueues one local audit entry for forwarding.
    pub fn enqueue_entry(&self, entry: AuditEntry) -> Result<(), NodError> {
        let record =
            nod_domain::audit_forward::SignedAuditRecord::from_entry(&self.keypair, entry)?;
        self.outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .enqueue(record)?;
        Ok(())
    }

    /// Builds the next protocol forwarding batch, if any.
    pub fn next_batch(
        &self,
        max_records: usize,
    ) -> Result<Option<nod_protocol::messages::AuditForward>, NodError> {
        let batch = self
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .next_batch(max_records);
        let Some(batch) = batch else {
            return Ok(None);
        };
        let mut records = Vec::with_capacity(batch.records.len());
        for record in batch.records {
            let entry = serde_json::to_value(&record.entry)
                .map_err(|error| NodError::internal(error.to_string()))?;
            records.push(nod_protocol::messages::AuditRecord {
                node_id: record.node_id,
                sequence: record.sequence,
                entry,
                signature: record.signature,
            });
        }
        Ok(Some(nod_protocol::messages::AuditForward {
            batch_id: batch.batch_id,
            node_id: batch.node_id,
            from_sequence: batch.from_sequence,
            to_sequence: batch.to_sequence,
            records,
        }))
    }

    /// Applies a peer acknowledgement to the offline outbox.
    pub fn acknowledge(&self, ack: &nod_protocol::messages::AuditAck) -> Result<usize, NodError> {
        if !ack.accepted {
            return Err(NodError::policy(
                "audit.forward_rejected",
                "audit forward batch was rejected by peer",
                true,
            ));
        }
        self.outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .acknowledge(&ack.batch_id, ack.through_sequence)
            .map_err(NodError::from)
    }

    /// Validates and accepts an incoming forwarded batch from `expected_peer`.
    pub fn accept_forward(
        &self,
        forward: &nod_protocol::messages::AuditForward,
        expected_peer: NodeId,
        _now: Timestamp,
    ) -> Result<nod_protocol::messages::AuditAck, NodError> {
        forward
            .verify_signatures(Some(expected_peer))
            .map_err(|error| NodError::policy("audit.forward_invalid", error.to_string(), false))?;
        let mut received = self
            .received
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let last = received.get(&expected_peer).copied().unwrap_or(0);
        if forward.from_sequence <= last {
            return Ok(nod_protocol::messages::AuditAck {
                batch_id: forward.batch_id.clone(),
                through_sequence: last,
                accepted: true,
                error: None,
            });
        }
        if forward.from_sequence != last.saturating_add(1) {
            return Err(NodError::policy(
                "audit.forward_invalid",
                format!(
                    "audit forward gap: expected sequence {}, got {}",
                    last.saturating_add(1),
                    forward.from_sequence
                ),
                false,
            ));
        }
        let mut expected = forward.from_sequence;
        let mut verified = Vec::with_capacity(forward.records.len());
        for record in &forward.records {
            if record.sequence != expected {
                return Err(NodError::policy(
                    "audit.forward_invalid",
                    "audit forward records are not contiguous",
                    false,
                ));
            }
            let entry: AuditEntry =
                serde_json::from_value(record.entry.clone()).map_err(|error| {
                    NodError::policy(
                        "audit.forward_invalid",
                        format!("invalid audit entry payload: {error}"),
                        false,
                    )
                })?;
            let domain_record = nod_domain::audit_forward::SignedAuditRecord {
                node_id: record.node_id,
                sequence: record.sequence,
                entry,
                signature: record.signature,
            };
            domain_record.verify().map_err(|error| {
                NodError::policy("audit.forward_invalid", error.to_string(), false)
            })?;
            verified.push((record.node_id, domain_record.entry));
            expected = expected.saturating_add(1);
        }
        received.insert(expected_peer, forward.to_sequence);
        {
            let mut batches = self
                .accepted_batches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *batches = batches.saturating_add(1);
        }
        let mut collected = self
            .collected
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        collected.extend(verified);
        let excess = collected.len().saturating_sub(4096);
        if excess > 0 {
            collected.drain(0..excess);
        }
        Ok(nod_protocol::messages::AuditAck {
            batch_id: forward.batch_id.clone(),
            through_sequence: forward.to_sequence,
            accepted: true,
            error: None,
        })
    }
}

/// Transport port used by the background audit forwarder.
#[async_trait]
pub trait AuditForwardSender: Send + Sync {
    /// Sends one signed audit forwarding batch and returns the peer ack.
    async fn send_audit_forward(
        &self,
        peer: &NodePeer,
        forward: AuditForward,
    ) -> Result<AuditAck, NodError>;
}

/// Outcome of one audit forwarding flush attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditForwardFlush {
    /// No buffered records were available.
    Idle,
    /// One batch was acknowledged and removed from the outbox.
    Delivered {
        /// Batch identifier.
        batch_id: String,
        /// Number of records acknowledged.
        records: usize,
        /// Highest acknowledged sequence.
        through_sequence: u64,
    },
}

/// Retrying single-batch audit forwarder with a stable pending batch.
pub struct AuditForwarder {
    service: Arc<AuditForwardService>,
    peer: NodePeer,
    max_records: usize,
    pending: Mutex<Option<AuditForward>>,
}

impl std::fmt::Debug for AuditForwarder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuditForwarder")
            .field("peer", &self.peer.host)
            .field("max_records", &self.max_records)
            .finish_non_exhaustive()
    }
}

impl AuditForwarder {
    /// Builds a forwarder for one configured peer.
    pub fn new(service: Arc<AuditForwardService>, peer: NodePeer, max_records: usize) -> Self {
        Self {
            service,
            peer,
            max_records: max_records.max(1),
            pending: Mutex::new(None),
        }
    }

    /// Target peer descriptor.
    pub fn peer(&self) -> &NodePeer {
        &self.peer
    }

    /// Number of records still buffered in the outbox.
    pub fn buffered(&self) -> usize {
        self.service.outbox_len()
    }

    /// Whether a batch is waiting for retry.
    pub fn has_pending_batch(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// Sends the current pending batch (or builds the next one) and applies the
    /// acknowledgement. The same batch is retried until acknowledged.
    pub async fn flush_once(
        &self,
        sender: &dyn AuditForwardSender,
    ) -> Result<AuditForwardFlush, NodError> {
        let batch = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.is_none() {
                let Some(next) = self.service.next_batch(self.max_records)? else {
                    return Ok(AuditForwardFlush::Idle);
                };
                *pending = Some(next);
            }
            pending.clone().expect("pending batch was just populated")
        };
        let ack = sender.send_audit_forward(&self.peer, batch.clone()).await?;
        let removed = self.service.acknowledge(&ack)?;
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if pending
            .as_ref()
            .is_some_and(|current| current.batch_id == ack.batch_id)
        {
            *pending = None;
        }
        Ok(AuditForwardFlush::Delivered {
            batch_id: ack.batch_id,
            records: removed,
            through_sequence: ack.through_sequence,
        })
    }
}

/// Runs the bounded background audit forwarding loop until `shutdown` is
/// signalled, then attempts one final flush before returning.
pub async fn run_audit_forward_loop(
    forwarder: Arc<AuditForwarder>,
    sender: Arc<dyn AuditForwardSender>,
    interval: std::time::Duration,
    retry_backoff: std::time::Duration,
    max_backoff: std::time::Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let interval = interval.max(std::time::Duration::from_millis(1));
    let retry_backoff = retry_backoff.max(std::time::Duration::from_millis(1));
    let max_backoff = max_backoff.max(retry_backoff);
    let mut backoff = retry_backoff;
    loop {
        if *shutdown.borrow() {
            break;
        }
        let wait = match forwarder.flush_once(sender.as_ref()).await {
            Ok(AuditForwardFlush::Delivered { .. }) => {
                backoff = interval;
                interval
            }
            Ok(AuditForwardFlush::Idle) => {
                backoff = interval;
                interval
            }
            Err(error) => {
                tracing::debug!(%error, peer = %forwarder.peer().host, "audit forwarding attempt failed");
                let current = backoff;
                backoff = (backoff * 2).min(max_backoff);
                current
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
        }
    }
    let drain = async {
        while let Ok(AuditForwardFlush::Delivered { .. }) =
            forwarder.flush_once(sender.as_ref()).await
        {}
    };
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), drain).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::pull::PullPermitRuntime;
    use crate::release_authorization::ReleaseAuthorizationService;
    use async_trait::async_trait;
    use nod_domain::authority::AuthorityState;
    use nod_domain::capability::NodeCapabilityId;
    use nod_domain::governance::{PolicyDocument, PolicyEffect, PolicyRule, SignedPolicyLayer};
    use nod_domain::identity::{
        EnrollmentRegistry, NodeKeypair, Nonce, RevocationEntry, RevocationList, Signature,
        TrustState,
    };
    use nod_domain::node_config::{AuthorityKind, GitOpsPullAction, NodeConfig};
    use nod_domain::permit::{GitOpsPermit, PullPermitState, StoreClosureSource};
    use nod_domain::ports::approval_store::ApprovalError;
    use nod_domain::ports::audit_store::{AuditAdminPort, AuditInfo, AuditVerifyResult};
    use nod_domain::ports::pull_permit::PullPermitStatePort;
    use nod_domain::ports::release_authorization::ReleaseAuthorizationStatePort;
    use nod_domain::release_authorization::{
        AuthorizationEntry, ReleaseAuthorization, ReleaseAuthorizationState,
    };
    use nod_domain::time::from_unix_secs;
    use nod_domain::trust::{DelegationGrant, Principal, RequestScope, SignedRequest};

    struct MemoryIdentity {
        state: Mutex<IdentityState>,
    }

    impl MemoryIdentity {
        fn new(state: IdentityState) -> Self {
            Self {
                state: Mutex::new(state),
            }
        }
    }

    impl IdentityStateStorePort for MemoryIdentity {
        fn load(&self) -> Result<IdentityState, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        fn save(&self, state: &IdentityState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = state.clone();
            Ok(())
        }
    }

    struct MemoryAuthority {
        state: Mutex<AuthorityState>,
    }

    impl MemoryAuthority {
        fn new() -> Self {
            Self {
                state: Mutex::new(AuthorityState::default()),
            }
        }
    }

    impl AuthorityStateStorePort for MemoryAuthority {
        fn load(&self) -> Result<AuthorityState, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        fn save(&self, state: &AuthorityState) -> Result<(), NodError> {
            *self.state.lock().unwrap() = state.clone();
            Ok(())
        }
    }

    struct MemoryAssertions {
        consumed: Mutex<Vec<AssertionConsumption>>,
    }

    impl MemoryAssertions {
        fn new() -> Self {
            Self {
                consumed: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl ApprovalAssertionPort for MemoryAssertions {
        async fn consume_assertion(
            &self,
            consumption: AssertionConsumption,
        ) -> Result<(), ApprovalError> {
            let mut consumed = self.consumed.lock().unwrap();
            if consumed
                .iter()
                .any(|entry| entry.approval_id == consumption.approval_id)
            {
                return Err(ApprovalError::Used);
            }
            consumed.push(consumption);
            Ok(())
        }
    }

    #[derive(Debug, Default)]
    struct MemoryPolicies {
        layer: Mutex<Option<SignedPolicyLayer>>,
    }

    impl PlatformPolicyStorePort for MemoryPolicies {
        fn load(&self) -> Result<Option<SignedPolicyLayer>, NodError> {
            Ok(self.layer.lock().unwrap().clone())
        }
        fn save(&self, layer: &SignedPolicyLayer) -> Result<(), NodError> {
            *self.layer.lock().unwrap() = Some(layer.clone());
            Ok(())
        }
    }

    struct RecordingAudit {
        entries: Mutex<Vec<AuditEntry>>,
        seq: AtomicUsize,
        fail_next_record: std::sync::atomic::AtomicBool,
    }

    impl std::fmt::Debug for RecordingAudit {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("RecordingAudit").finish_non_exhaustive()
        }
    }

    #[async_trait]
    impl AuditAdminPort for RecordingAudit {
        async fn record_signed(&self, mut entry: AuditEntry) -> Result<AuditEntry, NodError> {
            if self
                .fail_next_record
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(NodError::internal("injected audit failure"));
            }
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) as u64 + 1;
            entry.seq = Some(seq);
            entry.hash = Some("a".repeat(64));
            entry.signature = Some("b".repeat(128));
            entry.key_id = Some("c".repeat(64));
            entry.version = Some(nod_domain::audit::AUDIT_ENTRY_VERSION);
            self.entries.lock().unwrap().push(entry.clone());
            Ok(entry)
        }
        async fn list(
            &self,
            _host: Option<String>,
            _limit: Option<usize>,
        ) -> Result<Vec<AuditEntry>, NodError> {
            Ok(self.entries.lock().unwrap().clone())
        }
        async fn verify(&self) -> Result<AuditVerifyResult, NodError> {
            Ok(AuditVerifyResult {
                valid: true,
                entries: self.entries.lock().unwrap().len() as u64,
                first_invalid: None,
            })
        }
        async fn info(&self) -> Result<AuditInfo, NodError> {
            Ok(AuditInfo {
                algorithm: "ed25519".into(),
                key_id: "c".into(),
                public_key: "d".into(),
                public_key_path: "audit.pub".into(),
            })
        }
    }

    fn identity_state(anchors: &[NodeId]) -> IdentityState {
        let trust = TrustState::new(
            Some("acme".into()),
            Some("default".into()),
            &TrustAnchors::new(anchors.iter().copied()),
        );
        IdentityState {
            enrollment: EnrollmentRegistry::default(),
            trust,
        }
    }

    fn policy_for(actors: &[&str], capability: &str, effect: PolicyEffect) -> PolicySet {
        PolicySet::from_document(PolicyDocument {
            version: 1,
            default: PolicyEffect::Deny,
            approvers: vec!["platform:acme/alice".into()],
            rules: vec![PolicyRule {
                id: "peer".into(),
                actors: actors.iter().map(|a| (*a).to_string()).collect(),
                capabilities: vec![capability.into()],
                scope: None,
                effect,
                require_plan: false,
                max_hosts: None,
                windows: Vec::new(),
                canary_hold_secs: None,
                require_canary_healthy: false,

                surfaces: Vec::new(),
                option_paths: Vec::new(),
            }],
        })
    }

    fn signed_request(
        signer: &NodeKeypair,
        chain: Vec<Principal>,
        capability: &str,
        plan_hash: Option<&str>,
    ) -> SignedRequest {
        let mut request = SignedRequest {
            request_id: "req-1".into(),
            operation: capability.into(),
            capability: nod_domain::capability::NodeCapabilityId::parse(capability).unwrap(),
            target: "web-1".into(),
            plan_hash: plan_hash.map(str::to_string),
            authority_epoch: Some(1),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            actor_chain: chain,
            delegation_grant: None,
            approval_assertion: None,
            issued_at: from_unix_secs(1_700_000_000),
            deadline: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([1; 32]),
            signer: signer.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(signer).unwrap();
        request
    }

    fn service(
        anchors: Vec<NodeId>,
        authority: Option<AuthorityConfig>,
    ) -> (
        RemoteSecurityService,
        Arc<MemoryAssertions>,
        Arc<RecordingAudit>,
    ) {
        let mut config = NodeConfig::default();
        config.trust.tenant = Some("acme".into());
        config.trust.trust_domain = Some("default".into());
        config.authority = authority;
        let audit_store = Arc::new(RecordingAudit {
            entries: Mutex::new(Vec::new()),
            seq: AtomicUsize::new(0),
            fail_next_record: std::sync::atomic::AtomicBool::new(false),
        });
        let audit = Arc::new(AuditService::new(audit_store.clone()));
        let assertions = Arc::new(MemoryAssertions::new());
        let service = RemoteSecurityService::new(
            Arc::new(MemoryIdentity::new(identity_state(&anchors))),
            Arc::new(MemoryAuthority::new()),
            assertions.clone(),
            Arc::new(MemoryPolicies::default()),
            Some(audit),
            &config,
        )
        .unwrap();
        (service, assertions, audit_store)
    }

    #[tokio::test]
    async fn peer_access_requires_explicit_policy_grant_and_default_denies() {
        let anchor = NodeKeypair::from_secret_bytes([10; 32]);
        let peer = NodeKeypair::from_secret_bytes([20; 32]);
        let (service, _, _) = service(vec![anchor.node_id(), peer.node_id()], None);
        let chain = vec![Principal::node(peer.node_id(), Some("acme".into()))];
        let request = signed_request(&peer, chain.clone(), "exec.probe", None);
        let scope = RequestScope::default();
        let _ = scope;

        let no_policy = service
            .authorize_signed_request(
                &request,
                None,
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap_err();
        assert!(matches!(no_policy, NodError::Policy { ref code, .. } if code == "policy.denied"));

        let allow = policy_for(
            &[&format!("node:{}", peer.node_id())],
            "exec.probe",
            PolicyEffect::Allow,
        );
        service
            .authorize_signed_request(
                &request,
                Some(&allow),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap();
        // Same nonce replay is rejected.
        let replay = service
            .authorize_signed_request(
                &request,
                Some(&allow),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_011),
            )
            .await
            .unwrap_err();
        assert!(matches!(replay, NodError::Policy { ref code, .. } if code == "policy.replay"));

        // Wrong tenant is rejected.
        let mut wrong = signed_request(&peer, chain.clone(), "exec.probe", None);
        wrong.actor_chain = vec![Principal::node(peer.node_id(), Some("other".into()))];
        wrong.tenant = Some("other".into());
        wrong.sign(&peer).unwrap();
        assert!(service
            .authorize_signed_request(
                &wrong,
                Some(&allow),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_012),
            )
            .await
            .is_err());

        // Revoked peer key is rejected even with a policy grant.
        let mut revoked = service.identity_store.load().unwrap();
        revoked
            .trust
            .local_revoke(peer.node_id(), from_unix_secs(1_700_000_000), "test")
            .unwrap();
        service.identity_store.save(&revoked).unwrap();
        let request2 = signed_request(
            &peer,
            vec![Principal::node(peer.node_id(), Some("acme".into()))],
            "exec.probe",
            None,
        );
        assert!(service
            .authorize_signed_request(
                &request2,
                Some(&allow),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_020),
            )
            .await
            .is_err());
    }

    #[tokio::test]
    async fn approval_assertion_is_policy_checked_and_single_use() {
        let anchor = NodeKeypair::from_secret_bytes([30; 32]);
        let peer = NodeKeypair::from_secret_bytes([31; 32]);
        let approver = NodeKeypair::from_secret_bytes([32; 32]);
        let (service, assertions, audit) = service(
            vec![anchor.node_id(), peer.node_id(), approver.node_id()],
            None,
        );
        let chain = vec![
            Principal::platform("acme", "requester", vec!["operator".into()]),
            Principal::node(peer.node_id(), Some("acme".into())),
        ];
        let policy = policy_for(
            &[&format!("node:{}", peer.node_id())],
            "exec.activate",
            PolicyEffect::RequireApproval,
        );
        let mut assertion = ApprovalAssertion {
            approval_id: "assert-1".into(),
            requester: Some(Principal::node(peer.node_id(), Some("acme".into()))),
            approver: Principal::platform("acme", "alice", vec!["approver".into()]),
            capability: nod_domain::capability::NodeCapabilityId::parse("exec.activate").unwrap(),
            plan_hash: "sha256:plan".into(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([2; 32]),
            signer: approver.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        assertion.sign(&approver).unwrap();
        let mut request =
            signed_request(&peer, chain.clone(), "exec.activate", Some("sha256:plan"));
        request.approval_assertion = Some(assertion.clone());
        request.sign(&peer).unwrap();
        service
            .authorize_signed_request(
                &request,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap();
        assert_eq!(assertions.consumed.lock().unwrap().len(), 1);
        assert!(audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::approval()));

        // Reusing the same assertion id is rejected as used.
        let mut second = signed_request(&peer, chain, "exec.activate", Some("sha256:plan"));
        second.nonce = Nonce::from_bytes([3; 32]);
        second.approval_assertion = Some(assertion);
        second.sign(&peer).unwrap();
        let error = service
            .authorize_signed_request(
                &second,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_020),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref reason, .. } if reason.as_deref() == Some("used"))
        );
    }

    #[tokio::test]
    async fn platform_policy_updates_are_signed_versioned_expiring_and_audited() {
        let platform = NodeKeypair::from_secret_bytes([40; 32]);
        let (service, _, audit) = service(vec![platform.node_id()], None);
        let document = PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap();
        let mut layer = SignedPolicyLayer {
            version: 1,
            policy: document.clone(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([4; 32]),
            signer: platform.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        layer.sign(&platform).unwrap();
        service
            .apply_policy_update(&layer, from_unix_secs(1_700_000_010))
            .await
            .unwrap();
        assert!(service
            .load_platform_layer(from_unix_secs(1_700_000_010))
            .unwrap()
            .is_some());
        assert!(service
            .load_platform_layer(from_unix_secs(1_700_000_600))
            .is_err());
        assert!(audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::policy()));

        // Stale version rejected.
        let stale = service
            .apply_policy_update(&layer, from_unix_secs(1_700_000_020))
            .await
            .unwrap_err();
        assert!(
            matches!(stale, NodError::Policy { ref code, .. } if code == "policy.stale_version")
        );

        // Expired layer rejected.
        let mut expired = layer.clone();
        expired.version = 2;
        expired.issued_at = from_unix_secs(1_700_000_000);
        expired.expires_at = from_unix_secs(1_700_000_100);
        expired.nonce = Nonce::from_bytes([5; 32]);
        expired.sign(&platform).unwrap();
        assert!(service
            .apply_policy_update(&expired, from_unix_secs(1_700_000_101))
            .await
            .is_err());

        // Invalid signature rejected.
        let mut forged = layer.clone();
        forged.version = 2;
        forged.signature = Signature::from_bytes([9; 64]);
        assert!(service
            .apply_policy_update(&forged, from_unix_secs(1_700_000_030))
            .await
            .is_err());
    }

    #[tokio::test]
    async fn desired_state_and_lease_updates_reject_stale_and_conflict() {
        let authority_key = NodeKeypair::from_secret_bytes([50; 32]);
        let first = NodeKeypair::from_secret_bytes([51; 32]);
        let second = NodeKeypair::from_secret_bytes([52; 32]);
        let authority_config = AuthorityConfig {
            kind: AuthorityKind::Coordinator,
            coordinator_node_id: Some(authority_key.node_id().to_hex()),
            tenant: Some("acme".into()),
            authorization_keys: Vec::new(),
            max_validity_days: None,
        };
        let (service, _, _) = service(vec![authority_key.node_id()], Some(authority_config));
        let mut update = DesiredStateUpdate {
            version: 1,
            authority_epoch: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            revision: "rev-1".into(),
            desired_state: serde_json::json!({"resources": []}),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([6; 32]),
            signer: authority_key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        update.sign(&authority_key).unwrap();
        service
            .apply_desired_state(&update, from_unix_secs(1_700_000_010))
            .await
            .unwrap();

        let mut epoch_two = update.clone();
        epoch_two.version = 2;
        epoch_two.authority_epoch = 2;
        epoch_two.nonce = Nonce::from_bytes([17; 32]);
        epoch_two.sign(&authority_key).unwrap();
        service
            .apply_desired_state(&epoch_two, from_unix_secs(1_700_000_015))
            .await
            .unwrap();
        let mut stale = update.clone();
        stale.version = 3;
        stale.authority_epoch = 1;
        stale.nonce = Nonce::from_bytes([7; 32]);
        stale.sign(&authority_key).unwrap();
        assert!(service
            .apply_desired_state(&stale, from_unix_secs(1_700_000_020))
            .await
            .is_err());

        let mut lease = LeaseRenew {
            lease_id: "lease-1".into(),
            authority_epoch: 2,
            holder: first.node_id(),
            ttl_secs: 60,
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_060),
            nonce: Nonce::from_bytes([8; 32]),
            signer: authority_key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        lease.sign(&authority_key).unwrap();
        service
            .renew_lease(&lease, from_unix_secs(1_700_000_010))
            .await
            .unwrap();

        let mut conflict = lease.clone();
        conflict.lease_id = "lease-2".into();
        conflict.holder = second.node_id();
        conflict.nonce = Nonce::from_bytes([9; 32]);
        conflict.sign(&authority_key).unwrap();
        let error = service
            .renew_lease(&conflict, from_unix_secs(1_700_000_020))
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref code, .. } if code == "authority.lease_conflict")
        );

        let mut revoke = LeaseRevoke {
            lease_id: "lease-1".into(),
            authority_epoch: 2,
            reason: "operator".into(),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([10; 32]),
            signer: authority_key.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        revoke.sign(&authority_key).unwrap();
        service
            .revoke_lease(&revoke, from_unix_secs(1_700_000_030))
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn audit_forwarding_buffers_acknowledges_and_rejects_tampering() {
        let node = NodeKeypair::from_secret_bytes([80; 32]);
        let node_id = node.node_id();
        let peer = NodeKeypair::from_secret_bytes([81; 32]);
        let sender = AuditForwardService::new(Arc::new(node), 2);
        let receiver = AuditForwardService::new(Arc::new(peer), 2);
        let entry = |seq: u64| {
            let mut entry = AuditEntry::at(
                from_unix_secs(1_700_000_000 + seq),
                "atlas",
                AuditOperation::deploy(),
                "completed",
            )
            .with_actor_chain(vec![Principal::platform(
                "acme",
                "alice",
                vec!["operator".into()],
            )]);
            entry.version = Some(nod_domain::audit::AUDIT_ENTRY_VERSION);
            entry.seq = Some(seq);
            entry.prev_hash = Some(nod_domain::audit::AUDIT_GENESIS_PREV_HASH.to_string());
            entry.hash = Some("a".repeat(64));
            entry.signature = Some("b".repeat(128));
            entry.key_id = Some("c".repeat(64));
            entry
        };
        sender.enqueue_entry(entry(1)).unwrap();
        sender.enqueue_entry(entry(2)).unwrap();
        let third = entry(3);
        assert!(matches!(
            sender.enqueue_entry(third).unwrap_err(),
            NodError::RateLimited { .. }
        ));

        let mut batch = sender.next_batch(10).unwrap().unwrap();
        assert_eq!(batch.records.len(), 2);
        let ack = receiver
            .accept_forward(&batch, node_id, from_unix_secs(1_700_000_010))
            .unwrap();
        assert!(ack.accepted);
        assert_eq!(ack.through_sequence, 2);
        assert_eq!(sender.acknowledge(&ack).unwrap(), 2);
        assert!(sender.next_batch(10).unwrap().is_none());

        // Replaying an already accepted batch is idempotently acknowledged.
        let replay = receiver
            .accept_forward(&batch, node_id, from_unix_secs(1_700_000_011))
            .unwrap();
        assert_eq!(replay.through_sequence, 2);

        // Tampering with an entry invalidates the node signature.
        batch.records[0].entry["host"] = serde_json::json!("tampered");
        let error = receiver
            .accept_forward(&batch, node_id, from_unix_secs(1_700_000_012))
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref code, .. } if code == "audit.forward_invalid")
        );
    }

    #[tokio::test]
    async fn trust_updates_rotations_and_revocations_are_applied_and_rejected_when_stale() {
        let anchor = NodeKeypair::from_secret_bytes([90; 32]);
        let replacement = NodeKeypair::from_secret_bytes([91; 32]);
        let old = NodeKeypair::from_secret_bytes([92; 32]);
        let new = NodeKeypair::from_secret_bytes([93; 32]);
        let (service, _, audit) = service(
            vec![anchor.node_id(), replacement.node_id(), old.node_id()],
            None,
        );
        {
            let mut state = service.identity_store.load().unwrap();
            state
                .trust
                .register_enrolled("atlas", old.node_id(), from_unix_secs(1_699_999_900))
                .unwrap();
            service.identity_store.save(&state).unwrap();
        }
        let mut update = TrustUpdate {
            version: 1,
            trust_anchors: vec![anchor.node_id(), replacement.node_id()],
            revocation_list_version: None,
            revocation_digest: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([11; 32]),
            signer: anchor.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        update.sign(&anchor).unwrap();
        service
            .apply_trust_update(&update, from_unix_secs(1_700_000_010))
            .await
            .unwrap();
        assert!(audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::identity()));
        assert!(matches!(
            service
                .apply_trust_update(&update, from_unix_secs(1_700_000_011))
                .await
                .unwrap_err(),
            NodError::Policy { ref code, .. } if code == "policy.replay"
        ));
        let mut stale = update.clone();
        stale.nonce = Nonce::from_bytes([13; 32]);
        stale.sign(&anchor).unwrap();
        assert!(matches!(
            service
                .apply_trust_update(&stale, from_unix_secs(1_700_000_012))
                .await
                .unwrap_err(),
            NodError::Auth { .. }
        ));

        let mut rotation = nod_domain::identity::RotationStatement {
            hostname: "atlas".into(),
            old_node_id: old.node_id(),
            new_node_id: new.node_id(),
            sequence: 2,
            tenant: "acme".into(),
            trust_domain: "default".into(),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            overlap_until: from_unix_secs(1_700_000_300),
            nonce: Nonce::from_bytes([12; 32]),
            old_signature: Signature::from_bytes([0; 64]),
            new_signature: Signature::from_bytes([0; 64]),
        };
        rotation.sign(&old, &new).unwrap();
        service
            .apply_rotation(&rotation, from_unix_secs(1_700_000_020))
            .await
            .unwrap();
        let state = service.identity_store.load().unwrap();
        assert_eq!(state.trust.nodes["atlas"].active, new.node_id());

        let mut revocation = nod_domain::identity::RevocationList {
            version: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: anchor.node_id(),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            entries: vec![nod_domain::identity::RevocationEntry {
                node_id: old.node_id(),
                revoked_at: from_unix_secs(1_700_000_000),
                grace_until: None,
                reason: "rotated".into(),
            }],
            signature: Signature::from_bytes([0; 64]),
        };
        revocation.sign(&anchor).unwrap();
        service
            .apply_revocation_list(&revocation, from_unix_secs(1_700_000_030))
            .await
            .unwrap();
        assert!(service
            .identity_store
            .load()
            .unwrap()
            .trust
            .is_revoked(&old.node_id(), from_unix_secs(1_700_000_030)));
    }

    #[tokio::test]
    async fn approval_assertion_rejects_self_approval_and_non_approver() {
        let anchor = NodeKeypair::from_secret_bytes([100; 32]);
        let peer = NodeKeypair::from_secret_bytes([101; 32]);
        let approver = NodeKeypair::from_secret_bytes([102; 32]);
        let (service, _, _) = service(
            vec![anchor.node_id(), peer.node_id(), approver.node_id()],
            None,
        );
        let acting = Principal::platform("acme", "alice", vec!["operator".into()]);
        let policy = policy_for(
            &["platform:acme/*"],
            "exec.activate",
            PolicyEffect::RequireApproval,
        );
        let assertion_for = |signer: &NodeKeypair, approver_principal: Principal, nonce: u8| {
            let mut assertion = ApprovalAssertion {
                approval_id: format!("assert-{nonce}"),
                requester: Some(acting.clone()),
                approver: approver_principal,
                capability: nod_domain::capability::NodeCapabilityId::parse("exec.activate")
                    .unwrap(),
                plan_hash: "sha256:plan".into(),
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                issued_at: from_unix_secs(1_700_000_000),
                expires_at: from_unix_secs(1_700_000_600),
                nonce: Nonce::from_bytes([nonce; 32]),
                signer: signer.node_id(),
                signature: Signature::from_bytes([0; 64]),
            };
            assertion.sign(signer).unwrap();
            assertion
        };

        let mut self_approved = signed_request(
            &peer,
            vec![acting.clone()],
            "exec.activate",
            Some("sha256:plan"),
        );
        self_approved.approval_assertion = Some(assertion_for(
            &peer,
            Principal::platform("acme", "alice", vec!["operator".into()]),
            20,
        ));
        self_approved.nonce = Nonce::from_bytes([21; 32]);
        self_approved.sign(&peer).unwrap();
        let error = service
            .authorize_signed_request(
                &self_approved,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref reason, .. } if reason.as_deref() == Some("self_approval"))
        );

        let mut wrong_approver = signed_request(
            &peer,
            vec![acting.clone()],
            "exec.activate",
            Some("sha256:plan"),
        );
        wrong_approver.approval_assertion = Some(assertion_for(
            &approver,
            Principal::platform("acme", "bob", vec!["operator".into()]),
            22,
        ));
        wrong_approver.nonce = Nonce::from_bytes([23; 32]);
        wrong_approver.sign(&peer).unwrap();
        let error = service
            .authorize_signed_request(
                &wrong_approver,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref code, .. } if code == "policy.approval_invalid")
        );
    }
    #[tokio::test]
    async fn non_anchor_peer_requires_a_single_use_delegation_grant() {
        let anchor = NodeKeypair::from_secret_bytes([110; 32]);
        let peer = NodeKeypair::from_secret_bytes([111; 32]);
        let (service, _, _) = service(vec![anchor.node_id()], None);
        {
            let mut state = service.identity_store.load().unwrap();
            state
                .trust
                .register_enrolled("peer-node", peer.node_id(), from_unix_secs(1_699_999_900))
                .unwrap();
            service.identity_store.save(&state).unwrap();
        }
        let subject = Principal::node(peer.node_id(), Some("acme".into()));
        let policy = policy_for(
            &[&format!("node:{}", peer.node_id())],
            "exec.probe",
            PolicyEffect::Allow,
        );
        let no_grant = signed_request(&peer, vec![subject.clone()], "exec.probe", None);
        let error = service
            .authorize_signed_request(
                &no_grant,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Auth { .. }));

        let mut grant = DelegationGrant {
            grant_id: "grant-1".into(),
            issuer: Principal::platform("acme", "coordinator", vec!["coordinator".into()]),
            issuer_node_id: anchor.node_id(),
            subject: subject.clone(),
            capability: nod_domain::capability::NodeCapabilityId::parse("exec.probe").unwrap(),
            target: "web-1".into(),
            operation: Some("exec.probe".into()),
            plan_hash: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            authority_epoch: Some(1),
            issued_at: from_unix_secs(1_700_000_000),
            expires_at: from_unix_secs(1_700_000_600),
            nonce: Nonce::from_bytes([112; 32]),
            single_use: true,
            signature: Signature::from_bytes([0; 64]),
        };
        grant.sign(&anchor).unwrap();
        let mut request = signed_request(&peer, vec![subject.clone()], "exec.probe", None);
        request.delegation_grant = Some(grant.clone());
        request.sign(&peer).unwrap();
        service
            .authorize_signed_request(
                &request,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_010),
            )
            .await
            .unwrap();

        let mut replay = signed_request(&peer, vec![subject], "exec.probe", None);
        replay.nonce = Nonce::from_bytes([113; 32]);
        replay.delegation_grant = Some(grant);
        replay.sign(&peer).unwrap();
        let error = service
            .authorize_signed_request(
                &replay,
                Some(&policy),
                Some(peer.node_id()),
                from_unix_secs(1_700_000_011),
            )
            .await
            .unwrap_err();
        assert!(matches!(error, NodError::Policy { ref code, .. } if code == "policy.replay"));
    }
    struct RecordingForwardSender {
        calls: Mutex<Vec<AuditForward>>,
        failures_remaining: Mutex<u32>,
        ack_through: u64,
    }

    #[async_trait]
    impl AuditForwardSender for RecordingForwardSender {
        async fn send_audit_forward(
            &self,
            _peer: &NodePeer,
            forward: AuditForward,
        ) -> Result<AuditAck, NodError> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(forward.clone());
            let mut remaining = self
                .failures_remaining
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *remaining > 0 {
                *remaining -= 1;
                return Err(NodError::transport(
                    "transport.unavailable",
                    "simulated offline coordinator",
                ));
            }
            Ok(AuditAck {
                batch_id: forward.batch_id,
                through_sequence: self.ack_through.max(forward.to_sequence),
                accepted: true,
                error: None,
            })
        }
    }

    fn signed_forward_entry(seq: u64) -> AuditEntry {
        let mut entry = AuditEntry::at(
            from_unix_secs(1_700_000_000 + seq),
            "atlas",
            AuditOperation::deploy(),
            "completed",
        );
        entry.version = Some(nod_domain::audit::AUDIT_ENTRY_VERSION);
        entry.seq = Some(seq);
        entry.prev_hash = Some(nod_domain::audit::AUDIT_GENESIS_PREV_HASH.to_string());
        entry.hash = Some("a".repeat(64));
        entry.signature = Some("b".repeat(128));
        entry.key_id = Some("c".repeat(64));
        entry
    }

    #[tokio::test]
    async fn audit_forwarder_retries_the_same_batch_until_acknowledged() {
        let node = NodeKeypair::from_secret_bytes([120; 32]);
        let service = Arc::new(AuditForwardService::new(Arc::new(node), 8));
        service.enqueue_entry(signed_forward_entry(1)).unwrap();
        service.enqueue_entry(signed_forward_entry(2)).unwrap();
        let peer = NodePeer {
            host: "coordinator".into(),
            node_id: Some(NodeKeypair::from_secret_bytes([121; 32]).node_id()),
            endpoint: Some("nod-iroh:v1:ticket".into()),
            expected_capabilities: Vec::new(),
        };
        let forwarder = AuditForwarder::new(service.clone(), peer, 16);
        let sender = RecordingForwardSender {
            calls: Mutex::new(Vec::new()),
            failures_remaining: Mutex::new(1),
            ack_through: 2,
        };
        let error = forwarder.flush_once(&sender).await.unwrap_err();
        assert!(matches!(error, NodError::Transport { .. }));
        assert!(forwarder.has_pending_batch());
        assert_eq!(forwarder.buffered(), 2);
        let delivered = forwarder.flush_once(&sender).await.unwrap();
        match delivered {
            AuditForwardFlush::Delivered {
                batch_id,
                records,
                through_sequence,
            } => {
                assert_eq!(records, 2);
                assert_eq!(through_sequence, 2);
                assert_eq!(batch_id, sender.calls.lock().unwrap()[0].batch_id);
            }
            other => panic!("unexpected flush outcome: {other:?}"),
        }
        assert!(!forwarder.has_pending_batch());
        assert_eq!(forwarder.buffered(), 0);
        let calls = sender.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].batch_id, calls[1].batch_id);
    }

    #[tokio::test]
    async fn audit_forward_loop_retries_and_drains_on_shutdown() {
        let node = NodeKeypair::from_secret_bytes([122; 32]);
        let service = Arc::new(AuditForwardService::new(Arc::new(node), 8));
        service.enqueue_entry(signed_forward_entry(1)).unwrap();
        let peer = NodePeer {
            host: "coordinator".into(),
            node_id: Some(NodeKeypair::from_secret_bytes([123; 32]).node_id()),
            endpoint: Some("nod-iroh:v1:ticket".into()),
            expected_capabilities: Vec::new(),
        };
        let forwarder = Arc::new(AuditForwarder::new(service.clone(), peer.clone(), 16));
        let sender = Arc::new(RecordingForwardSender {
            calls: Mutex::new(Vec::new()),
            failures_remaining: Mutex::new(1),
            ack_through: 1,
        });
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        let join = tokio::spawn(run_audit_forward_loop(
            forwarder.clone(),
            sender.clone(),
            std::time::Duration::from_millis(5),
            std::time::Duration::from_millis(5),
            std::time::Duration::from_millis(10),
            shutdown_rx,
        ));
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while service.outbox_len() > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert_eq!(service.outbox_len(), 0);
        let _ = shutdown.send(true);
        join.await.unwrap();
        assert!(sender.calls.lock().unwrap().len() >= 2);

        // Shutdown drain: an entry enqueued while the loop sleeps is flushed
        // once during shutdown before the task returns.
        let drain_service = Arc::new(AuditForwardService::new(
            Arc::new(NodeKeypair::from_secret_bytes([124; 32])),
            8,
        ));
        let drain_forwarder = Arc::new(AuditForwarder::new(drain_service.clone(), peer, 1));
        let drain_sender = Arc::new(RecordingForwardSender {
            calls: Mutex::new(Vec::new()),
            failures_remaining: Mutex::new(0),
            ack_through: 1,
        });
        let (drain_shutdown, drain_rx) = tokio::sync::watch::channel(false);
        let drain_join = tokio::spawn(run_audit_forward_loop(
            drain_forwarder,
            drain_sender.clone(),
            std::time::Duration::from_secs(60),
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(2),
            drain_rx,
        ));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        drain_service
            .enqueue_entry(signed_forward_entry(1))
            .unwrap();
        drain_service
            .enqueue_entry(signed_forward_entry(2))
            .unwrap();
        let _ = drain_shutdown.send(true);
        drain_join.await.unwrap();
        assert_eq!(drain_service.outbox_len(), 0);
        assert_eq!(drain_sender.calls.lock().unwrap().len(), 2);
    }

    struct MemoryPermitStore {
        state: Mutex<Option<PullPermitState>>,
        fail_next_save: std::sync::atomic::AtomicBool,
    }

    impl MemoryPermitStore {
        fn new() -> Self {
            Self {
                state: Mutex::new(None),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl PullPermitStatePort for MemoryPermitStore {
        async fn load(&self) -> Result<Option<PullPermitState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        async fn save(&self, state: &PullPermitState) -> Result<(), NodError> {
            if self
                .fail_next_save
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(NodError::internal("injected permit store failure"));
            }
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    struct MemoryAuthorizationStore {
        state: Mutex<Option<ReleaseAuthorizationState>>,
        fail_next_save: std::sync::atomic::AtomicBool,
    }

    impl MemoryAuthorizationStore {
        fn new() -> Self {
            Self {
                state: Mutex::new(None),
                fail_next_save: std::sync::atomic::AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl ReleaseAuthorizationStatePort for MemoryAuthorizationStore {
        async fn load(&self) -> Result<Option<ReleaseAuthorizationState>, NodError> {
            Ok(self.state.lock().unwrap().clone())
        }
        async fn save(&self, state: &ReleaseAuthorizationState) -> Result<(), NodError> {
            if self
                .fail_next_save
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(NodError::internal("injected authorization store failure"));
            }
            *self.state.lock().unwrap() = Some(state.clone());
            Ok(())
        }
    }

    fn permit_by(
        authority: &NodeKeypair,
        permit_id: &str,
        sequence: u64,
        authority_epoch: u64,
        nonce: u8,
        issued_at: u64,
        expires_at: u64,
    ) -> GitOpsPermit {
        let mut permit = GitOpsPermit {
            permit_id: permit_id.into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "web-1".into(),
            action: GitOpsPullAction::Switch,
            expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-test"),
            expected_closure_digest: "b".repeat(64),
            store_sources: vec![StoreClosureSource {
                node_id: authority.node_id(),
                source_ticket: "nod-iroh:v1:ticket".into(),
            }],
            release_authorization: None,
            authority_epoch,
            sequence,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(issued_at),
            expires_at: from_unix_secs(expires_at),
            nonce: Nonce::from_bytes([nonce; 32]),
            signer: authority.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        permit.sign(authority).unwrap();
        permit
    }

    fn pull_service(
        anchors: Vec<NodeId>,
        actions: Vec<GitOpsPullAction>,
    ) -> (
        RemoteSecurityService,
        Arc<MemoryPermitStore>,
        Arc<RecordingAudit>,
    ) {
        let authority = AuthorityConfig {
            kind: AuthorityKind::LocalGitops,
            coordinator_node_id: None,
            tenant: None,
            authorization_keys: Vec::new(),
            max_validity_days: None,
        };
        let (service, _, audit) = service(anchors, Some(authority));
        let store = Arc::new(MemoryPermitStore::new());
        let runtime = PullPermitRuntime::new(store.clone(), "web-1", actions);
        (service.with_pull_permits(runtime), store, audit)
    }

    #[tokio::test]
    async fn pull_permit_is_verified_queued_and_duplicate_nonce_stale_rejected() {
        let authority = NodeKeypair::from_secret_bytes([60; 32]);
        let (service, store, audit) = pull_service(
            vec![authority.node_id()],
            vec![GitOpsPullAction::Switch, GitOpsPullAction::Rollback],
        );
        let now = from_unix_secs(1_700_000_010);
        let permit = permit_by(&authority, "p-1", 1, 1, 1, 1_700_000_000, 1_700_000_300);
        let ack = service
            .accept_gitops_permit(&permit, Some(authority.node_id()), now)
            .await
            .unwrap();
        assert!(ack.accepted && ack.queued);
        assert_eq!(ack.permit_id, "p-1");
        {
            let state = store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.authority_epoch, 1);
            assert_eq!(state.last_sequence, 1);
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].permit_id, "p-1");
        }
        assert!(audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::pull()));

        // Exact duplicate is rejected without mutating the queue.
        let duplicate = service
            .accept_gitops_permit(&permit, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(duplicate, NodError::GitOps { ref code, .. } if code == "gitops.permit_duplicate"),
            "{duplicate:?}"
        );
        assert_eq!(
            store.state.lock().unwrap().as_ref().unwrap().pending.len(),
            1
        );

        // A new permit reusing the nonce is a replay and is not queued.
        let replay = permit_by(&authority, "p-2", 2, 1, 1, 1_700_000_000, 1_700_000_300);
        let error = service
            .accept_gitops_permit(&replay, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Policy { ref code, .. } if code == "policy.replay"),
            "{error:?}"
        );
        assert_eq!(
            store.state.lock().unwrap().as_ref().unwrap().pending.len(),
            1
        );

        // Sequence and epoch are monotonic; stale permits are refused.
        let next = permit_by(&authority, "p-3", 2, 1, 2, 1_700_000_000, 1_700_000_300);
        service
            .accept_gitops_permit(&next, Some(authority.node_id()), now)
            .await
            .unwrap();
        let epoch_two = permit_by(&authority, "p-4", 3, 2, 3, 1_700_000_000, 1_700_000_300);
        service
            .accept_gitops_permit(&epoch_two, Some(authority.node_id()), now)
            .await
            .unwrap();
        {
            let state = store.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.authority_epoch, 2);
            assert_eq!(state.last_sequence, 3);
            assert_eq!(
                state.pending.len(),
                1,
                "older epoch pending permits are superseded"
            );
            assert_eq!(state.pending[0].permit_id, "p-4");
        }
        let stale_epoch = permit_by(&authority, "p-5", 4, 1, 4, 1_700_000_000, 1_700_000_300);
        let error = service
            .accept_gitops_permit(&stale_epoch, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_stale_epoch")
        );
        let stale_sequence = permit_by(&authority, "p-6", 3, 2, 5, 1_700_000_000, 1_700_000_300);
        let error = service
            .accept_gitops_permit(&stale_sequence, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_stale_sequence")
        );
    }

    #[tokio::test]
    async fn pull_permit_rejects_bad_signature_binding_target_expiry_and_signer() {
        let authority = NodeKeypair::from_secret_bytes([61; 32]);
        let other = NodeKeypair::from_secret_bytes([62; 32]);
        let (service, store, _) = pull_service(
            vec![authority.node_id(), other.node_id()],
            vec![GitOpsPullAction::Switch],
        );
        let now = from_unix_secs(1_700_000_010);

        let mut bad = permit_by(&authority, "p-bad", 1, 1, 1, 1_700_000_000, 1_700_000_300);
        bad.signature = Signature::from_bytes([9; 64]);
        let error = service
            .accept_gitops_permit(&bad, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_signature")
        );

        let mut expired = permit_by(&authority, "p-exp", 1, 1, 2, 1_700_000_000, 1_700_000_005);
        expired.expires_at = from_unix_secs(1_700_000_005);
        // Re-sign after changing expiry.
        expired.sign(&authority).unwrap();
        let error = service
            .accept_gitops_permit(&expired, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_expired")
        );

        let mut wrong_target = permit_by(
            &authority,
            "p-target",
            1,
            1,
            3,
            1_700_000_000,
            1_700_000_300,
        );
        wrong_target.target_host = "web-2".into();
        wrong_target.sign(&authority).unwrap();
        let error = service
            .accept_gitops_permit(&wrong_target, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_target_mismatch")
        );

        let mut wrong_tenant = permit_by(
            &authority,
            "p-tenant",
            1,
            1,
            4,
            1_700_000_000,
            1_700_000_300,
        );
        wrong_tenant.tenant = Some("other".into());
        wrong_tenant.sign(&authority).unwrap();
        let error = service
            .accept_gitops_permit(&wrong_tenant, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_binding")
        );

        let unauthorized = permit_by(&other, "p-signer", 1, 1, 5, 1_700_000_000, 1_700_000_300);
        // Restrict anchors so `other` is not a valid authority signer.
        let (restricted, _, _) =
            pull_service(vec![authority.node_id()], vec![GitOpsPullAction::Switch]);
        let error = restricted
            .accept_gitops_permit(&unauthorized, None, now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_signer")
        );

        let mut rollback = permit_by(
            &authority,
            "p-action",
            1,
            1,
            6,
            1_700_000_000,
            1_700_000_300,
        );
        rollback.action = GitOpsPullAction::Rollback;
        rollback.expected_closure = String::new();
        rollback.store_sources.clear();
        rollback.expected_closure_digest.clear();
        rollback.sign(&authority).unwrap();
        let error = service
            .accept_gitops_permit(&rollback, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_action_not_allowed")
        );

        assert!(
            store.state.lock().unwrap().is_none(),
            "rejected permits never enter the queue"
        );
    }

    const CUSTOMER_CLOSURE: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-test";
    const CUSTOMER_CLOSURE_B: &str = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-old";
    const CUSTOMER_DIGEST: &str =
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const CUSTOMER_DIGEST_B: &str =
        "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

    struct CustomerFixture {
        service: RemoteSecurityService,
        permits: Arc<MemoryPermitStore>,
        authorizations: Arc<MemoryAuthorizationStore>,
        audit: Arc<RecordingAudit>,
        coordinator: NodeKeypair,
        primary: NodeKeypair,
        backup: NodeKeypair,
        local: NodeKeypair,
    }

    fn customer_fixture() -> CustomerFixture {
        let coordinator = NodeKeypair::from_secret_bytes([70; 32]);
        let primary = NodeKeypair::from_secret_bytes([71; 32]);
        let backup = NodeKeypair::from_secret_bytes([72; 32]);
        let local = NodeKeypair::from_secret_bytes([73; 32]);
        let mut config = NodeConfig::default();
        config.trust.tenant = Some("acme".into());
        config.trust.trust_domain = Some("default".into());
        config.identity.node_id = Some(local.node_id().to_hex());
        config.authority = Some(AuthorityConfig {
            kind: AuthorityKind::CustomerHeld,
            coordinator_node_id: Some(coordinator.node_id().to_hex()),
            tenant: None,
            authorization_keys: vec![primary.node_id().to_hex(), backup.node_id().to_hex()],
            max_validity_days: Some(30),
        });
        let audit_store = Arc::new(RecordingAudit {
            entries: Mutex::new(Vec::new()),
            seq: AtomicUsize::new(0),
            fail_next_record: std::sync::atomic::AtomicBool::new(false),
        });
        let audit = Arc::new(AuditService::new(audit_store.clone()));
        let service = RemoteSecurityService::new(
            Arc::new(MemoryIdentity::new(identity_state(&[]))),
            Arc::new(MemoryAuthority::new()),
            Arc::new(MemoryAssertions::new()),
            Arc::new(MemoryPolicies::default()),
            Some(audit),
            &config,
        )
        .unwrap();
        let permits = Arc::new(MemoryPermitStore::new());
        let authorizations = Arc::new(MemoryAuthorizationStore::new());
        let runtime = PullPermitRuntime::new(
            permits.clone(),
            "web-1",
            vec![
                GitOpsPullAction::Switch,
                GitOpsPullAction::Test,
                GitOpsPullAction::Boot,
            ],
        );
        runtime.bind_release_authorization(Arc::new(ReleaseAuthorizationService::new(
            authorizations.clone(),
            "web-1",
        )));
        CustomerFixture {
            service: service.with_pull_permits(runtime),
            permits,
            authorizations,
            audit: audit_store,
            coordinator,
            primary,
            backup,
            local,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn customer_authorization(
        signer: &NodeKeypair,
        release: u64,
        target_host: &str,
        closure: &str,
        digest: &str,
        actions: Vec<GitOpsPullAction>,
        issued_at: i64,
        expires_at: i64,
        tenant: Option<&str>,
    ) -> ReleaseAuthorization {
        let mut authorization = ReleaseAuthorization {
            schema_version: 1,
            authorization_id: format!("auth-{release}-{closure}"),
            nonce: Nonce::from_bytes([release as u8; 32]),
            release,
            revision: "abc".into(),
            tenant: tenant.map(str::to_string),
            trust_domain: Some("default".into()),
            entries: vec![AuthorizationEntry {
                target_host: target_host.into(),
                closure: closure.into(),
                closure_digest: digest.into(),
            }],
            actions,
            issued_at: from_unix_secs(issued_at as u64),
            expires_at: from_unix_secs(expires_at as u64),
            signatures: Vec::new(),
        };
        authorization.sign(signer).unwrap();
        authorization
    }

    #[allow(clippy::too_many_arguments)]
    fn customer_permit(
        coordinator: &NodeKeypair,
        authorization: Option<ReleaseAuthorization>,
        permit_id: &str,
        sequence: u64,
        epoch: u64,
        nonce: u8,
        action: GitOpsPullAction,
        closure: &str,
        digest: &str,
        issued_at: i64,
        expires_at: i64,
    ) -> GitOpsPermit {
        let mut permit = GitOpsPermit {
            permit_id: permit_id.into(),
            plan_hash: "sha256:plan".into(),
            revision: "abc".into(),
            target_host: "web-1".into(),
            action,
            expected_closure: closure.into(),
            expected_closure_digest: digest.into(),
            store_sources: vec![StoreClosureSource {
                node_id: coordinator.node_id(),
                source_ticket: "nod-iroh:v1:ticket".into(),
            }],
            release_authorization: authorization,
            authority_epoch: epoch,
            sequence,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(issued_at as u64),
            expires_at: from_unix_secs(expires_at as u64),
            nonce: Nonce::from_bytes([nonce; 32]),
            signer: coordinator.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        permit.sign(coordinator).unwrap();
        permit
    }

    fn error_code(error: &NodError) -> String {
        match error {
            NodError::Authorization { code, .. }
            | NodError::GitOps { code, .. }
            | NodError::Capability { code, .. }
            | NodError::Policy { code, .. } => code.clone(),
            other => format!("{other:?}"),
        }
    }

    const CUSTOMER_BASE: i64 = 1_700_000_000;
    const CUSTOMER_TTL: i64 = 30 * 86_400;

    #[tokio::test]
    async fn customer_held_permit_acceptance_verifies_every_step_and_maps_codes() {
        let fixture = customer_fixture();
        let now = from_unix_secs((CUSTOMER_BASE + 10) as u64);
        let auth = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );

        // Rollback refused before even a valid authorization.
        let rollback = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-rollback",
            1,
            1,
            1,
            GitOpsPullAction::Rollback,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&rollback, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.rollback_refused");

        // Missing authorization.
        let missing = customer_permit(
            &fixture.coordinator,
            None,
            "p-missing",
            1,
            1,
            2,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&missing, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.missing");

        // Permit signature/expiry checks.
        let mut bad_permit = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-bad",
            1,
            1,
            3,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        bad_permit.permit_id = "p-tampered".into();
        bad_permit.sign(&fixture.coordinator).unwrap();
        bad_permit.plan_hash = "sha256:tampered".into();
        let error = fixture
            .service
            .accept_gitops_permit(&bad_permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "gitops.permit_signature");

        // Authorization signature/signer/version/algorithm failures.
        let mut tampered_auth = auth.clone();
        tampered_auth.revision = "changed".into();
        let permit = customer_permit(
            &fixture.coordinator,
            Some(tampered_auth),
            "p-auth-sig",
            1,
            1,
            4,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.signature_invalid");

        let other = NodeKeypair::from_secret_bytes([74; 32]);
        let unauthorized = customer_authorization(
            &other,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(unauthorized),
            "p-unauth",
            1,
            1,
            5,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.signer_unauthorized");

        let mut bad_version = auth.clone();
        bad_version.schema_version = 2;
        let permit = customer_permit(
            &fixture.coordinator,
            Some(bad_version),
            "p-version",
            1,
            1,
            6,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.unsupported_version");

        let mut bad_algorithm = auth.clone();
        bad_algorithm.signatures[0].algorithm = "p256".into();
        let permit = customer_permit(
            &fixture.coordinator,
            Some(bad_algorithm),
            "p-alg",
            1,
            1,
            7,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let error = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.unsupported_algorithm");

        // Binding/time/entry failures.
        let wrong_binding = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("other"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(wrong_binding),
            "p-bind",
            1,
            1,
            8,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.binding_mismatch"
        );
        let expired = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE - 2 * 86_400,
            CUSTOMER_BASE - 86_400,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(expired),
            "p-exp",
            1,
            1,
            9,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.expired"
        );
        let over_cap = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL + 1,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(over_cap),
            "p-cap",
            1,
            1,
            10,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.validity_exceeded"
        );
        let wrong_target = customer_authorization(
            &fixture.primary,
            1,
            "web-2",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(wrong_target),
            "p-target",
            1,
            1,
            11,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.target_mismatch"
        );
        let wrong_closure = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE_B,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(wrong_closure),
            "p-closure",
            1,
            1,
            12,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.closure_mismatch"
        );
        let wrong_digest = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST_B,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(wrong_digest),
            "p-digest",
            1,
            1,
            13,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.digest_mismatch"
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-action",
            1,
            1,
            14,
            GitOpsPullAction::Test,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.action_not_allowed"
        );

        // Valid acceptance: authorization state persisted before stripped permit queue.
        let permit = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-1",
            1,
            1,
            20,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        let ack = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap();
        assert!(ack.accepted && ack.queued);
        {
            let state = fixture.permits.state.lock().unwrap().clone().unwrap();
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].permit_id, "p-1");
            assert!(state.pending[0].release_authorization.is_none());
        }
        {
            let state = fixture
                .authorizations
                .state
                .lock()
                .unwrap()
                .clone()
                .unwrap();
            assert_eq!(state.highest_release, 1);
            assert_eq!(state.queued.len(), 1);
            assert_eq!(state.queued[0].permit_id, "p-1");
        }
        assert!(fixture
            .audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::authorization()));
        assert!(fixture
            .audit
            .entries
            .lock()
            .unwrap()
            .iter()
            .any(|entry| entry.operation == AuditOperation::pull()));

        // Equal release same binding (new permit) is accepted; backup key works.
        let backup_auth = customer_authorization(
            &fixture.backup,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let equal = customer_permit(
            &fixture.coordinator,
            Some(backup_auth),
            "p-2",
            2,
            1,
            21,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        fixture
            .service
            .accept_gitops_permit(&equal, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap();

        // Equal release conflicting binding fails.
        let conflict = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE_B,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(conflict),
            "p-conflict",
            3,
            1,
            22,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE_B,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.release_conflict"
        );

        // Advance release 2 pointing at an older closure is accepted.
        let release_two = customer_authorization(
            &fixture.primary,
            2,
            "web-1",
            CUSTOMER_CLOSURE_B,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let advance = customer_permit(
            &fixture.coordinator,
            Some(release_two),
            "p-3",
            4,
            1,
            23,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE_B,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        fixture
            .service
            .accept_gitops_permit(&advance, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap();

        // Replaying release 1 after release 2 is a downgrade.
        let downgrade = customer_permit(
            &fixture.coordinator,
            Some(auth),
            "p-4",
            5,
            1,
            24,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .accept_gitops_permit(&downgrade, Some(fixture.coordinator.node_id()), now)
                    .await
                    .unwrap_err()
            ),
            "authorization.release_downgrade"
        );
    }

    #[tokio::test]
    async fn customer_held_permit_crash_points_leave_resumable_state() {
        // Crash after step 2 (authorization state written, permit queue save fails).
        let fixture = customer_fixture();
        let now = from_unix_secs((CUSTOMER_BASE + 10) as u64);
        let auth = customer_authorization(
            &fixture.primary,
            1,
            "web-1",
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            vec![GitOpsPullAction::Switch],
            CUSTOMER_BASE,
            CUSTOMER_BASE + CUSTOMER_TTL,
            Some("acme"),
        );
        let permit = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-1",
            1,
            1,
            30,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        fixture
            .permits
            .fail_next_save
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .is_err());
        assert!(fixture.permits.state.lock().unwrap().is_none());
        {
            let state = fixture
                .authorizations
                .state
                .lock()
                .unwrap()
                .clone()
                .unwrap();
            assert_eq!(state.highest_release, 1);
            assert_eq!(state.queued.len(), 1);
        }
        // Resending with a fresh permit nonce succeeds because the permit queue
        // was never written and the stale queued authorization is pruned.
        let retry = customer_permit(
            &fixture.coordinator,
            Some(auth.clone()),
            "p-1-retry",
            1,
            1,
            32,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        fixture
            .service
            .accept_gitops_permit(&retry, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap();
        {
            let state = fixture.permits.state.lock().unwrap();
            let state = state.as_ref().unwrap();
            assert_eq!(state.pending.len(), 1);
            assert_eq!(state.pending[0].permit_id, "p-1-retry");
        }
        {
            let state = fixture.authorizations.state.lock().unwrap();
            let state = state.as_ref().unwrap();
            assert_eq!(state.queued.len(), 1);
            assert_eq!(state.queued[0].permit_id, "p-1-retry");
        }

        // Crash after step 3 (both writes done, audit/ack fails).
        let fixture = customer_fixture();
        let permit = customer_permit(
            &fixture.coordinator,
            Some(auth),
            "p-1",
            1,
            1,
            31,
            GitOpsPullAction::Switch,
            CUSTOMER_CLOSURE,
            CUSTOMER_DIGEST,
            CUSTOMER_BASE,
            CUSTOMER_BASE + 300,
        );
        fixture
            .audit
            .fail_next_record
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .is_err());
        assert_eq!(
            fixture
                .permits
                .state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .pending
                .len(),
            1
        );
        assert_eq!(
            fixture
                .authorizations
                .state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .queued
                .len(),
            1
        );
        // Same permit resend reports duplicate (queue already holds it).
        let duplicate = fixture
            .service
            .accept_gitops_permit(&permit, Some(fixture.coordinator.node_id()), now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&duplicate), "gitops.permit_duplicate");
    }

    #[tokio::test]
    async fn customer_held_delivery_peer_read_only_and_governance_signers() {
        let fixture = customer_fixture();
        let now = from_unix_secs((CUSTOMER_BASE + 10) as u64);

        // Delivery peer admission; enrollment-limited sessions refused.
        assert_eq!(
            fixture
                .service
                .verify_peer_handshake_admission(
                    fixture.coordinator.node_id(),
                    Some("acme"),
                    Some("default"),
                    &["capabilities-v1".into()],
                    now,
                )
                .unwrap(),
            PeerAdmission::DeliveryPeer
        );
        let stranger = NodeKeypair::from_secret_bytes([75; 32]);
        let refused = fixture
            .service
            .verify_peer_handshake_admission(
                stranger.node_id(),
                Some("acme"),
                Some("default"),
                &["capabilities-v1".into(), REMOTE_ENROLLMENT_FEATURE.into()],
                now,
            )
            .unwrap();
        assert!(matches!(refused, PeerAdmission::Refused(_)));
        assert!(fixture
            .service
            .verify_peer_handshake_admission(
                fixture.coordinator.node_id(),
                Some("other"),
                Some("default"),
                &[],
                now,
            )
            .is_err());

        // Read-only operation request signed by the delivery peer with an explicit policy grant.
        let allow = policy_for(
            &[&format!("node:{}", fixture.coordinator.node_id())],
            "exec.status",
            PolicyEffect::Allow,
        );
        let mut request = signed_request(
            &fixture.coordinator,
            vec![Principal::node(
                fixture.coordinator.node_id(),
                Some("acme".into()),
            )],
            "exec.status",
            None,
        );
        request.issued_at = from_unix_secs(CUSTOMER_BASE as u64);
        request.deadline = from_unix_secs((CUSTOMER_BASE + 300) as u64);
        request.sign(&fixture.coordinator).unwrap();
        fixture
            .service
            .authorize_signed_request(
                &request,
                Some(&allow),
                Some(fixture.coordinator.node_id()),
                now,
            )
            .await
            .unwrap();
        let no_policy = fixture
            .service
            .authorize_signed_request(
                &request,
                None,
                Some(fixture.coordinator.node_id()),
                from_unix_secs((CUSTOMER_BASE + 11) as u64),
            )
            .await
            .unwrap_err();
        assert_eq!(error_code(&no_policy), "policy.denied");
        let mut closed = request.clone();
        closed.capability = NodeCapabilityId::parse("exec.activate").unwrap();
        closed.nonce = Nonce::from_bytes([50; 32]);
        closed.sign(&fixture.coordinator).unwrap();
        let closed_error = fixture
            .service
            .authorize_signed_request(
                &closed,
                Some(&allow),
                Some(fixture.coordinator.node_id()),
                now,
            )
            .await
            .unwrap_err();
        assert_eq!(
            error_code(&closed_error),
            "authorization.remote_path_closed"
        );

        // Policy update signed by an authorization key is accepted; coordinator is refused.
        let policy_doc =
            PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n").unwrap();
        let mut layer = SignedPolicyLayer {
            version: 1,
            policy: policy_doc,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(CUSTOMER_BASE as u64),
            expires_at: from_unix_secs((CUSTOMER_BASE + 600) as u64),
            nonce: Nonce::from_bytes([60; 32]),
            signer: fixture.primary.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        layer.sign(&fixture.primary).unwrap();
        fixture
            .service
            .apply_policy_update(&layer, now)
            .await
            .unwrap();
        let mut policy_by_coordinator = layer.clone();
        policy_by_coordinator.version = 2;
        policy_by_coordinator.nonce = Nonce::from_bytes([61; 32]);
        policy_by_coordinator.signer = fixture.coordinator.node_id();
        policy_by_coordinator.sign(&fixture.coordinator).unwrap();
        assert_eq!(
            error_code(
                &fixture
                    .service
                    .apply_policy_update(&policy_by_coordinator, now)
                    .await
                    .unwrap_err()
            ),
            "authorization.signer_unauthorized"
        );

        // Trust update signed by an authorization key is accepted; overlaps refused.
        let anchor = NodeKeypair::from_secret_bytes([76; 32]);
        let mut update = TrustUpdate {
            version: 1,
            trust_anchors: vec![anchor.node_id()],
            revocation_list_version: None,
            revocation_digest: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: from_unix_secs(CUSTOMER_BASE as u64),
            expires_at: from_unix_secs((CUSTOMER_BASE + 600) as u64),
            nonce: Nonce::from_bytes([62; 32]),
            signer: fixture.primary.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        update.sign(&fixture.primary).unwrap();
        fixture
            .service
            .apply_trust_update(&update, now)
            .await
            .unwrap();
        for (index, forbidden) in [
            fixture.coordinator.node_id(),
            fixture.backup.node_id(),
            fixture.local.node_id(),
        ]
        .into_iter()
        .enumerate()
        {
            let mut bad = update.clone();
            bad.version = 2 + index as u64;
            bad.trust_anchors = vec![anchor.node_id(), forbidden];
            bad.nonce = Nonce::from_bytes([63 + index as u8; 32]);
            bad.sign(&fixture.primary).unwrap();
            let error = fixture
                .service
                .apply_trust_update(&bad, now)
                .await
                .unwrap_err();
            assert_eq!(error_code(&error), "authorization.invalid");
        }
        let mut bad_signer = update.clone();
        bad_signer.version = 10;
        bad_signer.nonce = Nonce::from_bytes([70; 32]);
        bad_signer.signer = anchor.node_id();
        bad_signer.sign(&anchor).unwrap();
        let error = fixture
            .service
            .apply_trust_update(&bad_signer, now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.signer_unauthorized");

        // Revocation list issuer must be an authorization key.
        let target = NodeKeypair::from_secret_bytes([77; 32]);
        let mut revocation = RevocationList {
            version: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issuer: fixture.backup.node_id(),
            issued_at: from_unix_secs(CUSTOMER_BASE as u64),
            expires_at: from_unix_secs((CUSTOMER_BASE + 600) as u64),
            entries: vec![RevocationEntry {
                node_id: target.node_id(),
                revoked_at: from_unix_secs(CUSTOMER_BASE as u64),
                grace_until: None,
                reason: "test".into(),
            }],
            signature: Signature::from_bytes([0; 64]),
        };
        revocation.sign(&fixture.backup).unwrap();
        fixture
            .service
            .apply_revocation_list(&revocation, now)
            .await
            .unwrap();
        let mut bad_revocation = revocation.clone();
        bad_revocation.version = 2;
        bad_revocation.issuer = anchor.node_id();
        bad_revocation.sign(&anchor).unwrap();
        let error = fixture
            .service
            .apply_revocation_list(&bad_revocation, now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.signer_unauthorized");

        // Desired-state updates are recorded only from the delivery coordinator.
        let mut desired = DesiredStateUpdate {
            version: 1,
            authority_epoch: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            revision: "rev-1".into(),
            desired_state: serde_json::json!({ "resources": [] }),
            issued_at: from_unix_secs(CUSTOMER_BASE as u64),
            expires_at: from_unix_secs((CUSTOMER_BASE + 600) as u64),
            nonce: Nonce::from_bytes([80; 32]),
            signer: fixture.coordinator.node_id(),
            signature: Signature::from_bytes([0; 64]),
        };
        desired.sign(&fixture.coordinator).unwrap();
        fixture
            .service
            .apply_desired_state(&desired, now)
            .await
            .unwrap();
        let mut from_auth_key = desired.clone();
        from_auth_key.version = 2;
        from_auth_key.nonce = Nonce::from_bytes([81; 32]);
        from_auth_key.signer = fixture.primary.node_id();
        from_auth_key.sign(&fixture.primary).unwrap();
        let error = fixture
            .service
            .apply_desired_state(&from_auth_key, now)
            .await
            .unwrap_err();
        assert_eq!(error_code(&error), "authorization.signer_unauthorized");
    }

    #[tokio::test]
    async fn pull_permit_requires_configured_runtime_and_authenticated_peer() {
        let authority = NodeKeypair::from_secret_bytes([63; 32]);
        let peer = NodeKeypair::from_secret_bytes([64; 32]);
        let authority_config = AuthorityConfig {
            kind: AuthorityKind::LocalGitops,
            coordinator_node_id: None,
            tenant: None,
            authorization_keys: Vec::new(),
            max_validity_days: None,
        };
        let (service, _, _) = service(
            vec![authority.node_id(), peer.node_id()],
            Some(authority_config),
        );
        let permit = permit_by(&authority, "p-1", 1, 1, 1, 1_700_000_000, 1_700_000_300);
        let now = from_unix_secs(1_700_000_010);
        let error = service
            .accept_gitops_permit(&permit, Some(authority.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.pull_not_configured")
        );

        let (service, _, _) = pull_service(
            vec![authority.node_id(), peer.node_id()],
            vec![GitOpsPullAction::Switch],
        );
        let error = service
            .accept_gitops_permit(&permit, Some(peer.node_id()), now)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::GitOps { ref code, .. } if code == "gitops.permit_signer")
        );
    }
}
