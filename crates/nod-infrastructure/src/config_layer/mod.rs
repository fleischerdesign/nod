//! Configuration-layer infrastructure adapters (CFG-2/CFG-3).
//!
//! All Nix snippets, flags, process invocation, snapshot resolution, intent
//! rendering/Git workspace and redaction live here; domain and application see
//! only typed queries and observations.

pub mod cache;
pub mod derivation_graph;
pub mod evaluation;
pub mod evidence;
pub mod intent_repo;
pub mod loader;
pub mod nixos;
pub mod render;
pub mod source;

pub use cache::InMemoryEvalCache;
pub use derivation_graph::{parse_drv_aterm, AtermDerivationGraph};
pub use evaluation::NixCliEvaluation;
pub use evidence::GitEvidenceStore;
pub use intent_repo::GitIntentRepo;
pub use nixos::NixOsSurfaceAdapter;
pub use source::{GitSourceFetch, SnapshotProvider};
