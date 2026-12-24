//! nod test kit: transport conformance harness and simulation helpers.

pub mod conformance;
pub mod s3_server;
pub mod storage_conformance;
pub mod tls_gateway;

/// Marker describing the testkit crate's role.
pub const TESTKIT_ROLE: &str = "nod-testkit";
