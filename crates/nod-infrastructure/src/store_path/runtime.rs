//! State layout and adapter assembly for core store-path distribution.
//!
//! Layout under `<state.root>/shared/store`:
//! `staging/`, `tmp/`, `leases/`, `roots/`, `locks/`, `published.json`.
//! Independent of `[cache]` and `[artifacts]`.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use nod_application::store_path::fetch_plan::staged_chunk_needs;
use nod_application::store_path::StoreDistributionOptions;
use nod_domain::ports::store_path::{StorePathPorts, StorePathServiceLimits, StorePathStagingPort};
use nod_domain::store_path::{
    StorePathError, StorePathLimits, StorePathStageStats, StoreTransferLimits,
};

use crate::store_path::locks::FileStorePathLocks;
use crate::store_path::nix::LocalStorePathNix;
use crate::store_path::staging::{
    LocalStorePathStaging, StagingClock, StagingEngineConfig, StagingError,
};
use crate::store_path::state::FileStorePathState;

/// Filesystem layout for shared store-path state.
#[derive(Debug, Clone)]
pub struct StorePathRuntimeLayout {
    /// `<state>/shared/store`.
    pub store_dir: PathBuf,
    /// `<store>/staging`.
    pub staging_dir: PathBuf,
    /// `<store>/tmp`.
    pub tmp_dir: PathBuf,
    /// `<store>/leases`.
    pub leases_dir: PathBuf,
    /// `<store>/roots`.
    pub roots_dir: PathBuf,
    /// `<store>/locks`.
    pub locks_dir: PathBuf,
}

impl StorePathRuntimeLayout {
    /// Builds the layout rooted at `<state_root>/shared/store`.
    pub fn from_state_root(state_root: &Path) -> Self {
        Self::from_store_dir(state_root.join("shared").join("store"))
    }

    /// Builds the layout from an explicit store state directory.
    pub fn from_store_dir(store_dir: impl Into<PathBuf>) -> Self {
        let store_dir = store_dir.into();
        Self {
            staging_dir: store_dir.join("staging"),
            tmp_dir: store_dir.join("tmp"),
            leases_dir: store_dir.join("leases"),
            roots_dir: store_dir.join("roots"),
            locks_dir: store_dir.join("locks"),
            store_dir,
        }
    }
}

/// Assembled core store-path infrastructure adapters (client + server ports,
/// no cache/artifact dependency).
pub struct StorePathInfrastructure {
    /// Shared Nix adapter (Nix port + GC lease port).
    pub nix: Arc<LocalStorePathNix>,
    /// Shared persistent staging adapter.
    pub staging: Arc<LocalStorePathStaging>,
    /// Published-root state adapter.
    pub state: Arc<FileStorePathState>,
    /// Cross-process/in-process lock adapter.
    pub locks: Arc<FileStorePathLocks>,
    /// Layout paths.
    pub layout: StorePathRuntimeLayout,
}

impl StorePathInfrastructure {
    /// Opens the layout, staging engine (persistent recovery), state and lock
    /// adapters for `store_root` / `state_root`.
    pub fn open(
        store_root: Option<PathBuf>,
        state_root: &Path,
        staging_limits: &nod_domain::store_path::StoreStagingLimits,
        clock: StagingClock,
        stale_lease_ttl_secs: u64,
    ) -> Result<Self, StorePathError> {
        let layout = StorePathRuntimeLayout::from_state_root(state_root);
        let nix = Arc::new(
            LocalStorePathNix::new(
                store_root,
                layout.leases_dir.clone(),
                layout.roots_dir.clone(),
                layout.tmp_dir.clone(),
            )
            .with_stale_lease_ttl_secs(stale_lease_ttl_secs),
        );
        let staging = Arc::new(
            LocalStorePathStaging::open(
                layout.staging_dir.clone(),
                StagingEngineConfig::from_store_limits(staging_limits),
                clock,
            )
            .map_err(|error| match error {
                StagingError::Invalid(detail) => StorePathError::Invalid(detail),
                other => StorePathError::from(other),
            })?,
        );
        let state = Arc::new(FileStorePathState::new(layout.store_dir.clone())?);
        let locks = Arc::new(FileStorePathLocks::new(layout.locks_dir.clone()));
        Ok(Self {
            nix,
            staging,
            state,
            locks,
            layout,
        })
    }

    /// Builds the domain port bundle for a client+server service.
    pub fn ports(&self) -> StorePathPorts {
        StorePathPorts {
            nix: self.nix.clone() as Arc<dyn nod_domain::ports::store_path::StorePathNixPort>,
            source: None,
            serve: None,
            staging: self.staging.clone() as Arc<dyn StorePathStagingPort>,
            gc_leases: self.nix.clone()
                as Arc<dyn nod_domain::ports::store_path::StorePathGcLeasePort>,
            state: self.state.clone() as Arc<dyn nod_domain::ports::store_path::StorePathStatePort>,
            locks: self.locks.clone() as Arc<dyn nod_domain::ports::store_path::StorePathLockPort>,
        }
    }

    /// Builds options with the given node identity and core defaults.
    pub fn options(
        &self,
        node_id: nod_domain::identity::NodeId,
        signing_key: Option<Arc<nod_domain::identity::NodeKeypair>>,
    ) -> StoreDistributionOptions {
        let mut options = StoreDistributionOptions::new(node_id);
        options.signing_key = signing_key;
        options
    }
}

/// Helper preserving the pure chunk-need conversion for runtime wiring.
pub fn manifest_chunk_needs(
    chunks: &[nod_domain::store_path::NarChunk],
) -> Vec<nod_domain::store_path::StorePathStageChunkNeed> {
    staged_chunk_needs(chunks)
}

/// Default limits helper for diagnostics/tests.
pub fn default_service_limits() -> StorePathServiceLimits {
    StorePathServiceLimits {
        paths: StorePathLimits::default(),
        transfer: StoreTransferLimits::default(),
    }
}

/// Default staging stats snapshot type marker used by future runtime status.
pub type StagingStatsAlias = StorePathStageStats;
