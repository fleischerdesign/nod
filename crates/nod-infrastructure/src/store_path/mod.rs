//! Shared store-path infrastructure: Nix CLI adapter, FastCDC/BLAKE3 chunker,
//! strict NAR validator, GC-root lease/root management, bounded staging engine
//! and spooling helpers. Cache adapters delegate to these primitives.

pub mod chunking;
pub mod gc_roots;
pub mod iroh_client;
pub mod locks;
pub mod nar;
pub mod nix;
pub mod runtime;
pub mod server;
pub mod spool;
pub mod staging;
pub mod state;

pub use chunking::{chunk_slice, ChunkingParams, FastCdcReader};
pub use gc_roots::LocalStorePathGcRoots;
pub use nar::{
    validate_nar_bytes, validate_nar_file, validate_nar_file_with_limits, validate_nar_reader,
    validate_nar_reader_with_limits, NarValidationLimits,
};
pub use nix::{parse_path_info_file, LocalStorePathNix};
pub use spool::{ExternalSorter, SortedSpool, SortedSpoolReader};
pub use staging::{
    LocalStorePathStaging, StagingCleanupReport, StagingClock, StagingEngine, StagingEngineConfig,
    StagingError, StagingMode, StagingStats,
};
