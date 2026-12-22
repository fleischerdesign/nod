//! nod node runtime: unified daemon, local UDS API server, capability
//! providers and (in later phases) Iroh transports.

pub mod daemon;
pub mod local;
pub mod local_api;

pub use local_api::DaemonServer;
