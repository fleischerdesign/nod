//! State layout and adapter assembly for core store-path distribution.
//!
//! Layout under `<state.root>/shared/store`:
//! `staging/`, `tmp/`, `leases/`, `roots/`, `locks/`, `published.json`.
//! Independent of `[cache]` and `[artifacts]`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nod_application::store_path::fetch_plan::staged_chunk_needs;
use nod_application::store_path::{
    StoreDistributionOptions, StoreDistributionService, StorePeerGrant,
};
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::{
    StorePathPorts, StorePathServePort, StorePathServiceLimits, StorePathSourceIdentityPort,
    StorePathSourcePort, StorePathStagingPort,
};
use nod_domain::store_path::{
    StorePathError, StorePathLimits, StorePathStageStats, StoreStagingLimits, StoreTransferLimits,
};

use crate::identity_store::{FileIdentityStateStore, FileOperationJournalStore};
use crate::state::shared::ensure_state_layout;
use crate::store_path::iroh_client::StorePathIrohClient;
use crate::store_path::locks::FileStorePathLocks;
use crate::store_path::nix::LocalStorePathNix;
use crate::store_path::staging::{
    LocalStorePathStaging, StagingClock, StagingEngineConfig, StagingError,
};
use crate::store_path::state::FileStorePathState;
use crate::transport::IrohTransport;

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

/// Explicit paths and bounds used to open the core store-path layout.
#[derive(Debug, Clone)]
pub struct StorePathRuntimeOptions {
    /// Shared store-path state directory (`<state>/shared/store` by default).
    pub store_dir: PathBuf,
    /// Optional local Nix store root (`--store`).
    pub nix_store_root: Option<PathBuf>,
    /// Optional absolute temp directory for NAR export/assembly.
    pub temp_dir: Option<PathBuf>,
    /// Persistent staging quota/cleanup bounds.
    pub staging_limits: StoreStagingLimits,
    /// Temporary-file TTL in seconds.
    pub temp_ttl_secs: u64,
    /// Stale GC-root lease cleanup TTL.
    pub stale_lease_ttl_secs: u64,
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
    /// adapters for `store_root` / `state_root` with defaults.
    pub fn open(
        store_root: Option<PathBuf>,
        state_root: &Path,
        staging_limits: &nod_domain::store_path::StoreStagingLimits,
        clock: StagingClock,
        stale_lease_ttl_secs: u64,
    ) -> Result<Self, StorePathError> {
        Self::open_configured(
            &StorePathRuntimeOptions {
                store_dir: StorePathRuntimeLayout::from_state_root(state_root).store_dir,
                nix_store_root: store_root,
                temp_dir: None,
                staging_limits: staging_limits.clone(),
                temp_ttl_secs: staging_limits.ttl_secs,
                stale_lease_ttl_secs,
            },
            clock,
        )
    }

    /// Opens the layout with explicit state/temp paths and staging limits.
    pub fn open_configured(
        options: &StorePathRuntimeOptions,
        clock: StagingClock,
    ) -> Result<Self, StorePathError> {
        let layout = StorePathRuntimeLayout::from_store_dir(options.store_dir.clone());
        let temp_dir = options
            .temp_dir
            .clone()
            .unwrap_or_else(|| layout.tmp_dir.clone());
        let nix = Arc::new(
            LocalStorePathNix::new(
                options.nix_store_root.clone(),
                layout.leases_dir.clone(),
                layout.roots_dir.clone(),
                temp_dir,
            )
            .with_stale_lease_ttl_secs(options.stale_lease_ttl_secs),
        );
        let staging = Arc::new(
            LocalStorePathStaging::open(
                layout.staging_dir.clone(),
                StagingEngineConfig::from_store_limits(&options.staging_limits)
                    .with_temp_ttl_secs(options.temp_ttl_secs),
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

/// Running core store-path distribution runtime owned by the daemon or a CLI
/// `nod store` command. Independent of `[cache]` and `[artifacts]`.
pub struct RuntimeStorePath {
    infrastructure: StorePathInfrastructure,
    service: Arc<StoreDistributionService>,
    maintenance_shutdown: Option<tokio::sync::watch::Sender<bool>>,
    maintenance_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl RuntimeStorePath {
    /// Opens the configured state layout, wires the Iroh source client when an
    /// endpoint and identity are available, attaches optional events and
    /// initializes (reloads publications, publishes static `serve_paths`,
    /// cleans stale temp/leases).
    pub async fn start(
        config: &NodeConfig,
        keypair: Option<Arc<NodeKeypair>>,
        iroh: Option<&Arc<IrohTransport>>,
        events: Option<Arc<dyn EventSink>>,
    ) -> Result<Self, NodError> {
        config.validate()?;
        ensure_state_layout(&config.state.root).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state directory {}: {error}",
                config.state.root.display()
            ))
        })?;
        let store_dir = config.store.resolved_state_dir(&config.state);
        let clock: StagingClock = Arc::new(nod_domain::time::now);
        let infrastructure = StorePathInfrastructure::open_configured(
            &StorePathRuntimeOptions {
                store_dir,
                nix_store_root: config.store.nix_store_root.clone(),
                temp_dir: config.store.serve.temp_dir.clone(),
                staging_limits: config.store.staging.clone(),
                temp_ttl_secs: config.store.cleanup.temp_ttl_secs,
                stale_lease_ttl_secs: config.store.cleanup.stale_lease_ttl_secs,
            },
            clock,
        )
        .map_err(NodError::from)?;
        let node_id = if let Some(keypair) = &keypair {
            keypair.node_id()
        } else if let Some(node_id) = config.pinned_node_id()? {
            node_id
        } else {
            NodeKeypair::from_secret_bytes([0u8; 32]).node_id()
        };
        let mut options = StoreDistributionOptions::new(node_id);
        options.signing_key = keypair.clone();
        options.local_ticket = iroh
            .and_then(|transport| transport.ticket().ok())
            .and_then(|ticket| ticket.encode().ok());
        options.trust = config.store.trust.clone();
        options.limits = StorePathServiceLimits {
            paths: config.store.limits.clone(),
            transfer: config.store.transfer.clone(),
        };
        options.serve_enabled = config.store.serve.enabled
            && config
                .capabilities
                .enabled
                .iter()
                .any(|id| id.as_str() == builtin::STORE_SERVE);
        options.serve_paths = config.store.serve.serve_paths.clone();
        options.max_concurrent_exports = config.store.serve.max_concurrent_exports.max(1) as usize;
        options.max_requests_per_sec = config.store.serve.max_requests_per_sec;
        options.max_bandwidth_bytes_per_sec = config.store.serve.max_bandwidth_bytes_per_sec;
        options.manifest_cache_entries = config.store.serve.manifest_cache_entries.max(1) as usize;
        options.staging = config.store.staging.clone();
        options.cleanup = config.store.cleanup.clone();
        for (name, peer) in &config.peers {
            if !peer.store_serve {
                continue;
            }
            let peer_id = peer
                .node_id()
                .map_err(|error| NodError::config(format!("peers.{name}: {error}")))?;
            options.peer_grants.insert(
                peer_id,
                StorePeerGrant {
                    max_concurrent_requests: peer.max_concurrent_requests.unwrap_or(8),
                    max_bytes_per_sec: peer.max_bytes_per_sec.unwrap_or(0),
                },
            );
        }
        let mut ports = infrastructure.ports();
        if let (Some(iroh), Some(keypair)) = (iroh, keypair.clone()) {
            let timeout = Duration::from_secs(config.store.transfer.request_timeout_secs.max(1));
            ports.source = Some(Arc::new(StorePathIrohClient::new(
                config.clone(),
                keypair,
                iroh.clone(),
                timeout,
            )) as Arc<dyn StorePathSourcePort>);
        }
        let journal = Arc::new(FileOperationJournalStore::for_state(&config.state.root));
        let source_identity = Arc::new(FileStoreSourceIdentity {
            store: FileIdentityStateStore::for_state(&config.state.root),
        });
        let background_maintenance = events.is_some();
        let mut service = StoreDistributionService::new(ports, options)
            .with_journal(journal)
            .with_source_identity(source_identity);
        if let Some(events) = events {
            service = service.with_event_sink(events);
        }
        let service = Arc::new(service);
        service.initialize().await.map_err(NodError::from)?;
        let (maintenance_shutdown, maintenance_task) = if background_maintenance {
            let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
            let interval_secs = config.store.staging.cleanup_interval_secs.max(1);
            let temp_ttl_secs = config.store.cleanup.temp_ttl_secs;
            let tmp_dir = infrastructure.layout.tmp_dir.clone();
            let service_for_task = service.clone();
            let task = tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticker.tick().await;
                loop {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                break;
                            }
                        }
                        _ = ticker.tick() => {
                            if let Err(error) = service_for_task.maintenance().await {
                                tracing::warn!(%error, "store-path periodic maintenance failed");
                            }
                            if let Err(error) = cleanup_store_tmp_dir(&tmp_dir, temp_ttl_secs) {
                                tracing::warn!(%error, path = %tmp_dir.display(), "store-path tmp cleanup failed");
                            }
                        }
                    }
                }
            });
            (Some(shutdown_tx), Some(task))
        } else {
            (None, None)
        };
        Ok(Self {
            infrastructure,
            service,
            maintenance_shutdown,
            maintenance_task: tokio::sync::Mutex::new(maintenance_task),
        })
    }

    /// The running core store-path distribution service.
    pub fn service(&self) -> Arc<StoreDistributionService> {
        self.service.clone()
    }

    /// Core-scope serving port (composite with optional cache scope by caller).
    pub fn serve_port(&self) -> Arc<dyn StorePathServePort> {
        self.service.clone() as Arc<dyn StorePathServePort>
    }

    /// Shared store-path infrastructure adapters.
    pub fn infrastructure(&self) -> &StorePathInfrastructure {
        &self.infrastructure
    }

    /// Resolved shared store-path state directory.
    pub fn store_dir(&self) -> &Path {
        &self.infrastructure.layout.store_dir
    }

    /// Stops runtime-owned background maintenance work.
    pub async fn shutdown(&self) {
        if let Some(shutdown) = &self.maintenance_shutdown {
            let _ = shutdown.send(true);
        }
        if let Some(task) = self.maintenance_task.lock().await.take() {
            let _ = task.await;
        }
    }
}

fn cleanup_store_tmp_dir(tmp_dir: &Path, ttl_secs: u64) -> Result<u64, std::io::Error> {
    if !tmp_dir.exists() {
        return Ok(0);
    }
    let ttl = Duration::from_secs(ttl_secs.max(1));
    let now = std::time::SystemTime::now();
    let mut removed = 0u64;
    for entry in std::fs::read_dir(tmp_dir)? {
        let Ok(entry) = entry else { continue };
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let age = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok());
        if !age.is_some_and(|age| age >= ttl) {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => removed = removed.saturating_add(1),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(removed)
}

struct FileStoreSourceIdentity {
    store: FileIdentityStateStore,
}

impl StorePathSourceIdentityPort for FileStoreSourceIdentity {
    fn verify_source_identity(
        &self,
        source: nod_domain::identity::NodeId,
        now: nod_domain::time::Timestamp,
    ) -> Result<(), StorePathError> {
        let state = self.store.load().map_err(|error| {
            StorePathError::TrustNode(format!(
                "cannot load local identity revocation/rotation state: {error}"
            ))
        })?;
        state
            .check_store_source_lifecycle(source, now)
            .map_err(|error| {
                StorePathError::TrustNode(format!(
                    "source node {source} rejected by local identity lifecycle: {error}"
                ))
            })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn missing_static_serve_path_fails_startup_typed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = NodeConfig::default();
        config.state.root = dir.path().join("state");
        config
            .capabilities
            .enabled
            .push(nod_domain::capability::NodeCapabilityId::parse("store.serve").unwrap());
        config.store.serve.enabled = true;
        config.store.serve.serve_paths =
            vec!["/nix/store/0123456789abcdfghijklmnpqrsvwxyz-missing".to_string()];
        let error = match RuntimeStorePath::start(&config, None, None, None).await {
            Ok(_) => panic!("missing static serve path must fail startup"),
            Err(error) => error,
        };
        assert!(
            matches!(error, NodError::StorePath { .. }),
            "static serve path failure must be typed store-path error, got: {error:?}"
        );
    }
}
