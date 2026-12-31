//! Configuration-layer infrastructure adapters (CFG-2).
//!
//! All Nix snippets, flags, process invocation, snapshot resolution and
//! redaction live here; domain and application see only typed queries and
//! observations.

pub mod cache;
pub mod evaluation;
pub mod nixos;
pub mod source;

pub use cache::InMemoryEvalCache;
pub use evaluation::NixCliEvaluation;
pub use nixos::NixOsSurfaceAdapter;
pub use source::{GitSourceFetch, SnapshotProvider};
