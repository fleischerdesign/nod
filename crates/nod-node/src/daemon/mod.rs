//! Application-layer daemon runtime: event bus, scheduling, control commands
//! and observation (ADR-048).
//!
//! The runtime depends only on domain ports and use cases; concrete journal,
//! broadcast and transport adapters are supplied by the composition root.

pub mod enrollment_client;
pub mod event_bus;
pub mod event_notify;
pub mod ownership;
pub mod runtime;
pub mod transports;

pub use enrollment_client::{
    classify_enrollment_error, enrollment_status_error_code, pending_poll_delay_secs,
    retry_backoff_secs, EnrollmentClient, EnrollmentErrorClass, EnrollmentExchange,
    EnrollmentPendingState, EnrollmentStatusFile, EnrollmentStep, PENDING_POLL_CAP_SECS,
};
pub use event_bus::EventBus;
pub use event_notify::EventNotifier;
pub use nod_domain::control::{EventSubscription, FollowCloseReason, FollowItem};
pub use runtime::{
    ControlCommand, ControlResult, DaemonConfig, DaemonRuntime, RuntimeHandle,
    SERVICE_SHUTDOWN_GRACE,
};
pub use transports::RuntimeTransports;
