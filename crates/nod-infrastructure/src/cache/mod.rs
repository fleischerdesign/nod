//! Cache engine adapters: local and S3-compatible object storage, FastCDC v1,
//! compression, NAR validation, redb metadata index, Nix NAR export, file
//! signing/key lifecycle, peer cache serving/staging/fetch, build-through and
//! the opt-in HTTP binary-cache frontend.

pub(crate) fn validate_nix_store_path(
    value: &str,
) -> Result<(), nod_domain::artifact::ArtifactError> {
    nod_domain::store_path::validate_nix_store_path(value)
        .map_err(nod_domain::cache::model::cache_error_from_store_path)
}

pub mod availability;
pub mod build_executor;
pub mod compression;
pub mod fastcdc;
pub mod http;
pub mod index;
pub mod iroh_peer;
pub mod key_state;
pub mod nar;
pub mod nix_export;
pub mod object_backend;
pub mod peer_cache;
pub mod peer_directory;
pub mod runtime;
pub mod s3_backend;
pub mod signer;
pub mod staging;
pub mod storage;
pub mod upstream_http;

pub use build_executor::IrohCacheBuildExecutor;
pub use http::{HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig};
pub use index::RedbCacheIndex;
pub use iroh_peer::IrohStorePathCacheClient;
pub use key_state::FileCacheKeyStateStore;
pub use nix_export::LocalCacheNixExport;
pub use object_backend::{CacheObjectBackend, LocalObjectBackend};
pub use peer_cache::LocalPeerCache;
pub use peer_directory::ConfiguredCachePeerDiscovery;
pub use runtime::RuntimeCache;
pub use s3_backend::S3ObjectBackend;
pub use signer::FileCacheSigner;
pub use staging::LocalCacheStaging;
pub use storage::{CacheStorage, LocalCacheStorage};
pub use upstream_http::HttpUpstreamCache;
