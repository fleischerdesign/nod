//! nod coordinator worker library.
//!
//! Provides the reusable coordinator worker over node transports and a
//! minimal in-repo Iroh/TLS test harness for direct and customer-gateway
//! topologies. This crate is not a SaaS control-plane product: tenant API/UI,
//! authentication, billing, database and hosted gateway deployment live
//! outside the nod core.

pub mod harness;
pub mod worker;

pub use worker::{
    CoordinatorNodeRegistration, CoordinatorPorts, CoordinatorWorker, CoordinatorWorkerConfig,
};

/// Marker describing the coordinator crate's role.
pub const COORDINATOR_ROLE: &str = "nod-coordinator";
