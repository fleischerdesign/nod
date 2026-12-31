//! Enrollment persistence, admission and protocol-handler ports.

use async_trait::async_trait;

use crate::enrollment::{
    EnrollmentError, EnrollmentRegistryDocument, EnrollmentRequestV1, EnrollmentResponseV1,
};
use crate::errors::NodError;
use crate::identity::NodeId;
use crate::time::Timestamp;

/// Registry admission state for one node key (read-only view, no writes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateState {
    /// Device is active in the coordinator registry.
    Active,
    /// Device is pending operator acceptance.
    Pending,
    /// Device enrollment was rejected.
    Rejected,
    /// Pending device expired.
    Expired,
    /// Device key was revoked/replaced.
    Revoked,
    /// Key is not present in the coordinator registry.
    Unknown,
}

/// Read-only coordinator registry gate used during handshake admission and
/// signer lifecycle checks.
pub trait EnrollmentGatePort: Send + Sync {
    /// Returns the registry admission state for `node_id`.
    fn admission(&self, node_id: &NodeId) -> GateState;
}

/// Failure returned by the enrollment protocol handler, optionally carrying a
/// retry-after hint for rate limiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollmentProtocolError {
    /// Stable typed error.
    pub error: EnrollmentError,
    /// Retry-after seconds hint, when applicable.
    pub retry_after_secs: Option<u64>,
}

impl EnrollmentProtocolError {
    /// Builds a protocol failure without a retry hint.
    pub fn new(error: EnrollmentError) -> Self {
        Self {
            error,
            retry_after_secs: None,
        }
    }

    /// Builds a protocol failure with a retry-after hint.
    pub fn with_retry_after(error: EnrollmentError, retry_after_secs: u64) -> Self {
        Self {
            error,
            retry_after_secs: Some(retry_after_secs),
        }
    }
}

impl From<EnrollmentError> for EnrollmentProtocolError {
    fn from(error: EnrollmentError) -> Self {
        Self::new(error)
    }
}

/// Protocol handler bound into the node protocol server.
#[async_trait]
pub trait EnrollmentProtocolHandlerPort: Send + Sync {
    /// Handles one enrollment request on a limited (or full retry) session.
    async fn handle_enrollment(
        &self,
        request: EnrollmentRequestV1,
        session_node_id: NodeId,
        now: Timestamp,
    ) -> Result<EnrollmentResponseV1, EnrollmentProtocolError>;

    /// Handles an enrollment request on a full session: idempotent retry for
    /// an existing `(token_id, node_id)` use only; never consumes a new use.
    async fn handle_enrollment_retry(
        &self,
        request: EnrollmentRequestV1,
        session_node_id: NodeId,
        now: Timestamp,
    ) -> Result<EnrollmentResponseV1, EnrollmentProtocolError>;
}

/// Persistence port for the coordinator enrollment registry document.
pub trait EnrollmentRegistryStorePort: Send + Sync + std::fmt::Debug {
    /// Loads the registry document (initializing an empty one when absent).
    /// Malformed documents, unsupported versions or binding mismatches fail
    /// closed with `enrollment.invalid_state` and are never overwritten.
    fn load(&self) -> Result<EnrollmentRegistryDocument, NodError>;

    /// Runs `operation` under the exclusive registry lock with load/validate
    /// and atomic save/fsync/rename when the document changed.
    fn transact(
        &self,
        operation: &mut dyn FnMut(&mut EnrollmentRegistryDocument) -> Result<(), NodError>,
    ) -> Result<(), NodError>;
}
