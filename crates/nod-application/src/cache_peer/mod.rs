//! Peer cache serving (Tier 0/Tier 2), bounded Tier 1 staging integration,
//! peer status/availability and the in-memory policy/state for the
//! multi-source fetch pipeline. Zero I/O: every adapter sits behind ports.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use async_trait::async_trait;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::config::{CacheFetchConfig, CacheStageConfig, StoreServeConfig};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::{store_path_hash, verify_nix_fingerprint};
use nod_domain::cache::peer::*;
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::node_config::{HttpCacheConfig, NodeConfig};
use nod_domain::ports::cache::{CacheNixExportPort, CachePeerDiscoveryPort};
use nod_domain::ports::cache_peer::{
    CachePeerChunkStream, CachePeerClientPort, CachePeerServePort, CacheStagingPort,
    CacheUpstreamHttpPort,
};
use nod_domain::time::Timestamp;

use crate::cache::{CacheOperationContext, CacheService};

mod fetch;
pub use fetch::{select_fetch_sources, FetchSource};

/// Runtime policy/options for the peer cache service derived from node
/// configuration.
#[derive(Debug, Clone, Default)]
pub struct CachePeerServiceOptions {
    /// Whether retained Tier 2 cache serving is enabled.
    pub tier2_serving_enabled: bool,
    /// Tier 0 local-store serving configuration (after capability gating).
    pub store_serve: StoreServeConfig,
    /// Parsed Tier 0 allowed namespaces.
    pub serve_namespaces: BTreeSet<CacheNamespace>,
    /// Tier 0 explicit allowed store paths (empty = all in allowed namespaces).
    pub allow_store_paths: BTreeSet<String>,
    /// Tier 1 staging configuration values surfaced in status/startup.
    pub stage: CacheStageConfig,
    /// Fetch/source-selection bounds.
    pub fetch: CacheFetchConfig,
    /// Explicit upstream HTTP binary caches (charged in configured order).
    pub upstream_http_caches: Vec<HttpCacheConfig>,
}

impl CachePeerServiceOptions {
    /// Builds options from the strict node configuration and enabled
    /// capabilities.
    pub fn from_node_config(config: &NodeConfig) -> Result<Self, NodError> {
        config.cache.validate()?;
        config.store.serve.validate()?;
        let serve_namespaces = config.store.serve.parsed_namespaces()?;
        let allow_store_paths = config
            .store
            .serve
            .allow_store_paths
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>();
        let cache_cap = config
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == builtin::CACHE_SERVE);
        let serve_cap = config
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == builtin::STORE_SERVE);
        Ok(Self {
            tier2_serving_enabled: config.cache.enabled && cache_cap,
            store_serve: StoreServeConfig {
                enabled: config.store.serve.enabled && serve_cap,
                ..config.store.serve.clone()
            },
            serve_namespaces,
            allow_store_paths,
            stage: config.cache.stage.clone(),
            fetch: config.cache.fetch.clone(),
            upstream_http_caches: config.cache.upstream_http_caches.clone(),
        })
    }

    pub(super) fn validate(&self) -> Result<(), NodError> {
        self.store_serve.validate()?;
        self.stage.validate()?;
        self.fetch.validate()?;
        for upstream in &self.upstream_http_caches {
            upstream.validate()?;
        }
        Ok(())
    }
}

/// Request to fetch and import a cached store path/closure.
#[derive(Debug, Clone)]
pub struct CacheFetchRequest {
    /// Namespace to fetch from.
    pub namespace: CacheNamespace,
    /// Root Nix store path.
    pub store_path: String,
    /// Fetch the complete reference closure. References are always required
    /// for a valid Nix import; `false` fails if a reference is not already
    /// present locally instead of fetching it.
    pub closure: bool,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

/// Request to list peer/tier status for a namespace.
#[derive(Debug, Clone, Default)]
pub struct CachePeersRequest {
    /// Namespace to report.
    pub namespace: CacheNamespace,
}

#[derive(Debug, Clone)]
struct CachedTier0Manifest {
    manifest: CacheManifest,
    manifest_hash: ArtifactHash,
    sequence: u64,
}

pub(super) struct PeerState {
    tier0_manifests: BTreeMap<(String, String), CachedTier0Manifest>,
    sequence: u64,
    pub(super) availability: CacheAvailabilityTable,
    pub(super) blacklist: BTreeMap<String, Timestamp>,
    rate_windows: BTreeMap<NodeId, (i64, u32)>,
    active_peer_requests: BTreeMap<NodeId, u32>,
    gc_root_leases: u64,
}

impl PeerState {
    fn new(availability_max_entries: usize) -> Self {
        Self {
            tier0_manifests: BTreeMap::new(),
            sequence: 0,
            availability: CacheAvailabilityTable::new(availability_max_entries),
            blacklist: BTreeMap::new(),
            rate_windows: BTreeMap::new(),
            active_peer_requests: BTreeMap::new(),
            gc_root_leases: 0,
        }
    }

    fn cache_tier0_manifest(
        &mut self,
        key: (String, String),
        entry: CachedTier0Manifest,
        max: usize,
    ) {
        self.tier0_manifests.insert(key, entry);
        while self.tier0_manifests.len() > max.max(1) {
            let Some(victim) = self
                .tier0_manifests
                .iter()
                .min_by_key(|(_, entry)| entry.sequence)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.tier0_manifests.remove(&victim);
        }
    }
}

pub(super) struct PeerRequestGuard {
    state: Arc<StdMutex<PeerState>>,
    peer: NodeId,
}

impl Drop for PeerRequestGuard {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = state.active_peer_requests.get_mut(&self.peer) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                state.active_peer_requests.remove(&self.peer);
            }
        }
    }
}

pub(super) struct PeerDeps {
    pub(super) cache: Arc<CacheService>,
    pub(super) staging: Arc<dyn CacheStagingPort>,
    pub(super) client: Option<Arc<dyn CachePeerClientPort>>,
    pub(super) upstream: Option<Arc<dyn CacheUpstreamHttpPort>>,
    pub(super) discovery: Option<Arc<dyn CachePeerDiscoveryPort>>,
    pub(super) options: CachePeerServiceOptions,
    pub(super) export_semaphore: Arc<Semaphore>,
    pub(super) state: Arc<StdMutex<PeerState>>,
}

impl PeerDeps {
    pub(super) fn context(
        &self,
        peer: Option<NodeId>,
        request_id: Option<String>,
    ) -> CacheOperationContext {
        let mut context = CacheOperationContext::system(request_id);
        context.actor_label = peer.map(|id| format!("peer:{}", id.fingerprint()));
        context
    }

    fn tier0_status(&self, _metrics: &CacheMetrics) -> CacheTier0Status {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let active_permits = (self.options.store_serve.max_concurrent_exports as usize)
            .saturating_sub(self.export_semaphore.available_permits());
        CacheTier0Status {
            enabled: self.options.store_serve.enabled,
            namespaces: self.options.serve_namespaces.iter().cloned().collect(),
            allow_all_paths: self.options.allow_store_paths.is_empty(),
            allowed_store_paths: self.options.allow_store_paths.len() as u64,
            max_concurrent_exports: self.options.store_serve.max_concurrent_exports,
            active_exports: active_permits as u32,
            max_requests_per_sec: self.options.store_serve.max_requests_per_sec,
            max_bandwidth_bytes_per_sec: self.options.store_serve.max_bandwidth_bytes_per_sec,
            manifest_cache_entries: self.options.store_serve.manifest_cache_entries,
            cached_manifests: state.tier0_manifests.len() as u64,
            gc_root_leases_active: state.gc_root_leases,
        }
    }

    pub(super) fn record_availability(&self, record: CacheAvailabilityRecord) {
        let now = self.cache.now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = state.availability.record(record, now);
    }

    pub(super) fn quarantine_source(&self, key: &str) {
        let until = self.cache.now()
            + chrono::Duration::seconds(
                i64::try_from(self.options.fetch.quarantine_secs).unwrap_or(i64::MAX),
            );
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.blacklist.insert(key.to_string(), until);
    }

    pub(super) fn blacklist_snapshot(&self) -> BTreeMap<String, Timestamp> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .blacklist
            .clone()
    }

    pub(super) async fn record_peer_denied(
        &self,
        namespace: &CacheNamespace,
        peer: NodeId,
        reason: &str,
    ) {
        let context = self.context(Some(peer), None);
        let started = Instant::now();
        let delta = CacheMetrics {
            peer: CachePeerMetrics {
                peer_denied: 1,
                tier0_denied: 1,
                ..Default::default()
            },
            ..Default::default()
        };
        if self.cache.namespace_record_checked(namespace).await.is_ok() {
            let _ = self.cache.add_metrics_checked(namespace, &delta).await;
        }
        self.cache.publish_event(Event::CachePeerDenied {
            namespace: namespace.to_string(),
            peer_node_id: peer.to_hex(),
            reason: reason.to_string(),
        });
        let _ = self
            .cache
            .audit_cache_operation(
                &context,
                "cache.serve",
                "peer",
                "denied",
                format!(
                    "namespace={} peer={} reason={reason}",
                    namespace,
                    peer.fingerprint()
                ),
                started,
            )
            .await;
    }

    pub(super) async fn authorize_peer_request(
        &self,
        peer: NodeId,
        namespace: &CacheNamespace,
    ) -> Result<(CachePeerGrant, PeerRequestGuard), NodError> {
        let grant = match &self.discovery {
            Some(discovery) => discovery.authorize(namespace, &peer).await?,
            None => None,
        };
        let Some(grant) = grant else {
            self.record_peer_denied(namespace, peer, "no_grant").await;
            return Err(NodError::unauthorized(
                "peer is not authorized for this cache namespace",
            ));
        };
        let now_secs = self.cache.now().timestamp();
        let rate_limited = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if self.options.store_serve.max_requests_per_sec > 0 {
                let entry = state.rate_windows.entry(peer).or_insert((now_secs, 0));
                if entry.0 != now_secs {
                    *entry = (now_secs, 0);
                }
                if entry.1 >= self.options.store_serve.max_requests_per_sec {
                    true
                } else {
                    entry.1 = entry.1.saturating_add(1);
                    false
                }
            } else {
                false
            }
        };
        if rate_limited {
            self.record_peer_denied(namespace, peer, "rate_limited")
                .await;
            return Err(NodError::rate_limited(
                "peer cache request rate limit exceeded",
                Some(1),
            ));
        }
        let busy = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let active = state.active_peer_requests.get(&peer).copied().unwrap_or(0);
            if active >= grant.max_concurrent_requests.max(1) {
                true
            } else {
                state
                    .active_peer_requests
                    .insert(peer, active.saturating_add(1));
                false
            }
        };
        if busy {
            return Err(NodError::busy(
                "peer concurrent cache request limit reached",
            ));
        }
        Ok((
            grant,
            PeerRequestGuard {
                state: self.state.clone(),
                peer,
            },
        ))
    }

    pub(super) fn store_serve_allowed(&self, namespace: &CacheNamespace, store_path: &str) -> bool {
        self.options.store_serve.enabled
            && self.options.serve_namespaces.contains(namespace)
            && (self.options.allow_store_paths.is_empty()
                || self.options.allow_store_paths.contains(store_path))
    }

    fn bandwidth_cap(&self, grant: &CachePeerGrant) -> u64 {
        combine_bandwidth_cap(
            self.options.store_serve.max_bandwidth_bytes_per_sec,
            grant.max_bytes_per_sec,
        )
    }

    async fn record_tier0_success(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        chunks: u64,
        bytes: u64,
    ) {
        let _ = self
            .cache
            .add_metrics_checked(
                namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        tier0_exports: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        self.cache.publish_event(Event::CacheTier0Exported {
            namespace: namespace.to_string(),
            store_path_hash: store_path_hash(store_path).unwrap_or("unknown").to_string(),
            chunks,
            bytes,
        });
    }

    async fn record_tier0_failure(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        reason: &str,
    ) {
        let _ = self
            .cache
            .add_metrics_checked(
                namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        tier0_failures: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        self.cache.publish_event(Event::CacheTier0Failed {
            namespace: namespace.to_string(),
            store_path_hash: store_path_hash(store_path).unwrap_or("unknown").to_string(),
            reason: reason.to_string(),
        });
    }

    async fn lookup_cached_tier0(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<(CacheManifest, ArtifactHash)>, NodError> {
        let key = (namespace.as_str().to_string(), store_path.to_string());
        let cached = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .tier0_manifests
                .get(&key)
                .map(|entry| (entry.manifest.clone(), entry.manifest_hash))
        };
        let Some((manifest, manifest_hash)) = cached else {
            return Ok(None);
        };
        let nix_export = self.cache.ports().nix_export.clone().ok_or_else(|| {
            NodError::artifact(
                "cache.nix_unavailable",
                "no Nix NAR export adapter is bound",
            )
        })?;
        if !nix_export.has_store_path(store_path).await? {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tier0_manifests.remove(&key);
            return Ok(None);
        }
        let paths = nix_export.query_paths(store_path, false).await?;
        let metadata = paths
            .iter()
            .find(|entry| entry.store_path == store_path)
            .ok_or_else(|| {
                NodError::artifact("cache.tier0.missing", "local store path is missing")
            })?;
        if metadata.nar_hash != manifest.nar_hash || metadata.nar_size != manifest.nar_size {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tier0_manifests.remove(&key);
            return Err(NodError::artifact(
                "cache.conflict",
                "local store path NAR hash changed since manifest was cached",
            ));
        }
        Ok(Some((manifest, manifest_hash)))
    }

    async fn compute_tier0_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        permit: OwnedSemaphorePermit,
    ) -> Result<(CacheManifest, ArtifactHash), NodError> {
        let result = self
            .compute_tier0_manifest_inner(namespace, store_path, permit)
            .await;
        match result {
            Ok((manifest, hash)) => {
                self.record_tier0_success(
                    namespace,
                    store_path,
                    manifest.chunks.len() as u64,
                    manifest.nar_size,
                )
                .await;
                let key = (namespace.as_str().to_string(), store_path.to_string());
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.sequence = state.sequence.saturating_add(1);
                let sequence = state.sequence;
                state.cache_tier0_manifest(
                    key,
                    CachedTier0Manifest {
                        manifest: manifest.clone(),
                        manifest_hash: hash,
                        sequence,
                    },
                    self.options.store_serve.manifest_cache_entries as usize,
                );
                Ok((manifest, hash))
            }
            Err(error) => {
                let reason = error_code(&error);
                self.record_tier0_failure(namespace, store_path, reason)
                    .await;
                Err(error)
            }
        }
    }

    async fn compute_tier0_manifest_inner(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        _permit: OwnedSemaphorePermit,
    ) -> Result<(CacheManifest, ArtifactHash), NodError> {
        let nix_export = self.cache.ports().nix_export.clone().ok_or_else(|| {
            NodError::artifact(
                "cache.nix_unavailable",
                "no Nix NAR export adapter is bound",
            )
        })?;
        let storage = self.cache.ports().storage.clone();
        let data = self.cache.ports().data.clone();
        let limits = self.cache.options().limits.clone();
        let chunking = self.cache.options().chunking;
        let lease = nix_export.acquire_gc_root(store_path).await?;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.gc_root_leases = state.gc_root_leases.saturating_add(1);
        }
        let result: Result<CacheManifest, NodError> = async {
            let paths = nix_export.query_paths(store_path, false).await?;
            let metadata = paths
                .iter()
                .find(|entry| entry.store_path == store_path)
                .cloned()
                .ok_or_else(|| {
                    NodError::artifact("cache.tier0.missing", "local store path is missing")
                })?;
            metadata.validate()?;
            if metadata.nar_size > limits.max_nar_bytes {
                return Err(ArtifactError::LimitExceeded(format!(
                    "local NAR size {} exceeds cache limit {}",
                    metadata.nar_size, limits.max_nar_bytes
                ))
                .into());
            }
            let temp = storage.create_temp_file("tier0").await?;
            let scan_result: Result<CacheManifest, NodError> = async {
                nix_export.export_nar(&metadata, &temp, &limits).await?;
                let scan = data
                    .scan_nar_file(
                        &temp,
                        chunking,
                        &limits,
                        Some(metadata.nar_hash),
                        Some(metadata.nar_size),
                    )
                    .await?;
                let manifest = CacheManifest::new(
                    namespace.clone(),
                    store_path.to_string(),
                    scan.nar_hash,
                    scan.nar_size,
                    chunking,
                    scan.chunks,
                    metadata.references.clone(),
                    metadata.deriver.clone(),
                    metadata.ca.clone(),
                    metadata.signatures.clone(),
                    CacheProvenance {
                        builder_node_id: self.cache.node_signer_id(),
                        builder: Some("nix-store".into()),
                        derivation: metadata.deriver.clone(),
                        inputs_hash: None,
                        built_at: None,
                        source: Some("tier0".into()),
                        metadata: Default::default(),
                    },
                    self.cache.now(),
                );
                manifest.validate(&limits)?;
                Ok(manifest)
            }
            .await;
            let _ = storage.remove_temp_file(&temp).await;
            scan_result
        }
        .await;
        let release = nix_export.release_gc_root(&lease).await;
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.gc_root_leases = state.gc_root_leases.saturating_sub(1);
        }
        let manifest = result?;
        release?;
        let (manifest, hash) = self
            .cache
            .finalize_local_manifest(namespace, manifest)
            .await?;
        Ok((manifest, hash))
    }

    async fn ensure_tier0_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<(CacheManifest, ArtifactHash), NodError> {
        if let Some(cached) = self.lookup_cached_tier0(namespace, store_path).await? {
            return Ok(cached);
        }
        let permit = self
            .export_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| NodError::artifact("cache.tier0.busy", "Tier 0 export cap closed"))?;
        self.compute_tier0_manifest(namespace, store_path, permit)
            .await
    }

    async fn peer_manifest_inner(
        &self,
        peer: NodeId,
        query: CachePeerManifestQuery,
    ) -> Result<CachePeerManifestData, NodError> {
        validate_peer_manifest_query(&query)?;
        let (_grant, guard) = self.authorize_peer_request(peer, &query.namespace).await?;
        let entry = if self.options.tier2_serving_enabled {
            self.cache
                .lookup_manifest(&query.namespace, &query.store_path)
                .await?
        } else {
            None
        };
        let (manifest, manifest_hash, tier) = if let Some(entry) = entry {
            (entry.manifest, entry.manifest_hash, CacheTier::Tier2)
        } else if self.store_serve_allowed(&query.namespace, &query.store_path) {
            let (manifest, hash) = self
                .ensure_tier0_manifest(&query.namespace, &query.store_path)
                .await?;
            (manifest, hash, CacheTier::Tier0)
        } else {
            return Err(NodError::artifact(
                "cache.not_found",
                "store path is not available in the requested namespace",
            ));
        };
        drop(guard);
        let _ = self
            .cache
            .add_metrics_checked(
                &query.namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        peer_manifest_requests: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        Ok(CachePeerManifestData {
            request_id: query.request_id,
            namespace: query.namespace,
            store_path: query.store_path,
            manifest,
            manifest_hash,
            tier,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_tier0_stream(
        &self,
        namespace: CacheNamespace,
        store_path: String,
        query: CachePeerChunkQuery,
        manifest: CacheManifest,
        manifest_hash: ArtifactHash,
        grant: CachePeerGrant,
        guard: PeerRequestGuard,
        _context: CacheOperationContext,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let indices = requested_indices(&manifest, &query.chunks)?;
        let nix_export = self.cache.ports().nix_export.clone().ok_or_else(|| {
            NodError::artifact(
                "cache.nix_unavailable",
                "no Nix NAR export adapter is bound",
            )
        })?;
        let storage = self.cache.ports().storage.clone();
        let data = self.cache.ports().data.clone();
        let limits = self.cache.options().limits.clone();
        let permit = self
            .export_semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| NodError::artifact("cache.tier0.busy", "Tier 0 export cap closed"))?;
        let started = Instant::now();
        let result: Result<Box<dyn CachePeerChunkStream>, NodError> = async {
            let lease = nix_export.acquire_gc_root(&store_path).await?;
            {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.gc_root_leases = state.gc_root_leases.saturating_add(1);
            }
            let _ = started;
            let export_result: Result<PathBuf, NodError> = async {
                let temp = storage.create_temp_file("tier0-serve").await?;
                let inner: Result<(), NodError> = async {
                    let paths = nix_export.query_paths(&store_path, false).await?;
                    let metadata = paths
                        .iter()
                        .find(|entry| entry.store_path == store_path)
                        .cloned()
                        .ok_or_else(|| {
                            NodError::artifact("cache.tier0.missing", "local store path is missing")
                        })?;
                    metadata.validate()?;
                    nix_export.export_nar(&metadata, &temp, &limits).await?;
                    let spec = ChunkingSpec::parse(&manifest.chunking).map_err(|error| {
                        NodError::artifact("cache.tier0.unsupported_chunking", error.to_string())
                    })?;
                    let scan = data
                        .scan_nar_file(
                            &temp,
                            spec,
                            &limits,
                            Some(manifest.nar_hash),
                            Some(manifest.nar_size),
                        )
                        .await?;
                    if scan.chunks != manifest.chunks {
                        return Err(NodError::artifact(
                            "cache.tier0.parity",
                            "on-demand NAR chunking does not match the manifest chunk map",
                        ));
                    }
                    Ok(())
                }
                .await;
                match inner {
                    Ok(()) => Ok(temp),
                    Err(error) => {
                        let _ = storage.remove_temp_file(&temp).await;
                        Err(error)
                    }
                }
            }
            .await;
            match export_result {
                Ok(temp) => {
                    let resources = Tier0StreamResources {
                        cache: self.cache.clone(),
                        state: self.state.clone(),
                        nix_export,
                        storage: storage.clone(),
                        temp_path: temp,
                        lease,
                        permit,
                        _guard: guard,
                        namespace: namespace.clone(),
                        bandwidth_limit: self.bandwidth_cap(&grant),
                    };
                    let stream: Box<dyn CachePeerChunkStream> = Box::new(Tier0PeerChunkStream {
                        resources: Some(resources),
                        manifest,
                        manifest_hash,
                        store_path,
                        namespace,
                        request_id: query.request_id,
                        indices,
                        position: 0,
                        chunks_sent: 0,
                        bytes_sent: 0,
                    });
                    Ok(stream)
                }
                Err(error) => {
                    let _ = nix_export.release_gc_root(&lease).await;
                    {
                        let mut state = self
                            .state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.gc_root_leases = state.gc_root_leases.saturating_sub(1);
                    }
                    self.record_tier0_failure(&namespace, &store_path, error_code(&error))
                        .await;
                    Err(error)
                }
            }
        }
        .await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_tier2_stream(
        &self,
        namespace: CacheNamespace,
        store_path: String,
        query: CachePeerChunkQuery,
        entry: StoredManifestEntry,
        grant: CachePeerGrant,
        guard: PeerRequestGuard,
        context: CacheOperationContext,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let indices = requested_indices(&entry.manifest, &query.chunks)?;
        let stream = Tier2PeerChunkStream {
            cache: self.cache.clone(),
            manifest: entry.manifest,
            manifest_hash: entry.manifest_hash,
            store_path,
            namespace,
            request_id: query.request_id,
            indices,
            position: 0,
            chunks_sent: 0,
            bytes_sent: 0,
            guard: Some(guard),
            context,
            closed: false,
            started: Instant::now(),
            bandwidth_limit: self.bandwidth_cap(&grant),
        };
        Ok(Box::new(stream))
    }

    async fn peer_chunks_inner(
        &self,
        peer: NodeId,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        validate_peer_chunk_query(&query)?;
        let (grant, guard) = self.authorize_peer_request(peer, &query.namespace).await?;
        let context = self.context(Some(peer), Some(query.request_id.clone()));
        let entry = if self.options.tier2_serving_enabled {
            self.cache
                .lookup_manifest(&query.namespace, &query.store_path)
                .await?
        } else {
            None
        };
        if let Some(entry) = entry {
            if entry.manifest_hash != query.manifest_hash {
                return Err(NodError::artifact(
                    "cache.not_found",
                    "manifest hash does not match the active namespace manifest",
                ));
            }
            return self
                .open_tier2_stream(
                    query.namespace.clone(),
                    query.store_path.clone(),
                    query,
                    entry,
                    grant,
                    guard,
                    context,
                )
                .await;
        }
        if !self.store_serve_allowed(&query.namespace, &query.store_path) {
            return Err(NodError::artifact(
                "cache.not_found",
                "store path is not available in the requested namespace",
            ));
        }
        let (manifest, manifest_hash) = self
            .ensure_tier0_manifest(&query.namespace, &query.store_path)
            .await?;
        if manifest_hash != query.manifest_hash {
            return Err(NodError::artifact(
                "cache.not_found",
                "manifest hash does not match the on-demand manifest",
            ));
        }
        self.open_tier0_stream(
            query.namespace.clone(),
            query.store_path.clone(),
            query,
            manifest,
            manifest_hash,
            grant,
            guard,
            context,
        )
        .await
    }

    async fn resolve_upstream_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        config: &HttpCacheConfig,
        upstream: &Arc<dyn CacheUpstreamHttpPort>,
        expected_hash: Option<&ArtifactHash>,
    ) -> Result<Option<(CacheManifest, ArtifactHash)>, NodError> {
        let limits = self.cache.options().limits.clone();
        let record = self.cache.namespace_record_checked(namespace).await?;
        let timeout = std::time::Duration::from_secs(self.options.fetch.request_timeout_secs);
        let info = match tokio::time::timeout(
            timeout,
            upstream.fetch_narinfo(config, store_path, &limits),
        )
        .await
        {
            Ok(result) => result?,
            Err(_) => return Err(NodError::timeout("upstream narinfo request timed out")),
        };
        let Some(info) = info else {
            return Ok(None);
        };
        verify_upstream_narinfo_trust(&record.trust, &info)?;
        let storage = self.cache.ports().storage.clone();
        let data = self.cache.ports().data.clone();
        let chunking = self.cache.options().chunking;
        let temp = storage.create_temp_file("upstream-manifest").await?;
        let result: Result<(CacheManifest, ArtifactHash), NodError> = async {
            upstream.download_nar(config, &info, &temp, &limits).await?;
            let scan = data
                .scan_nar_file(
                    &temp,
                    chunking,
                    &limits,
                    Some(info.nar_hash),
                    Some(info.nar_size),
                )
                .await?;
            let references: Vec<String> = info
                .references
                .iter()
                .map(|base| format!("/nix/store/{base}"))
                .collect();
            let deriver = info.deriver_store_path()?;
            let manifest = CacheManifest::new(
                namespace.clone(),
                store_path.to_string(),
                scan.nar_hash,
                scan.nar_size,
                chunking,
                scan.chunks,
                references,
                deriver.clone(),
                info.ca.clone(),
                info.sigs.clone(),
                CacheProvenance {
                    builder_node_id: self.cache.node_signer_id(),
                    builder: Some("nix-binary-cache".into()),
                    derivation: deriver,
                    inputs_hash: None,
                    built_at: None,
                    source: Some("upstream_http".into()),
                    metadata: Default::default(),
                },
                self.cache.now(),
            );
            let (manifest, hash) = self
                .cache
                .finalize_local_manifest(namespace, manifest)
                .await?;
            if expected_hash.is_some_and(|expected| expected != &hash) {
                return Err(NodError::artifact(
                    "cache.conflict",
                    "upstream manifest hash does not match the requested hash",
                ));
            }
            Ok((manifest, hash))
        }
        .await;
        let _ = storage.remove_temp_file(&temp).await;
        result.map(Some)
    }
}

/// Peer cache orchestration service.
pub struct CachePeerService {
    pub(super) deps: Arc<PeerDeps>,
    pub(super) fetch_locks: Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
}

impl std::fmt::Debug for CachePeerService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachePeerService")
            .field("options", &self.deps.options)
            .finish_non_exhaustive()
    }
}

impl CachePeerService {
    /// Builds a peer cache service over the cache engine, staging adapter,
    /// optional outbound client/upstream adapter and peer directory.
    pub fn new(
        cache: Arc<CacheService>,
        staging: Arc<dyn CacheStagingPort>,
        client: Option<Arc<dyn CachePeerClientPort>>,
        upstream: Option<Arc<dyn CacheUpstreamHttpPort>>,
        options: CachePeerServiceOptions,
    ) -> Result<Self, NodError> {
        options.validate()?;
        let discovery = cache.ports().peer_discovery.clone();
        let state = Arc::new(StdMutex::new(PeerState::new(
            options.fetch.availability_max_entries as usize,
        )));
        let export_semaphore = Arc::new(Semaphore::new(
            options.store_serve.max_concurrent_exports as usize,
        ));
        Ok(Self {
            deps: Arc::new(PeerDeps {
                cache,
                staging,
                client,
                upstream,
                discovery,
                options,
                export_semaphore,
                state,
            }),
            fetch_locks: Mutex::new(BTreeMap::new()),
        })
    }

    /// Effective peer cache options.
    pub fn options(&self) -> &CachePeerServiceOptions {
        &self.deps.options
    }

    /// Extended cache status including Tier 0 and Tier 1 snapshots.
    pub async fn status(
        &self,
        namespace: &CacheNamespace,
        http_listen: Option<String>,
    ) -> Result<CacheStatus, NodError> {
        let mut status = self.deps.cache.status(namespace, http_listen).await?;
        status.tier0 = self.deps.tier0_status(&status.metrics);
        status.staging = self.deps.staging.stats().await?;
        Ok(status)
    }

    /// Peer/availability report for one namespace.
    pub async fn peers(&self, request: CachePeersRequest) -> Result<CachePeersReport, NodError> {
        let namespace = request.namespace;
        let record = self.deps.cache.namespace_record_checked(&namespace).await?;
        let now = self.deps.cache.now();
        let peers = match &self.deps.discovery {
            Some(discovery) => discovery.list_peers(Some(&namespace), now).await?,
            None => Vec::new(),
        };
        let availability = {
            let mut state = self
                .deps
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.availability.list(now, Some(&namespace), None)
        };
        let metrics = self
            .deps
            .cache
            .ports()
            .index
            .metrics(&namespace)
            .await
            .unwrap_or_default();
        let status = self.status(&namespace, None).await?;
        Ok(CachePeersReport {
            namespace,
            peers,
            availability,
            tier0: status.tier0,
            staging: status.staging,
            quota: record.quota,
            metrics,
        })
    }

    /// Cleans expired staging entries and availability hints.
    pub async fn cleanup_expired(&self) -> Result<CacheStageCleanupReport, NodError> {
        let now = self.deps.cache.now();
        let report = self.deps.staging.cleanup_expired().await?;
        {
            let mut state = self
                .deps
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = state.availability.expire(now);
            state.blacklist.retain(|_, until| now < *until);
            state
                .rate_windows
                .retain(|_, (secs, _)| *secs >= now.timestamp());
        }
        if report.chunks_removed > 0 {
            self.deps.cache.publish_event(Event::CacheStageEvicted {
                chunks: report.chunks_removed,
                bytes: report.bytes_reclaimed,
            });
        }
        Ok(report)
    }
}

#[async_trait]
impl CachePeerServePort for CachePeerService {
    async fn peer_manifest(
        &self,
        peer: NodeId,
        query: CachePeerManifestQuery,
    ) -> Result<CachePeerManifestData, NodError> {
        self.deps.peer_manifest_inner(peer, query).await
    }

    async fn peer_chunks(
        &self,
        peer: NodeId,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        self.deps.peer_chunks_inner(peer, query).await
    }
}

struct Tier0StreamResources {
    cache: Arc<CacheService>,
    state: Arc<StdMutex<PeerState>>,
    nix_export: Arc<dyn CacheNixExportPort>,
    storage: Arc<dyn nod_domain::ports::cache::CacheStoragePort>,
    temp_path: PathBuf,
    lease: CacheGcRootLease,
    permit: OwnedSemaphorePermit,
    _guard: PeerRequestGuard,
    namespace: CacheNamespace,
    bandwidth_limit: u64,
}

struct Tier0PeerChunkStream {
    resources: Option<Tier0StreamResources>,
    manifest: CacheManifest,
    manifest_hash: ArtifactHash,
    store_path: String,
    namespace: CacheNamespace,
    request_id: String,
    indices: Vec<u32>,
    position: usize,
    chunks_sent: u32,
    bytes_sent: u64,
}

#[async_trait]
impl CachePeerChunkStream for Tier0PeerChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        let Some(resources) = &self.resources else {
            return Ok(None);
        };
        if self.position >= self.indices.len() {
            return Ok(None);
        }
        let index = self.indices[self.position];
        self.position += 1;
        let chunk = self.manifest.chunks.get(index as usize).ok_or_else(|| {
            NodError::artifact("cache.tier0.invalid", "chunk index out of manifest bounds")
        })?;
        let data = resources
            .storage
            .read_temp_range(&resources.temp_path, chunk.offset, chunk.raw_len)
            .await?;
        if data.len() as u64 != chunk.raw_len {
            return Err(ArtifactError::HashMismatch {
                expected: format!("{} bytes", chunk.raw_len),
                actual: format!("{} bytes", data.len()),
            }
            .into());
        }
        let actual = ArtifactHash::of_bytes(&data);
        if actual != chunk.content_hash {
            return Err(ArtifactError::HashMismatch {
                expected: chunk.content_hash.to_hex(),
                actual: actual.to_hex(),
            }
            .into());
        }
        self.chunks_sent = self.chunks_sent.saturating_add(1);
        self.bytes_sent = self.bytes_sent.saturating_add(chunk.raw_len);
        Ok(Some(CachePeerChunkData {
            request_id: self.request_id.clone(),
            namespace: self.namespace.clone(),
            store_path: self.store_path.clone(),
            manifest_hash: self.manifest_hash,
            chunk_index: index,
            content_hash: chunk.content_hash,
            raw_len: chunk.raw_len,
            data,
        }))
    }

    async fn close(&mut self) -> Result<(), NodError> {
        let Some(resources) = self.resources.take() else {
            return Ok(());
        };
        let release = resources.nix_export.release_gc_root(&resources.lease).await;
        {
            let mut state = resources
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.gc_root_leases = state.gc_root_leases.saturating_sub(1);
        }
        let _ = resources
            .storage
            .remove_temp_file(&resources.temp_path)
            .await;
        let _ = resources
            .cache
            .add_metrics_checked(
                &resources.namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        peer_chunk_requests: 1,
                        tier0_served_bytes: self.bytes_sent,
                        tier0_served_chunks: self.chunks_sent as u64,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        drop(resources.permit);
        release
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.resources
            .as_ref()
            .map(|resources| resources.bandwidth_limit)
            .unwrap_or(0)
    }
}

struct Tier2PeerChunkStream {
    cache: Arc<CacheService>,
    manifest: CacheManifest,
    manifest_hash: ArtifactHash,
    store_path: String,
    namespace: CacheNamespace,
    request_id: String,
    indices: Vec<u32>,
    position: usize,
    chunks_sent: u32,
    bytes_sent: u64,
    guard: Option<PeerRequestGuard>,
    context: CacheOperationContext,
    closed: bool,
    started: Instant,
    bandwidth_limit: u64,
}

#[async_trait]
impl CachePeerChunkStream for Tier2PeerChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        if self.closed || self.position >= self.indices.len() {
            return Ok(None);
        }
        let index = self.indices[self.position];
        self.position += 1;
        let chunk = self.manifest.chunks.get(index as usize).ok_or_else(|| {
            NodError::artifact("cache.tier2.invalid", "chunk index out of manifest bounds")
        })?;
        let data = self
            .cache
            .read_manifest_chunk(&self.namespace, &self.manifest, index)
            .await?;
        self.chunks_sent = self.chunks_sent.saturating_add(1);
        self.bytes_sent = self.bytes_sent.saturating_add(chunk.raw_len);
        Ok(Some(CachePeerChunkData {
            request_id: self.request_id.clone(),
            namespace: self.namespace.clone(),
            store_path: self.store_path.clone(),
            manifest_hash: self.manifest_hash,
            chunk_index: index,
            content_hash: chunk.content_hash,
            raw_len: chunk.raw_len,
            data,
        }))
    }

    async fn close(&mut self) -> Result<(), NodError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.guard.take();
        let _ = self
            .cache
            .add_metrics_checked(
                &self.namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        peer_chunk_requests: 1,
                        tier2_served_bytes: self.bytes_sent,
                        tier2_served_chunks: self.chunks_sent as u64,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        let _ = self
            .cache
            .audit_cache_operation(
                &self.context,
                "cache.serve",
                "peer",
                "completed",
                format!(
                    "namespace={} path_hash={} chunks={} bytes={}",
                    self.namespace,
                    store_path_hash(&self.store_path).unwrap_or("unknown"),
                    self.chunks_sent,
                    self.bytes_sent
                ),
                self.started,
            )
            .await;
        Ok(())
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.bandwidth_limit
    }
}

fn requested_indices(manifest: &CacheManifest, requested: &[u32]) -> Result<Vec<u32>, NodError> {
    if manifest.chunks.is_empty() {
        return Err(NodError::artifact(
            "cache.manifest_invalid",
            "manifest has no chunks",
        ));
    }
    if requested.is_empty() {
        return Ok((0..manifest.chunks.len() as u32).collect());
    }
    let mut indices: Vec<u32> = requested.to_vec();
    indices.sort_unstable();
    indices.dedup();
    for index in &indices {
        if *index as usize >= manifest.chunks.len() {
            return Err(NodError::artifact(
                "cache.chunk_invalid",
                "requested chunk index is out of range",
            ));
        }
    }
    Ok(indices)
}

fn combine_bandwidth_cap(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, 0) => 0,
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
    }
}

pub(super) fn verify_upstream_narinfo_trust(
    trust: &CacheTrustPolicy,
    info: &nod_domain::cache::nix::NarInfo,
) -> Result<(), NodError> {
    if trust.allow_unsigned || !trust.require_nix_signatures || info.ca.is_some() {
        return Ok(());
    }
    let fingerprint = info.fingerprint()?;
    if verify_nix_fingerprint(&fingerprint, &info.sigs, &trust.trusted_nix_keys)? {
        Ok(())
    } else {
        Err(ArtifactError::UntrustedNixSignature(format!(
            "no trusted Nix signature for upstream {}",
            info.store_path
        ))
        .into())
    }
}

pub(super) fn error_code(error: &NodError) -> &str {
    match error {
        NodError::Artifact { code, .. } => code.as_str(),
        NodError::Unauthorized { .. } => "unauthorized",
        NodError::Timeout { .. } => "timeout",
        NodError::RateLimited { .. } => "cache.rate_limited",
        NodError::Busy { .. } => "cache.busy",
        NodError::Unavailable { .. } => "unavailable",
        NodError::Config { .. } => "config",
        _ => "error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bandwidth_cap_combines_conservatively() {
        assert_eq!(combine_bandwidth_cap(0, 0), 0);
        assert_eq!(combine_bandwidth_cap(0, 10), 10);
        assert_eq!(combine_bandwidth_cap(5, 0), 5);
        assert_eq!(combine_bandwidth_cap(5, 10), 5);
    }
}
