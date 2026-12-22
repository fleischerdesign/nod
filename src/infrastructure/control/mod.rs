//! Local UDS and SSH-bridge JSON-RPC 2.0 control transport (ADR-048).

pub mod auth;
pub mod client;
pub mod protocol;
pub mod server;

pub use auth::authorize_method;
pub use client::{agent_token_from_env, local_daemon_socket, DaemonClient};
pub use server::DaemonServer;
