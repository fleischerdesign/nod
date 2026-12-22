//! Application-layer daemon runtime: event bus, scheduling, control commands
//! and observation (ADR-048).
//!
//! The runtime depends only on domain ports and use cases; concrete journal,
//! broadcast and transport adapters are supplied by the composition root.

pub mod event_bus;
pub mod ownership;
pub mod runtime;

pub use crate::domain::control::{EventSubscription, FollowCloseReason, FollowItem};
pub use event_bus::EventBus;
pub use runtime::{ControlCommand, ControlResult, DaemonConfig, DaemonRuntime, RuntimeHandle};
