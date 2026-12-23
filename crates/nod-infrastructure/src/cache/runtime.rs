//! Runtime assembly for the namespace-scoped cache engine, opt-in HTTP
//! binary-cache listener and local adapters.

use std::sync::Arc;

use nod_application::cache::{CacheOperationContext, CacheService, CacheServiceOptions};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::agent_store::AgentCredentialStorePort;
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::cache::{
    CacheClockPort, CacheNixSignerPort, CachePorts, CacheStoragePort, SystemCacheClock,
};
use nod_domain::ports::events::EventSink;

use crate::cache::http::{HttpAuthConfig, HttpBinaryCacheServer, HttpCacheServerConfig};
use crate::cache::index::RedbCacheIndex;
use crate::cache::nix_export::LocalCacheNixExport;
use crate::cache::signer::FileCacheSigner;
use crate::cache::storage::LocalCacheStorage;
use crate::state::shared::ensure_state_layout;
use crate::state::FileAgentCredentialStore;

/// Running cache runtime owned by the daemon or a CLI cache command.
pub struct RuntimeCache {
    storage: Arc<LocalCacheStorage>,
    index: Arc<RedbCacheIndex>,
    service: Arc<CacheService>,
    http: tokio::sync::Mutex<Option<HttpBinaryCacheServer>>,
    http_addr: Option<std::net::SocketAddr>,
    namespace: nod_domain::cache::CacheNamespace,
}

impl RuntimeCache {
    /// Opens the configured cache storage/index, wires ports, configures the
    /// namespace and starts the opt-in HTTP listener when enabled.
    pub async fn start(
        config: &NodeConfig,
        keypair: Option<Arc<NodeKeypair>>,
        audit: Option<Arc<dyn AuditStorePort>>,
        events: Option<Arc<dyn EventSink>>,
        usage: Option<Arc<dyn nod_domain::ports::cache::CacheUsageSinkPort>>,
    ) -> Result<Self, NodError> {
        if !config.cache.enabled {
            return Err(NodError::config(
                "cache is disabled; set [cache] enabled = true",
            ));
        }
        config.cache.validate()?;
        ensure_state_layout(&config.state.root).map_err(|error| {
            NodError::config(format!(
                "cannot prepare state directory {}: {error}",
                config.state.root.display()
            ))
        })?;
        let cache_dir = config.cache.resolved_cache_dir(&config.state);
        let storage = Arc::new(LocalCacheStorage::open(&cache_dir)?);
        let index = Arc::new(RedbCacheIndex::open(cache_dir.join("metadata.redb"))?);
        let signer = if config.cache.signing_key_paths.is_empty() {
            None
        } else {
            Some(
                FileCacheSigner::from_paths(&config.cache.signing_key_paths)?
                    as Arc<dyn CacheNixSignerPort>,
            )
        };
        let ports = CachePorts {
            index: index.clone(),
            storage: storage.clone(),
            data: storage.clone(),
            nix_export: Some(Arc::new(LocalCacheNixExport::new(
                config.artifacts.nix_store_root.clone(),
            ))),
            signer,
            clock: Arc::new(SystemCacheClock),
            usage: usage.unwrap_or_else(|| Arc::new(nod_domain::ports::cache::NoopCacheUsageSink)),
            trust_source: None,
            peer_discovery: None,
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
        let mut service = CacheService::new(ports, options);
        if let Some(keypair) = keypair {
            service = service.with_node_signer(keypair);
        }
        if let Some(audit) = audit {
            service = service.with_audit_store(audit);
        }
        if let Some(events) = events {
            service = service.with_event_sink(events);
        }
        let now = <SystemCacheClock as CacheClockPort>::now(&SystemCacheClock);
        let namespace_record = config.cache.namespace_record(now)?;
        service
            .configure_namespace(namespace_record, &CacheOperationContext::system(None))
            .await?;
        let _ = service.cleanup_expired().await;
        let service = Arc::new(service);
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
            http: tokio::sync::Mutex::new(http_server),
            http_addr,
            namespace: config.cache.parsed_namespace()?,
        })
    }

    /// Cache use-case service.
    pub fn service(&self) -> Arc<CacheService> {
        self.service.clone()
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

    /// Shuts down the HTTP listener, cleans staging files and flushes storage.
    pub async fn shutdown(&self) {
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
