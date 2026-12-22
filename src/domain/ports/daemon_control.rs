//! Typed client port for daemon control and observation.
//!
//! Implemented later by the local UDS client and the SSH bridge client; the
//! application operations depend only on this shape so they remain testable
//! with mocks. Event following is added with the runtime in Phase B.

use async_trait::async_trait;
use thiserror::Error;

use crate::domain::actor::Actor;
use crate::domain::audit::AuditEntry;
use crate::domain::control::{
    EventSubscription, ResolvedDaemonTarget, RuntimeSnapshot, TriggerOutcome,
};
use crate::domain::event::{EventCursor, EventsPage};
use crate::domain::ports::approval_store::{Approval, ApprovalRequest, ApprovalSnapshot};
use crate::domain::ports::audit_store::{AuditInfo, AuditVerifyResult};

/// Typed failures a daemon control client can report.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DaemonControlError {
    /// Daemon is not running or its socket cannot be reached.
    #[error("daemon unavailable: {0}")]
    Unavailable(String),
    /// Daemon is still starting.
    #[error("daemon is starting")]
    Starting,
    /// Daemon is busy with an activity.
    #[error("daemon is busy: {0}")]
    Busy(String),
    /// Daemon is paused.
    #[error("daemon is paused")]
    Paused,
    /// Daemon is draining.
    #[error("daemon is draining")]
    Draining,
    /// Protocol or nod version mismatch.
    #[error("daemon version mismatch: {0}")]
    VersionMismatch(String),
    /// Malformed request/response or handshake ordering violation.
    #[error("daemon protocol error: {0}")]
    ProtocolError(String),
    /// Event cursor is unknown or has rotated out of the journal.
    #[error("event cursor expired: {detail}")]
    CursorExpired {
        /// Human-readable detail.
        detail: String,
        /// Optional structured details (`earliest_cursor`, `latest_cursor`).
        details: Option<serde_json::Value>,
    },
    /// Event subscription fell behind the broadcast ring.
    #[error("event subscription lagged")]
    SubscriptionLagged,
    /// Peer is not authorized for a mutating control method.
    #[error("control request unauthorized: {0}")]
    Unauthorized(String),
    /// Supplied agent token is invalid or revoked.
    #[error("agent token is invalid or revoked: {0}")]
    InvalidToken(String),
    /// Agent token belongs to a different OS user.
    #[error("agent token owner mismatch: {0}")]
    OwnerMismatch(String),
    /// A supplied approval was missing, used, expired or otherwise invalid.
    #[error("approval invalid: {detail} ({reason})")]
    ApprovalInvalid {
        /// Human-readable detail.
        detail: String,
        /// Stable reason slug.
        reason: String,
    },
    /// Policy requires an approval that was not supplied.
    #[error("approval required: {0}")]
    ApprovalRequired(String),
    /// Daemon-backed audit is unavailable.
    #[error("daemon audit unavailable: {0}")]
    AuditUnavailable(String),
    /// Target host not found in the fleet declaration.
    #[error("host not found: {0}")]
    NotFound(String),
    /// Request parameters are invalid.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Reload or configuration failure.
    #[error("configuration error: {0}")]
    Config(String),
    /// Unexpected internal failure.
    #[error("internal error: {0}")]
    Internal(String),
    /// Daemon is busy with a specific activity.
    #[error("daemon is busy with {0}")]
    BusyActivity(String),
}

/// Client port used by CLI and MCP operations.
#[async_trait]
pub trait DaemonControlPort: Send + Sync {
    /// Resolves the effective actor for this peer and optional agent token.
    async fn auth_resolve(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<Actor, DaemonControlError>;

    /// Reads the runtime snapshot.
    async fn status(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<RuntimeSnapshot, DaemonControlError>;

    /// Reads a page of event records.
    async fn events_read(
        &self,
        target: &ResolvedDaemonTarget,
        after: Option<&EventCursor>,
        tail: Option<u32>,
        limit: Option<u32>,
    ) -> Result<EventsPage, DaemonControlError>;

    /// Subscribes to replay and live events from the target.
    async fn events_follow(
        &self,
        target: &ResolvedDaemonTarget,
        after: Option<EventCursor>,
    ) -> Result<EventSubscription, DaemonControlError>;

    /// Triggers a sweep now, or queues it behind the active activity.
    async fn trigger(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<TriggerOutcome, DaemonControlError>;

    /// Pauses new sweeps and provider runs.
    async fn pause(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError>;

    /// Resumes paused scheduling.
    async fn resume(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError>;

    /// Reloads providers and the fleet declaration; returns the provider count.
    async fn reload(&self, target: &ResolvedDaemonTarget) -> Result<u32, DaemonControlError>;

    /// Drains and stops the daemon.
    async fn drain(&self, target: &ResolvedDaemonTarget) -> Result<(), DaemonControlError>;

    /// Creates an approval or approves a pending request by id.
    async fn approval_create(
        &self,
        target: &ResolvedDaemonTarget,
        capability: Option<&str>,
        plan_hash: Option<&str>,
        ttl_secs: Option<u64>,
        request_id: Option<uuid::Uuid>,
    ) -> Result<Approval, DaemonControlError>;

    /// Creates a pending approval request.
    async fn approval_request(
        &self,
        target: &ResolvedDaemonTarget,
        capability: &str,
        plan_hash: Option<&str>,
        reason: &str,
        ttl_secs: Option<u64>,
    ) -> Result<ApprovalRequest, DaemonControlError>;

    /// Lists approvals and pending requests.
    async fn approval_list(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<ApprovalSnapshot, DaemonControlError>;

    /// Consumes an approval for the authenticated requester.
    async fn approval_consume(
        &self,
        target: &ResolvedDaemonTarget,
        approval_id: uuid::Uuid,
        capability: &str,
        plan_hash: Option<&str>,
    ) -> Result<Approval, DaemonControlError>;

    /// Appends a signed audit entry; the daemon assigns actor and timestamp.
    async fn audit_record(
        &self,
        target: &ResolvedDaemonTarget,
        entry: &AuditEntry,
    ) -> Result<AuditEntry, DaemonControlError>;

    /// Lists signed audit entries newest-first.
    async fn audit_list(
        &self,
        target: &ResolvedDaemonTarget,
        host: Option<&str>,
        limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, DaemonControlError>;

    /// Verifies the signed audit log.
    async fn audit_verify(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditVerifyResult, DaemonControlError>;

    /// Returns the daemon audit public key information.
    async fn audit_info(
        &self,
        target: &ResolvedDaemonTarget,
    ) -> Result<AuditInfo, DaemonControlError>;
}
