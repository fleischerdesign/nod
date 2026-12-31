//! Stable enrollment error codes (spec section 10).
//!
//! Every message is a fixed, secret-free string; callers must never attach a
//! token document, signature or nonce to an enrollment error.

use thiserror::Error;

/// Coarse wire/protocol error kind for an enrollment failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentProtocolKind {
    /// Authentication/authorization failure.
    Auth,
    /// Feature/capability negotiation failure.
    Capability,
    /// Conflict or busy.
    Conflict,
    /// Unavailable/rate-limited/capacity.
    Unavailable,
    /// Invariant/internal or storage failure.
    Internal,
}

/// Catalog/API error kind for an enrollment failure (maps to exit codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnrollmentApiKind {
    /// Malformed input.
    InvalidInput,
    /// Authentication/authorization failure.
    Auth,
    /// Service unavailable/capacity.
    Unavailable,
    /// Rate limited.
    RateLimited,
    /// Busy/retry later.
    Busy,
    /// Refused by policy/auth state.
    Refused,
    /// Conflict.
    Conflict,
    /// Internal failure.
    Internal,
    /// Configuration/state failure.
    Config,
    /// Capability/version incompatibility.
    Capability,
    /// Resource not found.
    NotFound,
}

/// Typed remote enrollment failure with one variant per stable code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnrollmentError {
    /// Feature not negotiated / old peer.
    #[error("remote-enrollment-v1 protocol feature was not negotiated")]
    CapabilityVersionMismatch,
    /// Coordinator enrollment not enabled/configured.
    #[error("coordinator enrollment is disabled")]
    Disabled,
    /// Malformed/oversized request or bad fields/display code/label.
    #[error("invalid enrollment request")]
    InvalidRequest,
    /// Token schema version/fields invalid.
    #[error("invalid enrollment token")]
    InvalidToken,
    /// Token signature invalid.
    #[error("enrollment token signature is invalid")]
    TokenSignatureInvalid,
    /// Token coordinator id does not match local coordinator.
    #[error("enrollment token was issued by another coordinator")]
    WrongCoordinator,
    /// Token not valid yet beyond clock skew.
    #[error("enrollment token is not valid yet")]
    TokenNotYetValid,
    /// Token expired (no recoverable recorded use).
    #[error("enrollment token has expired")]
    TokenExpired,
    /// Tenant mismatch.
    #[error("enrollment tenant mismatch")]
    WrongTenant,
    /// Trust-domain mismatch.
    #[error("enrollment trust-domain mismatch")]
    WrongTrustDomain,
    /// Token revoked or pending use cancelled by revoke.
    #[error("enrollment token is revoked")]
    TokenRevoked,
    /// Token id absent from registry.
    #[error("enrollment token is unknown")]
    TokenUnknown,
    /// Token uses consumed by other keys.
    #[error("enrollment token uses are exhausted")]
    TokenExhausted,
    /// Request signature invalid.
    #[error("enrollment request signature is invalid")]
    RequestSignatureInvalid,
    /// Request outside its time window.
    #[error("enrollment request has expired")]
    RequestExpired,
    /// Request/token/stored retry fields mismatch.
    #[error("enrollment request does not match the token or stored retry")]
    RequestMismatch,
    /// Request node id differs from the session peer key.
    #[error("enrollment request key does not match the session peer")]
    SessionKeyMismatch,
    /// Message other than one enrollment request in a limited session.
    #[error("enrollment session permits only one enrollment request")]
    SessionLimited,
    /// Request nonce replay.
    #[error("enrollment request nonce was already used")]
    NonceReplay,
    /// Per-node-id rate limit exceeded.
    #[error("enrollment request rate limit exceeded")]
    RateLimited,
    /// Pending device cap reached.
    #[error("coordinator pending enrollment capacity is full")]
    PendingLimit,
    /// Retained token cap reached at issue.
    #[error("coordinator enrollment registry token capacity is full")]
    RegistryFull,
    /// Registry lock wait timeout.
    #[error("coordinator enrollment registry is busy")]
    Busy,
    /// Registry write failure (no state change).
    #[error("coordinator enrollment registry write failed")]
    Storage,
    /// Active hostname taken / duplicate name.
    #[error("hostname is already active")]
    HostnameConflict,
    /// Node id already active/known.
    #[error("node id is already active or known")]
    DuplicateNode,
    /// Active hostname targeted without re-enrollment binding.
    #[error("active hostname requires a re-enrollment token")]
    ReEnrollmentRequired,
    /// Old re-enrollment target missing/not active/changed.
    #[error("re-enrollment target is missing, not active or changed")]
    ReEnrollmentTarget,
    /// Replaces binding/node mismatch or same key.
    #[error("re-enrollment binding or node mismatch")]
    ReEnrollmentMismatch,
    /// Revoked/replaced key cannot enroll.
    #[error("node key is revoked and cannot enroll")]
    KeyRevoked,
    /// Conflicting pending replacement/request.
    #[error("conflicting pending enrollment or replacement")]
    PendingConflict,
    /// Retry after operator rejection.
    #[error("pending enrollment was rejected")]
    PendingRejected,
    /// Pending expired by TTL/cleanup.
    #[error("pending enrollment has expired")]
    PendingExpired,
    /// Operator token/device not found.
    #[error("enrollment record was not found")]
    NotFound,
    /// Accept/reject on non-pending device.
    #[error("enrollment device is not pending")]
    NotPending,
    /// Registry corrupt/unsupported version/coordinator mismatch.
    #[error("enrollment registry state is invalid")]
    InvalidState,
}

impl EnrollmentError {
    /// Stable machine code from section 10.
    pub fn code(&self) -> &'static str {
        match self {
            EnrollmentError::CapabilityVersionMismatch => "capability.version_mismatch",
            EnrollmentError::Disabled => "enrollment.disabled",
            EnrollmentError::InvalidRequest => "enrollment.invalid_request",
            EnrollmentError::InvalidToken => "enrollment.invalid_token",
            EnrollmentError::TokenSignatureInvalid => "enrollment.token_signature_invalid",
            EnrollmentError::WrongCoordinator => "enrollment.wrong_coordinator",
            EnrollmentError::TokenNotYetValid => "enrollment.token_not_yet_valid",
            EnrollmentError::TokenExpired => "enrollment.token_expired",
            EnrollmentError::WrongTenant => "enrollment.wrong_tenant",
            EnrollmentError::WrongTrustDomain => "enrollment.wrong_trust_domain",
            EnrollmentError::TokenRevoked => "enrollment.token_revoked",
            EnrollmentError::TokenUnknown => "enrollment.token_unknown",
            EnrollmentError::TokenExhausted => "enrollment.token_exhausted",
            EnrollmentError::RequestSignatureInvalid => "enrollment.request_signature_invalid",
            EnrollmentError::RequestExpired => "enrollment.request_expired",
            EnrollmentError::RequestMismatch => "enrollment.request_mismatch",
            EnrollmentError::SessionKeyMismatch => "enrollment.session_key_mismatch",
            EnrollmentError::SessionLimited => "enrollment.session_limited",
            EnrollmentError::NonceReplay => "enrollment.nonce_replay",
            EnrollmentError::RateLimited => "enrollment.rate_limited",
            EnrollmentError::PendingLimit => "enrollment.pending_limit",
            EnrollmentError::RegistryFull => "enrollment.registry_full",
            EnrollmentError::Busy => "enrollment.busy",
            EnrollmentError::Storage => "enrollment.storage",
            EnrollmentError::HostnameConflict => "enrollment.hostname_conflict",
            EnrollmentError::DuplicateNode => "enrollment.duplicate_node",
            EnrollmentError::ReEnrollmentRequired => "enrollment.re_enrollment_required",
            EnrollmentError::ReEnrollmentTarget => "enrollment.re_enrollment_target",
            EnrollmentError::ReEnrollmentMismatch => "enrollment.re_enrollment_mismatch",
            EnrollmentError::KeyRevoked => "enrollment.key_revoked",
            EnrollmentError::PendingConflict => "enrollment.pending_conflict",
            EnrollmentError::PendingRejected => "enrollment.pending_rejected",
            EnrollmentError::PendingExpired => "enrollment.pending_expired",
            EnrollmentError::NotFound => "enrollment.not_found",
            EnrollmentError::NotPending => "enrollment.not_pending",
            EnrollmentError::InvalidState => "enrollment.invalid_state",
        }
    }

    /// Protocol error kind from section 10.
    pub fn protocol_kind(&self) -> EnrollmentProtocolKind {
        match self {
            EnrollmentError::CapabilityVersionMismatch => EnrollmentProtocolKind::Capability,
            EnrollmentError::Disabled
            | EnrollmentError::RateLimited
            | EnrollmentError::PendingLimit
            | EnrollmentError::RegistryFull => EnrollmentProtocolKind::Unavailable,
            EnrollmentError::Busy
            | EnrollmentError::HostnameConflict
            | EnrollmentError::DuplicateNode
            | EnrollmentError::ReEnrollmentRequired
            | EnrollmentError::ReEnrollmentTarget
            | EnrollmentError::PendingConflict => EnrollmentProtocolKind::Conflict,
            EnrollmentError::Storage | EnrollmentError::InvalidState => {
                EnrollmentProtocolKind::Internal
            }
            EnrollmentError::NotFound | EnrollmentError::NotPending => EnrollmentProtocolKind::Auth,
            _ => EnrollmentProtocolKind::Auth,
        }
    }

    /// Catalog/API error kind from section 10.
    pub fn api_kind(&self) -> EnrollmentApiKind {
        match self {
            EnrollmentError::CapabilityVersionMismatch => EnrollmentApiKind::Capability,
            EnrollmentError::Disabled => EnrollmentApiKind::Unavailable,
            EnrollmentError::InvalidRequest | EnrollmentError::RequestMismatch => {
                EnrollmentApiKind::InvalidInput
            }
            EnrollmentError::RateLimited => EnrollmentApiKind::RateLimited,
            EnrollmentError::PendingLimit | EnrollmentError::Busy => EnrollmentApiKind::Busy,
            EnrollmentError::RegistryFull => EnrollmentApiKind::Unavailable,
            EnrollmentError::Storage => EnrollmentApiKind::Internal,
            EnrollmentError::HostnameConflict
            | EnrollmentError::DuplicateNode
            | EnrollmentError::ReEnrollmentTarget
            | EnrollmentError::PendingConflict
            | EnrollmentError::NotPending => EnrollmentApiKind::Conflict,
            EnrollmentError::ReEnrollmentRequired
            | EnrollmentError::SessionLimited
            | EnrollmentError::NonceReplay
            | EnrollmentError::PendingRejected
            | EnrollmentError::PendingExpired => EnrollmentApiKind::Refused,
            EnrollmentError::ReEnrollmentMismatch => EnrollmentApiKind::InvalidInput,
            EnrollmentError::NotFound => EnrollmentApiKind::NotFound,
            EnrollmentError::InvalidState => EnrollmentApiKind::Config,
            _ => EnrollmentApiKind::Auth,
        }
    }

    /// Whether retrying the same operation may succeed.
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            EnrollmentError::RateLimited
                | EnrollmentError::PendingLimit
                | EnrollmentError::Busy
                | EnrollmentError::Storage
        )
    }

    /// Parses a stable code back into its typed error (unknown codes return
    /// `None`).
    pub fn from_code(code: &str) -> Option<Self> {
        Self::from_code_inner(code)
    }

    fn from_code_inner(code: &str) -> Option<Self> {
        Some(match code {
            "capability.version_mismatch" => EnrollmentError::CapabilityVersionMismatch,
            "enrollment.disabled" => EnrollmentError::Disabled,
            "enrollment.invalid_request" => EnrollmentError::InvalidRequest,
            "enrollment.invalid_token" => EnrollmentError::InvalidToken,
            "enrollment.token_signature_invalid" => EnrollmentError::TokenSignatureInvalid,
            "enrollment.wrong_coordinator" => EnrollmentError::WrongCoordinator,
            "enrollment.token_not_yet_valid" => EnrollmentError::TokenNotYetValid,
            "enrollment.token_expired" => EnrollmentError::TokenExpired,
            "enrollment.wrong_tenant" => EnrollmentError::WrongTenant,
            "enrollment.wrong_trust_domain" => EnrollmentError::WrongTrustDomain,
            "enrollment.token_revoked" => EnrollmentError::TokenRevoked,
            "enrollment.token_unknown" => EnrollmentError::TokenUnknown,
            "enrollment.token_exhausted" => EnrollmentError::TokenExhausted,
            "enrollment.request_signature_invalid" => EnrollmentError::RequestSignatureInvalid,
            "enrollment.request_expired" => EnrollmentError::RequestExpired,
            "enrollment.request_mismatch" => EnrollmentError::RequestMismatch,
            "enrollment.session_key_mismatch" => EnrollmentError::SessionKeyMismatch,
            "enrollment.session_limited" => EnrollmentError::SessionLimited,
            "enrollment.nonce_replay" => EnrollmentError::NonceReplay,
            "enrollment.rate_limited" => EnrollmentError::RateLimited,
            "enrollment.pending_limit" => EnrollmentError::PendingLimit,
            "enrollment.registry_full" => EnrollmentError::RegistryFull,
            "enrollment.busy" => EnrollmentError::Busy,
            "enrollment.storage" => EnrollmentError::Storage,
            "enrollment.hostname_conflict" => EnrollmentError::HostnameConflict,
            "enrollment.duplicate_node" => EnrollmentError::DuplicateNode,
            "enrollment.re_enrollment_required" => EnrollmentError::ReEnrollmentRequired,
            "enrollment.re_enrollment_target" => EnrollmentError::ReEnrollmentTarget,
            "enrollment.re_enrollment_mismatch" => EnrollmentError::ReEnrollmentMismatch,
            "enrollment.key_revoked" => EnrollmentError::KeyRevoked,
            "enrollment.pending_conflict" => EnrollmentError::PendingConflict,
            "enrollment.pending_rejected" => EnrollmentError::PendingRejected,
            "enrollment.pending_expired" => EnrollmentError::PendingExpired,
            "enrollment.not_found" => EnrollmentError::NotFound,
            "enrollment.not_pending" => EnrollmentError::NotPending,
            "enrollment.invalid_state" => EnrollmentError::InvalidState,
            _ => return None,
        })
    }
}

impl From<EnrollmentError> for crate::errors::NodError {
    fn from(error: EnrollmentError) -> Self {
        crate::errors::NodError::Enrollment(error)
    }
}
