//! Generic opaque artifact/blob adapters: local content-addressed cache,
//! `iroh-blobs` data plane, optional HTTP cache source and runtime assembly.

pub mod cache;
pub mod http_cache;
pub mod iroh_blobs;
pub mod runtime;

pub use crate::artifacts::iroh_blobs::IrohArtifactDataPlane;
pub use cache::LocalArtifactCache;
pub use http_cache::HttpArtifactCache;
pub use runtime::RuntimeArtifacts;

/// ALPN of the `iroh-blobs` artifact data plane.
pub const ARTIFACT_BLOBS_ALPN: &[u8] = ::iroh_blobs::ALPN;
