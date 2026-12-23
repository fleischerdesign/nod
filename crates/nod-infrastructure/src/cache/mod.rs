//! I10a cache engine adapters: local chunk storage, FastCDC v1, compression,
//! NAR validation, redb metadata index, Nix NAR export, file signer and the
//! opt-in HTTP binary-cache frontend.

pub mod compression;
pub mod fastcdc;
pub mod http;
pub mod index;
pub mod nar;
pub mod nix_export;
pub mod runtime;
pub mod signer;
pub mod storage;

pub use http::{HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig};
pub use index::RedbCacheIndex;
pub use nix_export::LocalCacheNixExport;
pub use runtime::RuntimeCache;
pub use signer::FileCacheSigner;
pub use storage::LocalCacheStorage;
