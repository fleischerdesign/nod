//! Transport adapters implementing the transport-neutral ports.
//!
//! I2 provides the in-process and Unix-domain-socket adapters; I3 adds Iroh
//! and the optional TLS gateway fallback behind the same ports.

pub mod memory;
pub mod uds;

pub use memory::{InProcessNetwork, InProcessTransport};
pub use uds::UdsTransport;
