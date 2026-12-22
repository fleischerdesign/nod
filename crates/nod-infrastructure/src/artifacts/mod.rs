//! Artifact/blob adapters: local content-addressed cache, `iroh-blobs` data
//! plane, optional HTTP cache source and real Nix store export/import.

pub mod cache;
pub mod http_cache;
pub mod iroh_blobs;
pub mod nix;
pub mod runtime;

pub use crate::artifacts::iroh_blobs::IrohArtifactDataPlane;
pub use cache::LocalArtifactCache;
pub use http_cache::HttpArtifactCache;
pub use nix::LocalNixStoreAdapter;
pub use runtime::RuntimeArtifacts;

/// ALPN of the `iroh-blobs` artifact data plane.
pub const ARTIFACT_BLOBS_ALPN: &[u8] = ::iroh_blobs::ALPN;
