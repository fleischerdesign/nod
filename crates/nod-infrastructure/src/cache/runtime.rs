//! Runtime assembly for the namespace-scoped cache engine, bounded Tier 1
//! staging, explicit peer directory, opt-in HTTP listener and peer serving.

use std::sync::Arc;
use std::time::Duration;

use nod_application::cache::{
    CacheOperationContext, CacheRepairRequest, CacheScrubRequest, CacheService, CacheServiceOptions,
};
use nod_application::cache_peer::{CachePeerService, CachePeerServiceOptions};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::agent_store::AgentCredentialStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::cache::{
    CacheClockPort, CacheNixExportPort, CacheNixSignerPort, CachePorts, CacheStoragePort,
    SystemCacheClock,
};
use nod_domain::ports::cache_peer::{
    CacheAvailabilityHintPort, CachePeerCachePort, CachePeerClientPort, CacheStagingPort,
    CacheUpstreamHttpPort,
};
use nod_domain::ports::events::EventSink;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::cache::availability::SnapshotCacheAvailabilityHints;
use crate::cache::build_executor::IrohCacheBuildExecutor;
use crate::cache::http::{HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig};
use crate::cache::index::RedbCacheIndex;
use crate::cache::iroh_peer::IrohStorePathCacheClient;
use crate::cache::key_state::FileCacheKeyStateStore;
use crate::cache::nix_export::LocalCacheNixExport;
use crate::cache::peer_cache::LocalPeerCache;
use crate::cache::peer_directory::ConfiguredCachePeerDiscovery;
use crate::cache::s3_backend::S3ObjectBackend;
use crate::cache::signer::FileCacheSigner;
use crate::cache::staging::LocalCacheStaging;
use crate::cache::storage::LocalCacheStorage;
use crate::cache::upstream_http::HttpUpstreamCache;
use crate::state::shared::ensure_state_layout;
use crate::state::{FileAgentCredentialStore, FileCoordinatorSnapshotStore};
use crate::transport::IrohTransport;

/// Running cache runtime owned by the daemon or a CLI cache command.
pub struct RuntimeCache {
    storage: Arc<LocalCacheStorage>,
    index: Arc<RedbCacheIndex>,
    service: Arc<CacheService>,
    peer_service: Arc<CachePeerService>,
    peer_cache: Option<Arc<LocalPeerCache>>,
    staging: Arc<LocalCacheStaging>,
    http: tokio::sync::Mutex<Option<HttpBinaryCacheServer>>,
    http_addr: Option<std::net::SocketAddr>,
    namespace: nod_domain::cache::CacheNamespace,
    cleanup_shutdown: watch::Sender<bool>,
    cleanup_join: tokio::sync::Mutex<Option<JoinHandle<()>>>,
    scrub_join: tokio::sync::Mutex<Option<JoinHandle<()>>>,
}

impl RuntimeCache {
    /// Opens the configured cache storage/index, wires ports, configures the
    /// namespace, starts the opt-in HTTP listener and optional Iroh peer
    /// client/server wiring.
    pub async fn start(
        config: &NodeConfig,
        keypair: Option<Arc<NodeKeypair>>,
        audit: Option<Arc<dyn AuditStorePort>>,
        events: Option<Arc<dyn EventSink>>,
        usage: Option<Arc<dyn nod_domain::ports::cache::CacheUsageSinkPort>>,
        iroh: Option<&Arc<IrohTransport>>,
    ) -> Result<Self, NodError> {
        if !config.cache.enabled {
            return Err(NodError::config(
                "cache is disabled; set [cache] enabled = true",
            ));
        }
        config.cache.validate()?;
        config.store.serve.validate()?;
        ensure_state_layout(&config.state.root).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state directory {}: {error}",
                config.state.root.display()
            ))
        })?;
        let cache_dir = config.cache.resolved_cache_dir(&config.state);
        let storage = match config.cache.storage.backend {
            nod_domain::cache::storage::CacheStorageBackend::Local => {
                Arc::new(LocalCacheStorage::open(&cache_dir)?)
            }
            nod_domain::cache::storage::CacheStorageBackend::S3 => {
                let backend = S3ObjectBackend::from_config(&config.cache.storage.s3)?;
                Arc::new(LocalCacheStorage::open_with_backend(&cache_dir, backend)?)
            }
        };
        let index = Arc::new(RedbCacheIndex::open(cache_dir.join("metadata.redb"))?);
        let clock: Arc<dyn CacheClockPort> = Arc::new(SystemCacheClock);
        let staging = Arc::new(LocalCacheStaging::open(
            cache_dir.join("stage"),
            config.cache.stage.clone(),
            clock.clone(),
        )?);
        let key_state = Arc::new(FileCacheKeyStateStore::new(cache_dir.join("keys")));
        let peer_cache = if config.cache.peer.enabled {
            Some(Arc::new(LocalPeerCache::open(
                cache_dir.join("peer-cache"),
                config.cache.peer.clone(),
                clock.clone(),
            )?))
        } else {
            None
        };
        let signer = if config.cache.signing_key_paths.is_empty() {
            None
        } else {
            Some(
                FileCacheSigner::from_paths(&config.cache.signing_key_paths)?
                    as Arc<dyn CacheNixSignerPort>,
            )
        };
        let nix_export = Arc::new(LocalCacheNixExport::new(
            config.store.nix_store_root.clone(),
            cache_dir.join("gc-roots"),
            cache_dir.join("tier0-gc-root-leases"),
        ));
        let _ = nix_export.cleanup_stale_gc_roots().await;
        let discovery = ConfiguredCachePeerDiscovery::from_config(config)?;
        let ports = CachePorts {
            index: index.clone(),
            storage: storage.clone(),
            data: storage.clone(),
            nix_export: Some(nix_export),
            signer,
            key_state: Some(key_state),
            clock,
            usage: usage.unwrap_or_else(|| Arc::new(nod_domain::ports::cache::NoopCacheUsageSink)),
            trust_source: None,
            peer_discovery: Some(discovery),
        };
        let options = CacheServiceOptions {
            limits: config.cache.limits()?,
            chunking: config.cache.chunking_spec()?,
            store_compression: config.cache.compression,
            store_level: config.cache.compression_level,
            upload_txn_ttl_secs: config.cache.upload_txn_ttl_secs,
            gc_grace_secs: config.cache.gc_grace_secs,
        };
        options.validate()?;
        let mut service =
            CacheService::new(ports, options).with_signing_config(config.cache.signing.clone());
        if let Some(keypair) = &keypair {
            service = service.with_node_signer(keypair.clone());
        }
        if let Some(audit) = audit {
            service = service.with_audit_store(audit);
        }
        if let Some(events) = events {
            service = service.with_event_sink(events);
        }
        let now = <SystemCacheClock as CacheClockPort>::now(&SystemCacheClock);
        let namespace_record = config.cache.namespace_record(now)?;
        let namespace = config.cache.parsed_namespace()?;
        service
            .configure_namespace(namespace_record, &CacheOperationContext::system(None))
            .await?;
        service.initialize_key_state(&namespace).await?;
        let _ = service.cleanup_expired().await;
        let service = Arc::new(service);

        let peer_options = CachePeerServiceOptions::from_node_config(config)?;
        let cache_store_limits = crate::cache::iroh_peer::cache_peer_store_path_limits(config)?;
        let peer_client: Option<Arc<dyn CachePeerClientPort>> = match (&iroh, &keypair) {
            (Some(iroh), Some(keypair)) => Some(Arc::new(
                IrohStorePathCacheClient::new(
                    config.clone(),
                    keypair.clone(),
                    (*iroh).clone(),
                    Duration::from_secs(config.cache.fetch.request_timeout_secs),
                )
                .with_limits(cache_store_limits),
            )),
            _ => None,
        };
        let upstream: Option<Arc<dyn CacheUpstreamHttpPort>> =
            if peer_options.upstream_http_caches.is_empty() {
                None
            } else {
                Some(Arc::new(HttpUpstreamCache::new()?))
            };
        let peer_client_available = peer_client.is_some();
        let mut peer_service = CachePeerService::new(
            service.clone(),
            staging.clone() as Arc<dyn CacheStagingPort>,
            peer_client,
            upstream,
            peer_options,
        )?;
        if let Some(peer_cache) = &peer_cache {
            peer_service =
                peer_service.with_peer_cache(peer_cache.clone() as Arc<dyn CachePeerCachePort>);
        }
        if config.cache.build_through.enabled {
            let keypair = keypair.clone().ok_or_else(|| {
                NodError::config("cache.build_through requires a node identity keypair")
            })?;
            let iroh = iroh.cloned().ok_or_else(|| {
                NodError::config("cache.build_through requires the Iroh transport to be enabled")
            })?;
            if !peer_client_available {
                return Err(NodError::config(
                    "cache.build_through requires an Iroh outbound cache peer client",
                ));
            }
            let executor = IrohCacheBuildExecutor::new(config.clone(), keypair, iroh);
            peer_service = peer_service.with_build_through_executor(Arc::new(executor));
        }
        let snapshot_hints: Arc<dyn CacheAvailabilityHintPort> =
            Arc::new(SnapshotCacheAvailabilityHints::new(Arc::new(
                FileCoordinatorSnapshotStore::new(&config.state.root),
            )));
        peer_service = peer_service.with_availability_hints(snapshot_hints);
        let peer_service = Arc::new(peer_service);
        let (cleanup_shutdown, mut cleanup_rx) = watch::channel(false);
        let mut scrub_rx = cleanup_rx.clone();
        let cleanup_peer = peer_service.clone();
        let cleanup_interval = config.cache.stage.cleanup_interval_secs.max(1);
        let cleanup_join = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(cleanup_interval));
            interval.tick().await;
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        let _ = cleanup_peer.cleanup_expired().await;
                    }
                    changed = cleanup_rx.changed() => {
                        if changed.is_err() || *cleanup_rx.borrow() {
                            break;
                        }
                    }
                }
            }
        });

        let scrub_join = if config.cache.scrub.enabled {
            let scrub_service = service.clone();
            let scrub_namespace = namespace.clone();
            let scrub_config = config.cache.scrub.clone();
            Some(tokio::spawn(async move {
                let mut interval =
                    tokio::time::interval(Duration::from_secs(scrub_config.interval_secs.max(1)));
                interval.tick().await;
                loop {
                    tokio::select! {
                        _ = interval.tick() => {
                            let context = CacheOperationContext::system(None);
                            let report = scrub_service
                                .scrub(CacheScrubRequest {
                                    namespace: scrub_namespace.clone(),
                                    store_paths: Vec::new(),
                                    verify_variants: scrub_config.verify_variants,
                                    context: context.clone(),
                                })
                                .await;
                            if let Ok(report) = report {
                                if scrub_config.auto_repair && !report.ok {
                                    let _ = scrub_service
                                        .repair(CacheRepairRequest {
                                            namespace: scrub_namespace.clone(),
                                            store_paths: Vec::new(),
                                            verify_variants: scrub_config.verify_variants,
                                            dry_run: false,
                                            context,
                                        })
                                        .await;
                                }
                            }
                        }
                        changed = scrub_rx.changed() => {
                            if changed.is_err() || *scrub_rx.borrow() {
                                break;
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        let mut http_server = None;
        let mut http_addr = None;
        if config.cache.http.enabled {
            let http_config = HttpCacheServerConfig::from_node_config(config)?;
            let agent_store: Option<Arc<dyn AgentCredentialStorePort>> =
                if config.cache.http.allow_agent_tokens {
                    Some(Arc::new(FileAgentCredentialStore::new(&config.state.root)))
                } else {
                    None
                };
            let auth = HttpAuthConfig::load(
                config.cache.http.auth_file.as_deref(),
                config.cache.http.allow_agent_tokens,
                agent_store,
            )?;
            let server =
                HttpBinaryCacheServer::start(http_config, service.clone(), storage.clone(), auth)
                    .await?;
            http_addr = Some(server.local_addr());
            tracing::info!(
                namespace = %config.cache.namespace,
                listen = %server.local_addr(),
                "cache HTTP binary-cache listener started"
            );
            http_server = Some(server);
        }
        Ok(Self {
            storage,
            index,
            service,
            peer_service,
            peer_cache,
            staging,
            http: tokio::sync::Mutex::new(http_server),
            http_addr,
            namespace,
            cleanup_shutdown,
            cleanup_join: tokio::sync::Mutex::new(Some(cleanup_join)),
            scrub_join: tokio::sync::Mutex::new(scrub_join),
        })
    }

    /// Cache use-case service.
    pub fn service(&self) -> Arc<CacheService> {
        self.service.clone()
    }

    /// Peer serving/fetch/status service.
    pub fn peer_service(&self) -> Arc<CachePeerService> {
        self.peer_service.clone()
    }

    /// Local staging adapter.
    pub fn staging(&self) -> Arc<LocalCacheStaging> {
        self.staging.clone()
    }

    /// Optional Tier 1b peer-cache adapter.
    pub fn peer_cache(&self) -> Option<Arc<LocalPeerCache>> {
        self.peer_cache.clone()
    }

    /// Local storage adapter (typed as the storage port for generic callers).
    pub fn storage_port(&self) -> Arc<dyn CacheStoragePort> {
        self.storage.clone()
    }

    /// Local storage adapter.
    pub fn storage(&self) -> Arc<LocalCacheStorage> {
        self.storage.clone()
    }

    /// Local metadata index adapter.
    pub fn index(&self) -> Arc<RedbCacheIndex> {
        self.index.clone()
    }

    /// HTTP listener address when enabled.
    pub fn http_addr(&self) -> Option<std::net::SocketAddr> {
        self.http_addr
    }

    /// Configured default namespace.
    pub fn namespace(&self) -> &nod_domain::cache::CacheNamespace {
        &self.namespace
    }

    /// Shuts down the HTTP listener, cleanup task, cleans temporary files and
    /// flushes storage.
    pub async fn shutdown(&self) {
        let _ = self.cleanup_shutdown.send(true);
        if let Some(join) = self.cleanup_join.lock().await.take() {
            let _ = join.await;
        }
        if let Some(join) = self.scrub_join.lock().await.take() {
            let _ = join.await;
        }
        if let Some(server) = self.http.lock().await.take() {
            server.shutdown().await;
        }
        let _ = self.storage.cleanup_tmp().await;
    }
}

impl std::fmt::Debug for RuntimeCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeCache")
            .field("http_addr", &self.http_addr)
            .finish_non_exhaustive()
    }
}
