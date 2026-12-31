//! Pure remote enrollment domain: signed token/request/response documents,
//! display code/label rules, the coordinator registry state machine and
//! stable error codes (ADR-092, remote-enrollment spec).
//!
//! No I/O, clock reads or randomness live here; callers pass timestamps, keys
//! and random bytes in. Crypto operations use the existing Ed25519 value types
//! from [`crate::identity`].

pub mod display;
pub mod error;
pub mod metrics;
pub mod registry;
pub mod request;
pub mod token;

pub use display::{DisplayCode, DisplayLabel, DISPLAY_CODE_ALPHABET};
pub use error::{EnrollmentApiKind, EnrollmentError, EnrollmentProtocolKind};
pub use metrics::{EnrollmentMetrics, EnrollmentRuntimeMetrics};
pub use registry::{
    DeviceStateFilter, EnrollmentCounters, EnrollmentDeviceRecord, EnrollmentDeviceState,
    EnrollmentRegistryDocument, EnrollmentTokenRecord, EnrollmentTokenSummary, TokenStatus,
    TokenStatusFilter, TokenUseRecord, TokenUseState, Transition,
};
pub use request::{EnrollmentRequestV1, EnrollmentResponseStatus, EnrollmentResponseV1};
pub use token::{
    EnrollmentTokenV1, TokenKind, CLOCK_SKEW_SECS, DEVICE_REQUEST_WINDOW_SECS,
    ENROLLMENT_RESPONSE_WINDOW_SECS, ENROLLMENT_TOKEN_SCHEMA_VERSION, MAX_REQUEST_WINDOW_SECS,
    MAX_TOKEN_JSON_BYTES, MAX_TOKEN_LIFETIME_SECS, MIN_TOKEN_LIFETIME_SECS, REQUEST_DOMAIN_PREFIX,
    RESPONSE_DOMAIN_PREFIX, TOKEN_DOMAIN_PREFIX, TOKEN_RECORD_RETENTION_GRACE_SECS,
};
