//! Core store-path distribution domain: strict path/Nix hash helpers,
//! canonical signed path manifests, closure graphs/pages, deterministic
//! closure digest, trust policy, limits, progress, requests/reports and
//! errors.
//!
//! This module is pure: no filesystem, subprocess, transport or network I/O.

pub mod ca;
pub mod closure;
pub mod error;
pub mod limits;
pub mod manifest;
pub mod path;
pub mod progress;
pub mod request;
pub mod scope;
pub mod trust;

pub use ca::{
    derive_ca_store_path, verify_closure_entry_ca_static, verify_manifest_ca_static,
    verify_metadata_ca_static, verify_store_path_ca_static, verify_store_path_ca_with_content,
    CaBinding, ContentAddress, ContentAddressKind,
};
pub use closure::{
    closure_digest, topological_order, validate_closure, ClosureDigestAccumulator,
    ClosurePageValidator, StoreClosureBinding, StoreClosureEntry, StoreClosureHeader,
    StoreClosurePage, StoreClosurePageRequest, StoreClosureRef, STORE_CLOSURE_VERSION,
};
pub use error::StorePathError;
pub use limits::{
    StoreCleanupLimits, StorePathLimits, StoreStagingLimits, StoreTransferLimits,
    DEFAULT_MAX_CHUNKS, HARD_MAX_CHUNK_BYTES, MIN_CANONICAL_NAR_CHUNK_BYTES,
};
pub use manifest::{
    ChunkingSpec, ManifestChunkCollector, NarChunk, StorePathManifest, StorePathManifestChunkPage,
    StorePathManifestHeader, StorePathMetadata, StorePathProvenance,
};
pub use path::{
    decode_nix_sha256, nix_base32_decode, nix_base32_encode, parse_nix_public_key,
    parse_nix_signature, path_hash_key, store_path_fingerprint, store_path_hash_part,
    validate_ca_field, validate_nix_store_path, NixSha256, NIX_STORE_DIR,
};
pub use progress::{
    StorePathCancellation, StorePathPhase, StorePathProgress, StorePathProgressCallback,
};
pub use request::{
    manifest_metadata_matches, ExportedNar, PublishedRoot, ServedStoreClosure,
    StoreClosurePullRequest, StoreClosureSummary, StorePathChunkData, StorePathChunkRequest,
    StorePathGcLease, StorePathGcLeaseEntry, StorePathImportOutcome, StorePathLeaseKind,
    StorePathLockKind, StorePathManifestRequest, StorePathSource, StorePathStageChunkNeed,
    StorePathStageLease, StorePathStageRelease, StorePathStageStats, StorePathValidity,
    StorePullReport, StoreServeOutput,
};
pub use scope::StorePathScope;
pub use trust::{
    closure_entry_fingerprint, verify_nix_signatures_with_revocation, ManifestTrustOutcome,
    NixSignatureVerification, StoreTrustPolicy,
};
