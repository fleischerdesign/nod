//! Peer cache serving (Tier 0/Tier 2), bounded Tier 1 staging integration,
//! peer status/availability and the in-memory policy/state for the
//! multi-source fetch pipeline. Zero I/O: every adapter sits behind ports.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use async_trait::async_trait;
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};

use nod_domain::artifact::{ArtifactError, ArtifactHash};
use nod_domain::cache::config::{
    CacheBuildThroughConfig, CacheFetchConfig, CachePeerCacheConfig, CachePrefetchConfig,
    CacheSeedingConfig, CacheStageConfig,
};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::store_path_hash;
use nod_domain::cache::peer::*;
use nod_domain::capability::builtin;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::node_config::{HttpCacheConfig, NodeConfig, StoreServeConfig};
use nod_domain::ports::cache::{CacheNixExportPort, CachePeerDiscoveryPort};
use nod_domain::ports::cache_peer::{
    CacheAvailabilityHintPort, CacheBuildExecutorPort, CachePeerCachePort, CachePeerChunkStream,
    CachePeerClientPort, CachePeerServePort, CacheStagingPort, CacheUpstreamHttpPort,
};
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathManifestStream, StorePathServePort,
};
use nod_domain::store_path::{
    StoreClosurePage, StoreClosurePageRequest, StorePathChunkData, StorePathChunkRequest,
    StorePathError, StorePathLimits, StorePathManifestChunkPage, StorePathManifestHeader,
    StorePathManifestRequest, StorePathScope,
};
use nod_domain::time::Timestamp;

use crate::cache::{CacheOperationContext, CacheService};
use crate::store_path::ManifestCache as SharedManifestCache;

mod build_through;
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
    /// Namespace grants derived from configured peers (cache-only).
    pub serve_namespaces: BTreeSet<CacheNamespace>,
    /// Tier 0 explicit allowed store paths (empty = all in allowed namespaces).
    pub allow_store_paths: BTreeSet<String>,
    /// Tier 1 staging configuration values surfaced in status/startup.
    pub stage: CacheStageConfig,
    /// Fetch/source-selection bounds.
    pub fetch: CacheFetchConfig,
    /// Optional Tier 1b bounded peer-cache configuration.
    pub peer_cache: CachePeerCacheConfig,
    /// Whether Tier 1b serving is enabled (config + `cache.peer` capability).
    pub peer_cache_enabled: bool,
    /// Parsed Tier 1b allowed namespaces.
    pub peer_cache_namespaces: BTreeSet<CacheNamespace>,
    /// Rollout-aware seeding preference configuration.
    pub seeding: CacheSeedingConfig,
    /// Explicit prefetch destination rules.
    pub prefetch: CachePrefetchConfig,
    /// Whether prefetch operations are enabled (config + `cache.prefetch`
    /// capability).
    pub prefetch_enabled: bool,
    /// Parsed prefetch-allowed namespaces.
    pub prefetch_namespaces: BTreeSet<CacheNamespace>,
    /// Explicit upstream HTTP binary caches (charged in configured order).
    pub upstream_http_caches: Vec<HttpCacheConfig>,
    /// Policy-gated build-through configuration.
    pub build_through: CacheBuildThroughConfig,
    /// Whether build-through is enabled (config + cache enabled).
    pub build_through_enabled: bool,
    /// Parsed build-through allowed namespaces.
    pub build_through_namespaces: BTreeSet<CacheNamespace>,
}

impl CachePeerServiceOptions {
    /// Builds options from the strict node configuration and enabled
    /// capabilities.
    pub fn from_node_config(config: &NodeConfig) -> Result<Self, NodError> {
        config.cache.validate()?;
        config.store.serve.validate()?;
        // Tier 0 cache serving is namespace-gated by explicit peer grants and
        // uses cache-only path allowlisting (`[cache.peer].allow_store_paths`).
        let mut serve_namespaces = BTreeSet::new();
        for (name, peer) in &config.peers {
            for namespace in &peer.namespaces {
                let parsed = CacheNamespace::parse(namespace).map_err(|error| {
                    NodError::config(format!("peers.{name}.namespaces: {error}"))
                })?;
                serve_namespaces.insert(parsed);
            }
        }
        let allow_store_paths = config
            .cache
            .peer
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
        let peer_cap = config
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == builtin::CACHE_PEER);
        let prefetch_cap = config
            .capabilities
            .enabled
            .iter()
            .any(|id| id.as_str() == builtin::CACHE_PREFETCH);
        let peer_cache_namespaces = config.cache.peer.parsed_namespaces()?;
        let prefetch_namespaces = config.cache.prefetch.parsed_namespaces()?;
        let build_through_namespaces = config.cache.build_through.parsed_namespaces()?;
        Ok(Self {
            tier2_serving_enabled: config.cache.enabled && cache_cap,
            store_serve: StoreServeConfig {
                enabled: config.cache.enabled && config.store.serve.enabled && serve_cap,
                ..config.store.serve.clone()
            },
            serve_namespaces,
            allow_store_paths,
            stage: config.cache.stage.clone(),
            fetch: config.cache.fetch.clone(),
            peer_cache: config.cache.peer.clone(),
            peer_cache_enabled: config.cache.enabled && config.cache.peer.enabled && peer_cap,
            peer_cache_namespaces,
            seeding: config.cache.seeding.clone(),
            prefetch: config.cache.prefetch.clone(),
            prefetch_enabled: config.cache.enabled && config.cache.prefetch.enabled && prefetch_cap,
            prefetch_namespaces,
            upstream_http_caches: config.cache.upstream_http_caches.clone(),
            build_through: config.cache.build_through.clone(),
            build_through_enabled: config.cache.enabled && config.cache.build_through.enabled,
            build_through_namespaces,
        })
    }

    pub(super) fn validate(&self) -> Result<(), NodError> {
        self.store_serve.validate()?;
        self.stage.validate()?;
        self.fetch.validate()?;
        self.peer_cache.validate()?;
        self.seeding.validate()?;
        self.prefetch.validate()?;
        self.build_through.validate()?;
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

/// Request for an explicit policy-gated prefetch.
#[derive(Debug, Clone)]
pub struct CachePrefetchRequest {
    /// Namespace to prefetch.
    pub namespace: CacheNamespace,
    /// Root store paths to prefetch.
    pub store_paths: Vec<String>,
    /// Include reference closures.
    pub closure: bool,
    /// Prefetch destination.
    pub target: CachePrefetchTarget,
    /// Actor/correlation context.
    pub context: CacheOperationContext,
}

#[derive(Debug, Clone, Default)]
pub(super) struct PeerLoadState {
    pub(super) active: u32,
    pub(super) max_concurrent: u32,
    pub(super) rate_limited: u64,
    pub(super) busy: u64,
    pub(super) requests_served: u64,
    pub(super) bytes_served: u64,
    pub(super) failures: u64,
}

pub(super) struct PeerState {
    tier0_manifests: SharedManifestCache,
    pub(super) availability: CacheAvailabilityTable,
    pub(super) blacklist: BTreeMap<String, Timestamp>,
    rate_windows: BTreeMap<NodeId, (i64, u32)>,
    pub(super) loads: BTreeMap<NodeId, PeerLoadState>,
    pub(super) peer_gates: BTreeMap<NodeId, Arc<Semaphore>>,
    gc_root_leases: u64,
    pub(super) build_negative: BTreeMap<(String, String), (Timestamp, String)>,
    pub(super) build_in_flight: BTreeSet<(String, String)>,
    pub(super) build_rates: BTreeMap<String, (i64, u32)>,
}

impl PeerState {
    fn new(availability_max_entries: usize, manifest_cache_entries: usize) -> Self {
        Self {
            tier0_manifests: SharedManifestCache::new(manifest_cache_entries),
            availability: CacheAvailabilityTable::new(availability_max_entries),
            blacklist: BTreeMap::new(),
            rate_windows: BTreeMap::new(),
            loads: BTreeMap::new(),
            peer_gates: BTreeMap::new(),
            gc_root_leases: 0,
            build_negative: BTreeMap::new(),
            build_in_flight: BTreeSet::new(),
            build_rates: BTreeMap::new(),
        }
    }
}

pub(super) struct PeerRequestGuard {
    state: Arc<StdMutex<PeerState>>,
    peer: NodeId,
}

impl PeerRequestGuard {
    pub(super) fn record_bytes(&mut self, bytes: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let load = state.loads.entry(self.peer).or_default();
        load.bytes_served = load.bytes_served.saturating_add(bytes);
    }

    pub(super) fn record_failure(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let load = state.loads.entry(self.peer).or_default();
        load.failures = load.failures.saturating_add(1);
    }
}

impl Drop for PeerRequestGuard {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let load = state.loads.entry(self.peer).or_default();
        load.active = load.active.saturating_sub(1);
        load.requests_served = load.requests_served.saturating_add(1);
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
    pub(super) peer_cache: Option<Arc<dyn CachePeerCachePort>>,
    pub(super) hints: Option<Arc<dyn CacheAvailabilityHintPort>>,
    pub(super) build_executor: Option<Arc<dyn CacheBuildExecutorPort>>,
    pub(super) build_semaphore: Arc<Semaphore>,
    pub(super) builder_semaphores: BTreeMap<NodeId, Arc<Semaphore>>,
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

    pub(super) async fn record_availability(&self, record: CacheAvailabilityRecord, publish: bool) {
        let now = self.cache.now();
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = state.availability.record(record.clone(), now);
        }
        if publish && self.options.seeding.publish_availability {
            if let Some(hints) = &self.hints {
                let _ = hints.publish(&record).await;
            }
        }
    }

    /// Loads advisory hints from the optional coordinator/hint port, merges
    /// them fail-closed (invalid/expired skipped, future TTL clamped) and
    /// returns the active records for a namespace. Hint source errors are
    /// ignored: explicit configured peers remain the fallback.
    pub(super) async fn load_external_hints(
        &self,
        namespace: &CacheNamespace,
    ) -> Vec<CacheAvailabilityRecord> {
        let now = self.cache.now();
        let Some(hints) = &self.hints else {
            return Vec::new();
        };
        match hints.hints(namespace, now).await {
            Ok(list) => {
                let max_ttl = self.options.fetch.availability_ttl_secs.max(1);
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let _ = state.availability.merge_hints(&list, now, max_ttl);
                state
                    .availability
                    .list(now, Some(namespace), None)
                    .into_iter()
                    .filter(|record| &record.namespace == namespace)
                    .collect()
            }
            Err(_) => Vec::new(),
        }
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

    pub(super) fn load_snapshot(&self) -> BTreeMap<NodeId, u32> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .loads
            .iter()
            .map(|(node_id, load)| (*node_id, load.active))
            .collect()
    }

    pub(super) fn peer_gate(&self, node_id: NodeId, max_concurrent: u32) -> Arc<Semaphore> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .peer_gates
            .entry(node_id)
            .or_insert_with(|| Arc::new(Semaphore::new(max_concurrent.max(1) as usize)))
            .clone()
    }

    pub(super) async fn record_peer_denied(
        &self,
        namespace: &CacheNamespace,
        peer: NodeId,
        reason: &str,
    ) {
        self.record_peer_denied_with(namespace, peer, reason, CachePeerMetrics::default())
            .await;
    }

    pub(super) async fn record_peer_denied_with(
        &self,
        namespace: &CacheNamespace,
        peer: NodeId,
        reason: &str,
        extra: CachePeerMetrics,
    ) {
        let context = self.context(Some(peer), None);
        let started = Instant::now();
        let mut peer_metrics = CachePeerMetrics {
            peer_denied: 1,
            tier0_denied: 1,
            ..extra
        };
        let _ = &mut peer_metrics;
        let delta = CacheMetrics {
            peer: peer_metrics,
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
        let effective_max_concurrent = if self.options.peer_cache_enabled {
            grant
                .max_concurrent_requests
                .min(self.options.peer_cache.max_concurrent_requests)
        } else {
            grant.max_concurrent_requests
        }
        .max(1);
        let effective_rate = combine_rate_cap(
            self.options.store_serve.max_requests_per_sec,
            if self.options.peer_cache_enabled {
                self.options.peer_cache.max_requests_per_sec
            } else {
                0
            },
        );
        let now_secs = self.cache.now().timestamp();
        let rate_limited = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if effective_rate > 0 {
                let entry = state.rate_windows.entry(peer).or_insert((now_secs, 0));
                if entry.0 != now_secs {
                    *entry = (now_secs, 0);
                }
                if entry.1 >= effective_rate {
                    let load = state.loads.entry(peer).or_default();
                    load.rate_limited = load.rate_limited.saturating_add(1);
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
            self.record_peer_denied_with(
                namespace,
                peer,
                "rate_limited",
                CachePeerMetrics {
                    peer_rate_limited: 1,
                    ..Default::default()
                },
            )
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
            let load = state.loads.entry(peer).or_default();
            load.max_concurrent = effective_max_concurrent;
            if load.active >= effective_max_concurrent {
                load.busy = load.busy.saturating_add(1);
                true
            } else {
                load.active = load.active.saturating_add(1);
                false
            }
        };
        if busy {
            self.record_peer_denied_with(
                namespace,
                peer,
                "busy",
                CachePeerMetrics {
                    peer_busy: 1,
                    ..Default::default()
                },
            )
            .await;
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

    pub(super) fn peer_cache_allowed(&self, namespace: &CacheNamespace) -> bool {
        self.options.peer_cache_enabled
            && self.options.peer_cache_namespaces.contains(namespace)
            && self.peer_cache.is_some()
    }

    pub(super) fn prefetch_allowed(&self, namespace: &CacheNamespace) -> bool {
        self.options.prefetch_enabled && self.options.prefetch_namespaces.contains(namespace)
    }

    pub(super) fn bandwidth_cap(&self, grant: &CachePeerGrant) -> u64 {
        combine_bandwidth_cap(
            combine_bandwidth_cap(
                self.options.store_serve.max_bandwidth_bytes_per_sec,
                if self.options.peer_cache_enabled {
                    self.options.peer_cache.max_bytes_per_sec
                } else {
                    0
                },
            ),
            grant.max_bytes_per_sec,
        )
    }

    pub(super) async fn peer_cache_stats(&self) -> Result<CachePeerCacheStats, NodError> {
        let mut stats = match &self.peer_cache {
            Some(port) => port.stats().await?,
            None => CachePeerCacheStats::default(),
        };
        stats.enabled = self.options.peer_cache_enabled;
        stats.namespaces = self.options.peer_cache_namespaces.iter().cloned().collect();
        stats.max_bytes = self.options.peer_cache.max_bytes;
        stats.max_disk_percent = self.options.peer_cache.max_disk_percent;
        stats.policy = self.options.peer_cache.eviction_policy;
        stats.max_concurrent_requests = self.options.peer_cache.max_concurrent_requests;
        stats.max_requests_per_sec = self.options.peer_cache.max_requests_per_sec;
        stats.max_bytes_per_sec = self.options.peer_cache.max_bytes_per_sec;
        stats.ttl_secs = self.options.peer_cache.ttl_secs;
        stats.max_manifests = self.options.peer_cache.max_manifests;
        if self.peer_cache.is_none() {
            stats.effective_max_bytes = self.options.peer_cache.max_bytes;
        }
        Ok(stats)
    }

    pub(super) fn seeding_status(
        &self,
        peer_metrics: &CachePeerMetrics,
        availability_hints: u64,
    ) -> CacheSeedingStatus {
        let hits = peer_metrics.wave_seeding_hits;
        let misses = peer_metrics.wave_seeding_misses;
        let ratio = if hits.saturating_add(misses) > 0 {
            u32::try_from(hits.saturating_mul(10_000) / hits.saturating_add(misses)).ok()
        } else {
            None
        };
        CacheSeedingStatus {
            enabled: self.options.seeding.wave_preference || self.options.seeding.rollback,
            rollout_wave: self.options.seeding.rollout_wave,
            rollback: self.options.seeding.rollback,
            wave_preference: self.options.seeding.wave_preference,
            max_chunks_per_peer: self.options.seeding.max_chunks_per_peer,
            max_parallel_chunks_per_peer: self.options.seeding.max_parallel_chunks_per_peer,
            availability_hints,
            availability_ttl_secs: self.options.fetch.availability_ttl_secs,
            wave_seeding_hits: hits,
            wave_seeding_misses: misses,
            wave_seeding_hit_ratio_bps: ratio,
            prefetch_enabled: self.options.prefetch_enabled,
            prefetch_namespaces: self.options.prefetch_namespaces.iter().cloned().collect(),
            prefetch_allow_store: self.options.prefetch.allow_store,
            prefetch_allow_tier1b: self.options.prefetch.allow_tier1b,
        }
    }

    pub(super) fn load_status(&self) -> Vec<CachePeerLoadStatus> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut loads: Vec<CachePeerLoadStatus> = state
            .loads
            .iter()
            .map(|(node_id, load)| CachePeerLoadStatus {
                node_id: *node_id,
                active_requests: load.active,
                max_concurrent_requests: load.max_concurrent,
                rate_limited: load.rate_limited,
                busy: load.busy,
                requests_served: load.requests_served,
                bytes_served: load.bytes_served,
                failures: load.failures,
            })
            .collect();
        loads.sort_by_key(|left| left.node_id);
        loads
    }

    pub(super) fn availability_snapshot(
        &self,
        namespace: &CacheNamespace,
    ) -> Vec<CacheAvailabilityRecord> {
        let now = self.cache.now();
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .availability
            .list(now, Some(namespace), None)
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
    ) -> Result<Option<(StorePathManifest, ArtifactHash)>, NodError> {
        let key = tier0_manifest_cache_key(namespace, store_path);
        let cached = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.tier0_manifests.get(&key)
        };
        let Some(manifest) = cached else {
            return Ok(None);
        };
        let manifest_hash = manifest.manifest_hash().map_err(NodError::from)?;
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
            state.tier0_manifests.invalidate(&key);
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
            state.tier0_manifests.invalidate(&key);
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
    ) -> Result<(StorePathManifest, ArtifactHash), NodError> {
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
                let key = tier0_manifest_cache_key(namespace, store_path);
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state.tier0_manifests.insert(key, manifest.clone());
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
    ) -> Result<(StorePathManifest, ArtifactHash), NodError> {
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
        let result: Result<StorePathManifest, NodError> = async {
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
            let scan_result: Result<StorePathManifest, NodError> = async {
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
                let manifest = nod_domain::cache::model::new_cache_manifest(
                    store_path.to_string(),
                    scan.nar_hash,
                    scan.nar_size,
                    chunking,
                    scan.chunks,
                    metadata.references.clone(),
                    metadata.deriver.clone(),
                    metadata.ca.clone(),
                    metadata.signatures.clone(),
                    StorePathProvenance {
                        builder_node_id: self.cache.node_signer_id(),
                        builder: Some("nix-store".into()),
                        derivation: metadata.deriver.clone(),
                        inputs_hash: None,
                        built_at: None,
                        source: Some("tier0".into()),
                        metadata: Default::default(),
                    },
                    self.cache.node_signer_id(),
                    self.cache.now(),
                );
                validate_cache_manifest(&manifest, &limits)?;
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
    ) -> Result<(StorePathManifest, ArtifactHash), NodError> {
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

    /// Resolves an authorized serving entry: retained Tier 2 first, then
    /// local Tier 0 (zero extra storage, dropping any duplicate Tier 1b copy),
    /// then the optional bounded Tier 1b peer cache.
    async fn resolve_serving_entry(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<Option<ServingEntry>, NodError> {
        if self.options.tier2_serving_enabled {
            if let Some(entry) = self.cache.lookup_manifest(namespace, store_path).await? {
                return Ok(Some(ServingEntry::Tier2(entry)));
            }
        }
        if self.store_serve_allowed(namespace, store_path) {
            let has_local = match &self.cache.ports().nix_export {
                Some(nix_export) => nix_export.has_store_path(store_path).await.unwrap_or(false),
                None => false,
            };
            if has_local {
                let (manifest, manifest_hash) =
                    self.ensure_tier0_manifest(namespace, store_path).await?;
                if let Some(peer_cache) = &self.peer_cache {
                    let _ = peer_cache.remove_store_path(namespace, store_path).await;
                }
                return Ok(Some(ServingEntry::Tier0 {
                    manifest,
                    manifest_hash,
                }));
            }
        }
        if self.peer_cache_allowed(namespace) {
            let Some(peer_cache) = &self.peer_cache else {
                return Ok(None);
            };
            match peer_cache.get_manifest(namespace, store_path).await {
                Ok(Some(entry)) => {
                    if let Err(error) = self
                        .cache
                        .verify_incoming_manifest(namespace, &entry.manifest)
                        .await
                    {
                        let _ = peer_cache
                            .discard_manifest(namespace, &entry.manifest_hash)
                            .await;
                        return Err(error);
                    }
                    let computed = entry.manifest.manifest_hash().map_err(NodError::from)?;
                    if computed != entry.manifest_hash {
                        let _ = peer_cache
                            .discard_manifest(namespace, &entry.manifest_hash)
                            .await;
                        return Err(NodError::artifact(
                            "cache.peer_cache.invalid",
                            "cached manifest hash does not match its contents",
                        ));
                    }
                    let _ = self
                        .cache
                        .add_metrics_checked(
                            namespace,
                            &CacheMetrics {
                                peer: CachePeerMetrics {
                                    tier1b_hits: 1,
                                    ..Default::default()
                                },
                                ..Default::default()
                            },
                        )
                        .await;
                    return Ok(Some(ServingEntry::Tier1b {
                        manifest: entry.manifest,
                        manifest_hash: entry.manifest_hash,
                    }));
                }
                Ok(None) => {}
                Err(error) => return Err(error),
            }
            let _ = self
                .cache
                .add_metrics_checked(
                    namespace,
                    &CacheMetrics {
                        peer: CachePeerMetrics {
                            tier1b_misses: 1,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await;
        }
        Ok(None)
    }

    async fn peer_manifest_inner(
        &self,
        peer: NodeId,
        query: CachePeerManifestQuery,
    ) -> Result<CachePeerManifestData, NodError> {
        validate_peer_manifest_query(&query)?;
        let (_grant, guard) = self.authorize_peer_request(peer, &query.namespace).await?;
        let mut entry = self
            .resolve_serving_entry(&query.namespace, &query.store_path)
            .await?;
        if entry.is_none()
            && self.options.tier2_serving_enabled
            && build_through::build_through_allowed(self, &query.namespace)
        {
            let context = self.context(Some(peer), Some(query.request_id.clone()));
            let built = build_through::execute_build_through(
                self,
                &query.namespace,
                &query.store_path,
                query.deriver.as_deref(),
                &context,
                "cache.serve",
            )
            .await?;
            if built.is_some() {
                entry = self
                    .resolve_serving_entry(&query.namespace, &query.store_path)
                    .await?;
            }
        }
        let (manifest, manifest_hash, tier) = match entry {
            Some(ServingEntry::Tier2(entry)) => {
                (entry.manifest, entry.manifest_hash, CacheTier::Tier2)
            }
            Some(ServingEntry::Tier0 {
                manifest,
                manifest_hash,
            }) => (manifest, manifest_hash, CacheTier::Tier0),
            Some(ServingEntry::Tier1b {
                manifest,
                manifest_hash,
            }) => (manifest, manifest_hash, CacheTier::Tier1b),
            None => {
                return Err(NodError::artifact(
                    "cache.not_found",
                    "store path is not available in the requested namespace",
                ));
            }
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
        manifest: StorePathManifest,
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
                        guard,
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

    #[allow(clippy::too_many_arguments)]
    async fn open_tier1b_stream(
        &self,
        namespace: CacheNamespace,
        store_path: String,
        query: CachePeerChunkQuery,
        manifest: StorePathManifest,
        manifest_hash: ArtifactHash,
        grant: CachePeerGrant,
        guard: PeerRequestGuard,
        context: CacheOperationContext,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let Some(peer_cache) = self.peer_cache.clone() else {
            return Err(NodError::artifact(
                "cache.peer_cache.unavailable",
                "no Tier 1b peer cache adapter is bound",
            ));
        };
        let indices = requested_indices(&manifest, &query.chunks)?;
        let max_chunk_bytes = self.cache.options().limits.max_chunk_bytes;
        Ok(Box::new(Tier1bPeerChunkStream {
            cache: self.cache.clone(),
            peer_cache,
            manifest,
            manifest_hash,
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
            max_chunk_bytes,
        }))
    }

    async fn peer_chunks_inner(
        &self,
        peer: NodeId,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        validate_peer_chunk_query(&query)?;
        let (grant, guard) = self.authorize_peer_request(peer, &query.namespace).await?;
        let context = self.context(Some(peer), Some(query.request_id.clone()));
        let entry = self
            .resolve_serving_entry(&query.namespace, &query.store_path)
            .await?;
        match entry {
            Some(ServingEntry::Tier2(entry)) => {
                if entry.manifest_hash != query.manifest_hash {
                    return Err(NodError::artifact(
                        "cache.not_found",
                        "manifest hash does not match the active namespace manifest",
                    ));
                }
                self.open_tier2_stream(
                    query.namespace.clone(),
                    query.store_path.clone(),
                    query,
                    entry,
                    grant,
                    guard,
                    context,
                )
                .await
            }
            Some(ServingEntry::Tier0 {
                manifest,
                manifest_hash,
            }) => {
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
            Some(ServingEntry::Tier1b {
                manifest,
                manifest_hash,
            }) => {
                if manifest_hash != query.manifest_hash {
                    return Err(NodError::artifact(
                        "cache.not_found",
                        "manifest hash does not match the cached Tier 1b manifest",
                    ));
                }
                self.open_tier1b_stream(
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
            None => Err(NodError::artifact(
                "cache.not_found",
                "store path is not available in the requested namespace",
            )),
        }
    }

    async fn resolve_upstream_manifest(
        &self,
        namespace: &CacheNamespace,
        store_path: &str,
        config: &HttpCacheConfig,
        upstream: &Arc<dyn CacheUpstreamHttpPort>,
        expected_hash: Option<&ArtifactHash>,
    ) -> Result<Option<(StorePathManifest, ArtifactHash)>, NodError> {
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
        self.cache
            .verify_upstream_narinfo_trust(namespace, &record.trust, &info)
            .await?;
        let storage = self.cache.ports().storage.clone();
        let data = self.cache.ports().data.clone();
        let chunking = self.cache.options().chunking;
        let temp = storage.create_temp_file("upstream-manifest").await?;
        let result: Result<(StorePathManifest, ArtifactHash), NodError> = async {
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
            let manifest = nod_domain::cache::model::new_cache_manifest(
                store_path.to_string(),
                scan.nar_hash,
                scan.nar_size,
                chunking,
                scan.chunks,
                references,
                deriver.clone(),
                info.ca.clone(),
                info.sigs.clone(),
                StorePathProvenance {
                    builder_node_id: self.cache.node_signer_id(),
                    builder: Some("nix-binary-cache".into()),
                    derivation: deriver,
                    inputs_hash: None,
                    built_at: None,
                    source: Some("upstream_http".into()),
                    metadata: Default::default(),
                },
                self.cache.node_signer_id(),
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

enum ServingEntry {
    Tier0 {
        manifest: StorePathManifest,
        manifest_hash: ArtifactHash,
    },
    Tier1b {
        manifest: StorePathManifest,
        manifest_hash: ArtifactHash,
    },
    Tier2(StoredManifestEntry),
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
            options.store_serve.manifest_cache_entries as usize,
        )));
        let export_semaphore = Arc::new(Semaphore::new(
            options.store_serve.max_concurrent_exports as usize,
        ));
        let build_semaphore = Arc::new(Semaphore::new(
            options.build_through.max_concurrent_builds.max(1) as usize,
        ));
        let mut builder_semaphores = BTreeMap::new();
        for builder in &options.build_through.builders {
            if let Ok(node_id) = NodeId::parse_hex(&builder.node_id) {
                let cap = builder
                    .max_concurrent_builds
                    .unwrap_or(options.build_through.max_concurrent_builds)
                    .max(1) as usize;
                builder_semaphores.insert(node_id, Arc::new(Semaphore::new(cap)));
            }
        }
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
                peer_cache: None,
                hints: None,
                build_executor: None,
                build_semaphore,
                builder_semaphores,
            }),
            fetch_locks: Mutex::new(BTreeMap::new()),
        })
    }

    /// Binds the optional Tier 1b bounded peer-cache adapter.
    pub fn with_peer_cache(mut self, port: Arc<dyn CachePeerCachePort>) -> Self {
        if let Some(deps) = Arc::get_mut(&mut self.deps) {
            deps.peer_cache = Some(port);
        }
        self
    }

    /// Binds an optional advisory availability hint source/publisher (for
    /// example an I7 coordinator worker/registry).
    pub fn with_availability_hints(mut self, port: Arc<dyn CacheAvailabilityHintPort>) -> Self {
        if let Some(deps) = Arc::get_mut(&mut self.deps) {
            deps.hints = Some(port);
        }
        self
    }

    /// Binds the trusted builder executor used by policy-gated build-through.
    pub fn with_build_through_executor(
        mut self,
        executor: Arc<dyn CacheBuildExecutorPort>,
    ) -> Self {
        if let Some(deps) = Arc::get_mut(&mut self.deps) {
            deps.build_executor = Some(executor);
        }
        self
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
        status.tier1b =
            overlay_tier1b_metrics(self.deps.peer_cache_stats().await?, &status.metrics.peer);
        let now = self.deps.cache.now();
        let availability_hints = {
            let mut state = self
                .deps
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = state.availability.expire(now);
            state.availability.len() as u64
        };
        status.seeding = self
            .deps
            .seeding_status(&status.metrics.peer, availability_hints);
        status.build_through =
            build_through::build_through_status(&self.deps, &status.metrics.build_through);
        Ok(status)
    }

    /// Tenant export hook for the Tier 1b peer cache.
    pub async fn export_peer_cache(
        &self,
        namespace: &CacheNamespace,
        destination: &Path,
    ) -> Result<u64, NodError> {
        match &self.deps.peer_cache {
            Some(peer_cache) => peer_cache.export_namespace(namespace, destination).await,
            None => Ok(0),
        }
    }

    /// Tenant delete hook: clears a namespace's Tier 1b cached data.
    pub async fn clear_peer_cache_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError> {
        let Some(peer_cache) = &self.deps.peer_cache else {
            return Ok(CachePeerCacheCleanupReport::default());
        };
        let report = peer_cache.clear_namespace(namespace).await?;
        if report.manifests_removed > 0 || report.chunks_removed > 0 {
            let _ = self
                .deps
                .cache
                .add_metrics_checked(
                    namespace,
                    &CacheMetrics {
                        peer: CachePeerMetrics {
                            tier1b_evictions: report.manifests_removed,
                            tier1b_evicted_bytes: report.bytes_reclaimed,
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                )
                .await;
            self.deps.cache.publish_event(Event::CachePeerCacheEvicted {
                namespace: namespace.to_string(),
                manifests: report.manifests_removed,
                chunks: report.chunks_removed,
                bytes: report.bytes_reclaimed,
                reason: "namespace".into(),
            });
        }
        Ok(report)
    }

    /// Tenant rebuild hook: verifies/repairs a namespace's Tier 1b data.
    pub async fn rebuild_peer_cache_namespace(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<CachePeerCacheCleanupReport, NodError> {
        let Some(peer_cache) = &self.deps.peer_cache else {
            return Ok(CachePeerCacheCleanupReport::default());
        };
        let report = peer_cache.rebuild_namespace(namespace).await?;
        if report.corruptions > 0
            || report.expired_manifests > 0
            || report.manifests_removed > 0
            || report.chunks_removed > 0
        {
            self.deps.cache.publish_event(Event::CachePeerCacheEvicted {
                namespace: namespace.to_string(),
                manifests: report.manifests_removed,
                chunks: report.chunks_removed,
                bytes: report.bytes_reclaimed,
                reason: "rebuild".into(),
            });
        }
        Ok(report)
    }

    /// Lists Tier 1b cached manifests for a namespace (diagnostics/metering).
    pub async fn peer_cache_manifests(
        &self,
        namespace: &CacheNamespace,
    ) -> Result<Vec<StoredManifestEntry>, NodError> {
        match &self.deps.peer_cache {
            Some(peer_cache) => peer_cache.list_manifests(namespace).await,
            None => Ok(Vec::new()),
        }
    }

    /// Peer/availability report for one namespace.
    pub async fn peers(&self, request: CachePeersRequest) -> Result<CachePeersReport, NodError> {
        let namespace = request.namespace;
        let record = self.deps.cache.namespace_record_checked(&namespace).await?;
        let _ = self.deps.load_external_hints(&namespace).await;
        let now = self.deps.cache.now();
        let peers = match &self.deps.discovery {
            Some(discovery) => discovery.list_peers(Some(&namespace), now).await?,
            None => Vec::new(),
        };
        let availability = self.deps.availability_snapshot(&namespace);
        let metrics = self
            .deps
            .cache
            .ports()
            .index
            .metrics(&namespace)
            .await
            .unwrap_or_default();
        let tier1b = overlay_tier1b_metrics(self.deps.peer_cache_stats().await?, &metrics.peer);
        let seeding = self
            .deps
            .seeding_status(&metrics.peer, availability.len() as u64);
        let load = self.deps.load_status();
        let status = self.status(&namespace, None).await?;
        Ok(CachePeersReport {
            namespace,
            peers,
            availability,
            tier0: status.tier0,
            staging: status.staging,
            tier1b,
            seeding,
            load,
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
            state.build_negative.retain(|_, (until, _)| now < *until);
            state
                .build_rates
                .retain(|_, (secs, _)| *secs >= now.timestamp());
        }
        if report.chunks_removed > 0 {
            self.deps.cache.publish_event(Event::CacheStageEvicted {
                chunks: report.chunks_removed,
                bytes: report.bytes_reclaimed,
            });
        }
        if let Some(peer_cache) = &self.deps.peer_cache {
            let peer_report = peer_cache.cleanup_expired().await?;
            if peer_report.manifests_removed > 0 || peer_report.chunks_removed > 0 {
                let namespace = self
                    .deps
                    .options
                    .peer_cache_namespaces
                    .iter()
                    .next()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "all".to_string());
                self.deps.cache.publish_event(Event::CachePeerCacheEvicted {
                    namespace,
                    manifests: peer_report.manifests_removed,
                    chunks: peer_report.chunks_removed,
                    bytes: peer_report.bytes_reclaimed,
                    reason: if peer_report.expired_manifests > 0 {
                        "ttl".into()
                    } else {
                        "cleanup".into()
                    },
                });
            }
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

fn cache_nod_error_to_store_path(error: NodError) -> StorePathError {
    match error {
        NodError::StorePath { code, detail } => StorePathError::from_code(&code, detail),
        NodError::Unauthorized { detail } | NodError::Auth { detail } => {
            StorePathError::Denied(detail)
        }
        NodError::Timeout { detail } => StorePathError::Timeout(detail),
        NodError::Busy { detail } => StorePathError::Busy(detail),
        NodError::RateLimited { detail, .. } => StorePathError::RateLimited(detail),
        NodError::Conflict { detail } => StorePathError::Conflict(detail),
        NodError::Unavailable { detail } => StorePathError::Unavailable(detail),
        NodError::Artifact { code, detail } => match code.as_str() {
            "cache.not_found" => StorePathError::NotFound(detail),
            "cache.stage.quota" => StorePathError::StagingQuota(detail),
            "cache.stage.busy" => StorePathError::Busy(detail),
            "cache.stage.missing" => StorePathError::NotFound(detail),
            "cache.conflict" => StorePathError::Conflict(detail),
            "cache.manifest_invalid" => StorePathError::ManifestMismatch(detail),
            "cache.trust" => StorePathError::TrustSignature(detail),
            "cache.trust.nix" => StorePathError::TrustNix(detail),
            "cache.chunk_invalid" => StorePathError::Chunk(detail),
            "cache.peer.invalid" | "cache.tier0.invalid" | "cache.tier2.invalid" => {
                StorePathError::Protocol(detail)
            }
            "cache.tier0.unsupported_chunking" | "cache.tier0.parity" | "cache.upstream.parity" => {
                StorePathError::ManifestMismatch(detail)
            }
            _ if code.contains("hash_mismatch") => StorePathError::HashMismatch {
                expected: "valid content".into(),
                actual: detail,
            },
            _ => StorePathError::Unavailable(detail),
        },
        other => StorePathError::Unavailable(other.to_string()),
    }
}

fn tier0_manifest_cache_key(namespace: &CacheNamespace, store_path: &str) -> ArtifactHash {
    ArtifactHash::of_bytes(format!("{}\0{store_path}", namespace.as_str()).as_bytes())
}

fn cache_manifest_header(
    request_id: &str,
    scope: StorePathScope,
    manifest: &StorePathManifest,
    tier: Option<CacheTier>,
) -> Result<StorePathManifestHeader, StorePathError> {
    Ok(StorePathManifestHeader {
        request_id: request_id.to_string(),
        scope,
        version: manifest.version,
        store_path: manifest.store_path.clone(),
        nar_hash: manifest.nar_hash,
        nar_size: manifest.nar_size,
        chunking: manifest.chunking.clone(),
        references: manifest.references.clone(),
        deriver: manifest.deriver.clone(),
        ca: manifest.ca.clone(),
        sigs: manifest.sigs.clone(),
        provenance: manifest.provenance.clone(),
        serving_node_id: manifest.serving_node_id,
        created_at: manifest.created_at,
        manifest_hash: manifest.manifest_hash()?,
        signature: manifest.signature,
        chunk_count: manifest.chunks.len() as u64,
        tier,
    })
}

struct CacheManifestStream {
    header: StorePathManifestHeader,
    manifest: StorePathManifest,
    page_size: usize,
    next_index: usize,
    completed: bool,
    closed: bool,
}

#[async_trait]
impl StorePathManifestStream for CacheManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        if self.closed || self.completed {
            return Ok(None);
        }
        let total = self.manifest.chunks.len();
        if self.next_index >= total {
            self.completed = true;
            return Ok(None);
        }
        let end = (self.next_index + self.page_size.max(1)).min(total);
        let chunks = self.manifest.chunks[self.next_index..end].to_vec();
        let page = StorePathManifestChunkPage {
            request_id: self.header.request_id.clone(),
            scope: self.header.scope.clone(),
            store_path: self.header.store_path.clone(),
            manifest_hash: self.header.manifest_hash,
            page_index: (self.next_index / self.page_size.max(1)) as u64,
            chunks,
            complete: end == total,
        };
        self.next_index = end;
        if page.complete {
            self.completed = true;
        }
        Ok(Some(page))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        self.closed = true;
        Ok(())
    }
}

struct CacheSharedChunkStream {
    inner: Box<dyn CachePeerChunkStream>,
    scope: StorePathScope,
    request_id: String,
    store_path: String,
    manifest_hash: ArtifactHash,
    namespace: CacheNamespace,
    closed: bool,
}

#[async_trait]
impl StorePathChunkStream for CacheSharedChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.closed {
            return Ok(None);
        }
        let Some(chunk) = self
            .inner
            .next_chunk()
            .await
            .map_err(cache_nod_error_to_store_path)?
        else {
            return Ok(None);
        };
        if chunk.request_id != self.request_id
            || chunk.namespace != self.namespace
            || chunk.store_path != self.store_path
            || chunk.manifest_hash != self.manifest_hash
        {
            return Err(StorePathError::Protocol(
                "cache chunk response binding mismatch".into(),
            ));
        }
        Ok(Some(StorePathChunkData {
            request_id: chunk.request_id,
            scope: self.scope.clone(),
            store_path: chunk.store_path,
            manifest_hash: chunk.manifest_hash,
            chunk_index: chunk.chunk_index,
            content_hash: chunk.content_hash,
            raw_len: chunk.raw_len,
            data: chunk.data,
        }))
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.inner
            .close()
            .await
            .map_err(cache_nod_error_to_store_path)
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

#[async_trait]
impl StorePathServePort for CachePeerService {
    async fn closure_page(
        &self,
        _peer: NodeId,
        _request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        Err(StorePathError::Denied(
            "cache scope does not serve closure pages".into(),
        ))
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        request.validate()?;
        let StorePathScope::Cache { namespace } = &request.scope else {
            return Err(StorePathError::Denied(
                "cache store-path service only serves cache scope".into(),
            ));
        };
        let query = CachePeerManifestQuery {
            request_id: request.request_id.clone(),
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            deriver: request.deriver_hint.clone(),
        };
        let data = self
            .deps
            .peer_manifest_inner(peer, query)
            .await
            .map_err(cache_nod_error_to_store_path)?;
        let manifest_hash = data.manifest.manifest_hash()?;
        if manifest_hash != data.manifest_hash {
            return Err(StorePathError::ManifestMismatch(
                "cache manifest hash does not match canonical manifest".into(),
            ));
        }
        let header = cache_manifest_header(
            &request.request_id,
            request.scope.clone(),
            &data.manifest,
            Some(data.tier),
        )?;
        let limits = StorePathLimits::default();
        header.validate(&limits)?;
        Ok(Box::new(CacheManifestStream {
            header,
            manifest: data.manifest,
            page_size: limits.max_closure_page_entries,
            next_index: 0,
            completed: false,
            closed: false,
        }) as Box<dyn StorePathManifestStream>)
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        let limits = StorePathLimits::default();
        request.validate(&limits)?;
        let namespace = match &request.scope {
            StorePathScope::Cache { namespace } => namespace.clone(),
            StorePathScope::Core => {
                return Err(StorePathError::Denied(
                    "cache store-path service only serves cache scope".into(),
                ))
            }
        };
        let query = CachePeerChunkQuery {
            request_id: request.request_id.clone(),
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            manifest_hash: request.manifest_hash,
            chunks: request.chunks.clone(),
        };
        let inner = self
            .deps
            .peer_chunks_inner(peer, query)
            .await
            .map_err(cache_nod_error_to_store_path)?;
        Ok(Box::new(CacheSharedChunkStream {
            inner,
            scope: request.scope,
            request_id: request.request_id,
            store_path: request.store_path,
            manifest_hash: request.manifest_hash,
            namespace,
            closed: false,
        }) as Box<dyn StorePathChunkStream>)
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
    guard: PeerRequestGuard,
    namespace: CacheNamespace,
    bandwidth_limit: u64,
}

struct Tier0PeerChunkStream {
    resources: Option<Tier0StreamResources>,
    manifest: StorePathManifest,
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
        let Some(mut resources) = self.resources.take() else {
            return Ok(());
        };
        resources.guard.record_bytes(self.bytes_sent);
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
    manifest: StorePathManifest,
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
        if let Some(mut guard) = self.guard.take() {
            guard.record_bytes(self.bytes_sent);
        }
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

struct Tier1bPeerChunkStream {
    cache: Arc<CacheService>,
    peer_cache: Arc<dyn CachePeerCachePort>,
    manifest: StorePathManifest,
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
    max_chunk_bytes: u64,
}

#[async_trait]
impl CachePeerChunkStream for Tier1bPeerChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        if self.closed || self.position >= self.indices.len() {
            return Ok(None);
        }
        let index = self.indices[self.position];
        self.position += 1;
        let chunk = self.manifest.chunks.get(index as usize).ok_or_else(|| {
            NodError::artifact("cache.tier1b.invalid", "chunk index out of manifest bounds")
        })?;
        let data = match self
            .peer_cache
            .get_chunk(
                &self.namespace,
                &self.manifest_hash,
                index,
                self.max_chunk_bytes,
            )
            .await
        {
            Ok(data) => data,
            Err(error) => {
                if let Some(guard) = &mut self.guard {
                    guard.record_failure();
                }
                return Err(error);
            }
        };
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
        if let Some(mut guard) = self.guard.take() {
            guard.record_bytes(self.bytes_sent);
        }
        let _ = self
            .cache
            .add_metrics_checked(
                &self.namespace,
                &CacheMetrics {
                    peer: CachePeerMetrics {
                        peer_chunk_requests: 1,
                        tier1b_served_bytes: self.bytes_sent,
                        tier1b_served_chunks: self.chunks_sent as u64,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            )
            .await;
        self.cache.publish_usage(CacheUsageEvent {
            namespace: self.namespace.clone(),
            operation: CacheUsageOperation::Serve,
            bytes_in: 0,
            bytes_out: self.bytes_sent,
            bytes_deduplicated: 0,
            bytes_reclaimed: 0,
            requests: 1,
            manifests: 1,
            chunks: self.chunks_sent as u64,
            chunks_written: 0,
            chunks_deduplicated: 0,
            correlation_id: self.context.correlation_id.clone(),
            actor: self.context.label(),
            at: self.cache.now(),
        });
        let _ = self
            .cache
            .audit_cache_operation(
                &self.context,
                "cache.serve",
                "peer",
                "completed",
                format!(
                    "namespace={} path_hash={} tier=tier1b chunks={} bytes={}",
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

fn requested_indices(
    manifest: &StorePathManifest,
    requested: &[u32],
) -> Result<Vec<u32>, NodError> {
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

fn overlay_tier1b_metrics(
    mut stats: CachePeerCacheStats,
    peer: &CachePeerMetrics,
) -> CachePeerCacheStats {
    stats.admissions = stats.admissions.max(peer.tier1b_admissions);
    stats.evictions = stats.evictions.max(peer.tier1b_evictions);
    stats.evicted_bytes = stats.evicted_bytes.max(peer.tier1b_evicted_bytes);
    stats.quota_rejects = stats.quota_rejects.max(peer.tier1b_quota_rejects);
    stats.hits = stats.hits.max(peer.tier1b_hits);
    stats.misses = stats.misses.max(peer.tier1b_misses);
    stats
}

fn combine_rate_cap(a: u32, b: u32) -> u32 {
    match (a, b) {
        (0, 0) => 0,
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
    }
}

fn combine_bandwidth_cap(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, 0) => 0,
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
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
    fn cache_peer_config_uses_cache_enabled_peer_namespaces_and_cache_allowlist() {
        let peer_id = nod_domain::identity::NodeKeypair::from_secret_bytes([44; 32])
            .node_id()
            .to_hex();
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        let raw = format!(
            "[cache]\nenabled = true\n[cache.peer]\nenabled = true\nnamespaces = [\"default\"]\nallow_store_paths = [\"{root}\"]\n[store.serve]\nenabled = true\n[capabilities]\nenabled = [\"store.serve\", \"cache.serve\"]\n[peers.edge]\nnode_id = \"{peer_id}\"\nendpoint = \"nod-iroh:v1:test\"\nnamespaces = [\"edge\"]\n"
        );
        let config = NodeConfig::parse(&raw).unwrap();
        let options = CachePeerServiceOptions::from_node_config(&config).unwrap();
        assert!(options.store_serve.enabled);
        assert!(options
            .serve_namespaces
            .contains(&CacheNamespace::parse("edge").unwrap()));
        assert!(!options
            .serve_namespaces
            .contains(&CacheNamespace::parse("default").unwrap()));
        assert!(options.allow_store_paths.contains(root));
        assert!(options.tier2_serving_enabled);
        // `[store.serve]` no longer accepts cache namespaces.
        assert!(
            NodeConfig::parse("[store.serve]\nenabled = true\nnamespaces = [\"default\"]\n")
                .is_err()
        );

        let disabled = NodeConfig::parse(&raw.replace(
            "enabled = true\n[cache.peer]",
            "enabled = false\n[cache.peer]",
        ))
        .unwrap();
        let options = CachePeerServiceOptions::from_node_config(&disabled).unwrap();
        assert!(!options.store_serve.enabled);
        assert!(!options.tier2_serving_enabled);
    }

    #[test]
    fn bandwidth_cap_combines_conservatively() {
        assert_eq!(combine_bandwidth_cap(0, 0), 0);
        assert_eq!(combine_bandwidth_cap(0, 10), 10);
        assert_eq!(combine_bandwidth_cap(5, 0), 5);
        assert_eq!(combine_bandwidth_cap(5, 10), 5);
    }
}
