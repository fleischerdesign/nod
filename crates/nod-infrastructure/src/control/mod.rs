//! Local UDS and SSH-bridge JSON-RPC 2.0 control transport (ADR-048).
//!
//! The local UDS server lives in `nod-node` (the node runtime's local API
//! server); this crate owns the protocol, client and peer authorization
//! primitives shared by clients and the server.

pub mod auth;
pub mod client;
pub mod protocol;

pub use auth::authorize_method;
pub use client::{agent_token_from_env, local_daemon_socket, DaemonClient};
