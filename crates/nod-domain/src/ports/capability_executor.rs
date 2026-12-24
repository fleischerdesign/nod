//! Capability execution ports used by the capability router, local UDS API
//! and node protocol handlers.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::capability::{NodeCapabilityId, NodeDescriptor};
use crate::errors::NodError;
use crate::event::{EventCursor, EventsPage};
use crate::host::NodePeer;
use crate::identity::NodeId;
use crate::permit::{GitOpsPermit, GitOpsPermitAck};
use crate::time::Timestamp;
use crate::trust::{ApprovalAssertion, DelegationGrant, Principal};

/// One transport-neutral capability invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityRequest {
    /// Unique operation id.
    pub operation_id: String,
    /// Caller idempotency key.
    pub idempotency_key: String,
    /// Required capability.
    pub capability: NodeCapabilityId,
    /// Optional advertised capability descriptor version.
    pub capability_version: Option<String>,
    /// Target host/fleet.
    pub target: String,
    /// Operation arguments (catalog/JSON-compatible).
    pub arguments: Value,
    /// Actor chain from authority to requester.
    pub actor_chain: Vec<Principal>,
    /// Optional plan hash.
    pub plan_hash: Option<String>,
    /// Optional delegation grant attached to the signed request.
    pub delegation_grant: Option<DelegationGrant>,
    /// Optional verified approval assertion attached to the signed request.
    pub approval_assertion: Option<ApprovalAssertion>,
    /// Optional authority epoch attached to the signed request.
    pub authority_epoch: Option<u64>,
    /// Request deadline.
    pub deadline: Option<Timestamp>,
    /// Authenticated peer node id, when the request arrived over the node protocol.
    pub peer: Option<NodeId>,
}

impl CapabilityRequest {
    /// Builds a request with a generated operation id and idempotency key.
    pub fn new(capability: NodeCapabilityId, target: impl Into<String>, arguments: Value) -> Self {
        let operation_id = uuid::Uuid::new_v4().to_string();
        Self {
            idempotency_key: operation_id.clone(),
            operation_id,
            capability,
            capability_version: None,
            target: target.into(),
            arguments,
            actor_chain: Vec::new(),
            plan_hash: None,
            delegation_grant: None,
            approval_assertion: None,
            authority_epoch: None,
            deadline: None,
            peer: None,
        }
    }

    /// Sets the caller idempotency key.
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = key.into();
        self
    }

    /// Sets the expected capability version.
    pub fn with_capability_version(mut self, version: Option<String>) -> Self {
        self.capability_version = version;
        self
    }

    /// Sets the actor chain.
    pub fn with_actor_chain(mut self, chain: Vec<Principal>) -> Self {
        self.actor_chain = chain;
        self
    }

    /// Sets the plan hash.
    pub fn with_plan_hash(mut self, plan_hash: Option<String>) -> Self {
        self.plan_hash = plan_hash;
        self
    }

    /// Sets the delegation grant.
    pub fn with_delegation_grant(mut self, grant: Option<DelegationGrant>) -> Self {
        self.delegation_grant = grant;
        self
    }

    /// Sets the verified approval assertion.
    pub fn with_approval_assertion(mut self, assertion: Option<ApprovalAssertion>) -> Self {
        self.approval_assertion = assertion;
        self
    }

    /// Sets the authority epoch.
    pub fn with_authority_epoch(mut self, epoch: Option<u64>) -> Self {
        self.authority_epoch = epoch;
        self
    }

    /// Sets the request deadline.
    pub fn with_deadline(mut self, deadline: Option<Timestamp>) -> Self {
        self.deadline = deadline;
        self
    }

    /// Sets the authenticated peer node id.
    pub fn with_peer(mut self, peer: Option<NodeId>) -> Self {
        self.peer = peer;
        self
    }
}

/// Result of one capability invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilityResult {
    /// Result payload.
    pub result: Value,
    /// Wall-clock duration in milliseconds, when measured.
    pub duration_ms: Option<u64>,
}

/// Progress callback for long-running capability operations.
pub type CapabilityProgressCallback = Arc<dyn Fn(&str, Option<&str>, Option<u8>) + Send + Sync>;

/// Executes local node capabilities behind the capability registry.
#[async_trait]
pub trait CapabilityExecutorPort: Send + Sync {
    /// Executes one capability request locally.
    async fn execute_capability(
        &self,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError>;

    /// The effective descriptor advertised by this executor.
    fn descriptor(&self) -> NodeDescriptor;
}

/// Local event journal query used by the `exec.events` capability.
pub trait NodeEventQueryPort: Send + Sync {
    /// Reads a page of sequenced event records.
    fn read_events(
        &self,
        after: Option<EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, NodError>;
}

/// Transport-neutral client port to a remote node peer.
#[async_trait]
pub trait RemoteNodePort: Send + Sync {
    /// Executes a capability on `peer` over the node protocol.
    async fn execute_capability(
        &self,
        peer: &NodePeer,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError>;

    /// Reads the peer's advertised node descriptor through a handshake.
    async fn descriptor(&self, peer: &NodePeer) -> Result<NodeDescriptor, NodError>;

    /// Sends one signed pull permit and waits for its acknowledgement.
    ///
    /// Transports that do not implement `gitops-permit-v1` fail closed with a
    /// typed capability error before any target side effect.
    async fn send_gitops_permit(
        &self,
        peer: &NodePeer,
        permit: GitOpsPermit,
    ) -> Result<GitOpsPermitAck, NodError> {
        let _ = (peer, permit);
        Err(NodError::capability(
            "capability.version_mismatch",
            "remote node port does not support protocol feature `gitops-permit-v1`",
        ))
    }
}
