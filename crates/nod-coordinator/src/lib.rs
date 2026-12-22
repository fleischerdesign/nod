//! nod coordinator worker library (I1 skeleton).
//!
//! The coordinator embeds `nod-engine` and routes fleet operations to node
//! peers over the node protocol. I1 reserves the workspace boundary; the
//! worker, node registry and transport routing land in later phases (I6/I7).

/// Marker describing the coordinator crate's role.
pub const COORDINATOR_ROLE: &str = "nod-coordinator";
