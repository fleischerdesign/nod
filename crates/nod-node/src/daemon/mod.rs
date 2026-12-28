//! Application-layer daemon runtime: event bus, scheduling, control commands
//! and observation (ADR-048).
//!
//! The runtime depends only on domain ports and use cases; concrete journal,
//! broadcast and transport adapters are supplied by the composition root.

pub mod event_bus;
pub mod event_notify;
pub mod ownership;
pub mod runtime;
pub mod transports;

pub use event_bus::EventBus;
pub use event_notify::EventNotifier;
pub use nod_domain::control::{EventSubscription, FollowCloseReason, FollowItem};
pub use runtime::{
    ControlCommand, ControlResult, DaemonConfig, DaemonRuntime, RuntimeHandle,
    SERVICE_SHUTDOWN_GRACE,
};
pub use transports::RuntimeTransports;
