//! Deterministic multi-source cache fetch pipeline (Tier 0 peers, Tier 2
//! cache nodes, Tier 1 staging/resume and explicit upstream HTTP fallback).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tokio::task::JoinSet;

use nod_domain::artifact::{
    ensure_disk_space, required_import_space, validate_nix_store_path, ArtifactError, ArtifactHash,
};
use nod_domain::cache::model::*;
use nod_domain::cache::peer::*;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::NodeId;
use nod_domain::node_config::HttpCacheConfig;
use nod_domain::ports::cache::{CacheNixExportPort, CachePeerCandidate};
use nod_domain::time::Timestamp;

use super::{
    error_code, verify_upstream_narinfo_trust, CacheFetchRequest, CachePeerService, PeerDeps,
};

/// One selectable fetch source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchSource {
    /// Explicit trusted peer candidate.
    Peer(CachePeerCandidate),
    /// Explicit upstream HTTP cache base URL.
    Upstream(HttpCacheConfig),
}

impl FetchSource {
    /// Deterministic source key for quarantine/accounting.
    pub fn key(&self) -> String {
        match self {
            FetchSource::Peer(candidate) => {
                format!("peer:{}:{}", candidate.node_id, candidate.tier.as_str())
            }
            FetchSource::Upstream(config) => format!("upstream:{}", config.base_url),
        }
    }

    /// Source tier.
    pub fn tier(&self) -> CacheTier {
        match self {
            FetchSource::Peer(candidate) => candidate.tier,
            FetchSource::Upstream(_) => CacheTier::Upstream,
        }
    }

    /// Peer node id when the source is a peer.
    pub fn node_id(&self) -> Option<NodeId> {
        match self {
            FetchSource::Peer(candidate) => Some(candidate.node_id),
            FetchSource::Upstream(_) => None,
        }
    }
}

/// Pure source selector over explicit peer candidates and upstream caches.
///
/// Ordering is deterministic: Tier 0 peers, Tier 2 peers, then upstream HTTP
/// caches in configured order, with node id/name/base URL tie-breaks. Sources
/// quarantined until `now` or expired hints are excluded.
pub fn select_fetch_sources(
    candidates: &[CachePeerCandidate],
    upstream: &[HttpCacheConfig],
    blacklist: &BTreeMap<String, Timestamp>,
    now: Timestamp,
) -> Vec<FetchSource> {
    let mut peers: Vec<CachePeerCandidate> = candidates
        .iter()
        .filter(|candidate| {
            candidate.expires_at.is_none_or(|expires| now < expires)
                && !blacklist
                    .get(&format!(
                        "peer:{}:{}",
                        candidate.node_id,
                        candidate.tier.as_str()
                    ))
                    .is_some_and(|until| now < *until)
        })
        .cloned()
        .collect();
    peers.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.node_id.cmp(&right.node_id))
            .then_with(|| left.name.cmp(&right.name))
            .then_with(|| left.endpoint.cmp(&right.endpoint))
    });
    let mut sources: Vec<FetchSource> = peers.into_iter().map(FetchSource::Peer).collect();
    for config in upstream {
        let key = format!("upstream:{}", config.base_url);
        if !blacklist.get(&key).is_some_and(|until| now < *until) {
            sources.push(FetchSource::Upstream(config.clone()));
        }
    }
    sources
}

#[derive(Debug, Clone, Default)]
struct FetchAccounting {
    metrics: CachePeerMetrics,
    sources: BTreeMap<(CacheTier, Option<NodeId>), (u64, u64)>,
}

impl FetchAccounting {
    fn record_source(&mut self, tier: CacheTier, node_id: Option<NodeId>, chunks: u64, bytes: u64) {
        if chunks == 0 && bytes == 0 {
            return;
        }
        match tier {
            CacheTier::Tier0 => {
                self.metrics.source_tier0_chunks =
                    self.metrics.source_tier0_chunks.saturating_add(chunks);
                self.metrics.source_tier0_bytes =
                    self.metrics.source_tier0_bytes.saturating_add(bytes);
            }
            CacheTier::Tier1 => {
                self.metrics.source_tier1_chunks =
                    self.metrics.source_tier1_chunks.saturating_add(chunks);
                self.metrics.source_tier1_bytes =
                    self.metrics.source_tier1_bytes.saturating_add(bytes);
            }
            CacheTier::Tier2 => {
                self.metrics.source_tier2_chunks =
                    self.metrics.source_tier2_chunks.saturating_add(chunks);
                self.metrics.source_tier2_bytes =
                    self.metrics.source_tier2_bytes.saturating_add(bytes);
            }
            CacheTier::Upstream => {
                self.metrics.source_upstream_chunks =
                    self.metrics.source_upstream_chunks.saturating_add(chunks);
                self.metrics.source_upstream_bytes =
                    self.metrics.source_upstream_bytes.saturating_add(bytes);
            }
        }
        let entry = self.sources.entry((tier, node_id)).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(chunks);
        entry.1 = entry.1.saturating_add(bytes);
    }
}

#[derive(Debug, Clone)]
struct ChunkLocation {
    manifest: CacheManifest,
    manifest_hash: ArtifactHash,
    chunk_index: u32,
}

#[derive(Debug, Clone, Default)]
struct FetchSourceOutcome {
    completed: Vec<(ArtifactHash, u64)>,
    error: Option<NodError>,
    corrupt: bool,
}

impl FetchSourceOutcome {
    fn failed(&self) -> bool {
        self.error.is_some()
    }
}

async fn try_query_local_metadata(
    nix_export: &Arc<dyn CacheNixExportPort>,
    path: &str,
) -> Result<Option<StorePathMetadata>, NodError> {
    if !nix_export.has_store_path(path).await? {
        return Ok(None);
    }
    let paths = match nix_export.query_paths(path, false).await {
        Ok(paths) => paths,
        Err(_) => return Ok(None),
    };
    Ok(paths.into_iter().find(|entry| entry.store_path == path))
}

async fn query_local_metadata(
    nix_export: &Arc<dyn CacheNixExportPort>,
    path: &str,
) -> Result<StorePathMetadata, NodError> {
    let paths = nix_export.query_paths(path, false).await?;
    paths
        .into_iter()
        .find(|entry| entry.store_path == path)
        .ok_or_else(|| NodError::artifact("cache.tier0.missing", "local store path is missing"))
}

async fn resolve_manifest_for_fetch(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    expected_hash: Option<&ArtifactHash>,
    accounting: &mut FetchAccounting,
) -> Result<(CacheManifest, ArtifactHash, CacheTier, Option<NodeId>), NodError> {
    if let Some(entry) = deps.cache.lookup_manifest(namespace, store_path).await? {
        if expected_hash.is_none_or(|expected| expected == &entry.manifest_hash) {
            return Ok((entry.manifest, entry.manifest_hash, CacheTier::Tier2, None));
        }
        return Err(NodError::artifact(
            "cache.conflict",
            "local cache manifest hash does not match the requested hash",
        ));
    }
    let now = deps.cache.now();
    let candidates = discover_candidates(deps, namespace, &[store_path.to_string()]).await?;
    let blacklist = deps.blacklist_snapshot();
    let sources = select_fetch_sources(
        &candidates,
        &deps.options.upstream_http_caches,
        &blacklist,
        now,
    );
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    let mut last_error: Option<NodError> = None;
    for source in sources {
        match &source {
            FetchSource::Peer(candidate) => {
                let Some(client) = &deps.client else {
                    accounting.metrics.peer_failures =
                        accounting.metrics.peer_failures.saturating_add(1);
                    accounting.metrics.peer_fallbacks =
                        accounting.metrics.peer_fallbacks.saturating_add(1);
                    last_error = Some(NodError::artifact(
                        "cache.peer.unavailable",
                        "no outbound peer cache client is bound",
                    ));
                    continue;
                };
                let result = match tokio::time::timeout(
                    timeout,
                    client.fetch_manifest(candidate, namespace, store_path),
                )
                .await
                {
                    Ok(result) => result,
                    Err(_) => Err(NodError::timeout("peer manifest request timed out")),
                };
                match result {
                    Ok(data) => {
                        if data.namespace != *namespace || data.store_path != store_path {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            last_error = Some(NodError::artifact(
                                "cache.peer.invalid",
                                "peer manifest response namespace/store path mismatch",
                            ));
                            continue;
                        }
                        let actual = match data.manifest.manifest_hash() {
                            Ok(hash) => hash,
                            Err(error) => {
                                accounting.metrics.peer_failures =
                                    accounting.metrics.peer_failures.saturating_add(1);
                                accounting.metrics.peer_fallbacks =
                                    accounting.metrics.peer_fallbacks.saturating_add(1);
                                last_error = Some(NodError::from(error));
                                continue;
                            }
                        };
                        if actual != data.manifest_hash
                            || expected_hash.is_some_and(|expected| expected != &data.manifest_hash)
                        {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            last_error = Some(NodError::artifact(
                                "cache.peer.invalid",
                                "peer manifest hash mismatch",
                            ));
                            continue;
                        }
                        if let Err(error) = deps
                            .cache
                            .verify_incoming_manifest(namespace, &data.manifest)
                            .await
                        {
                            accounting.metrics.peer_failures =
                                accounting.metrics.peer_failures.saturating_add(1);
                            accounting.metrics.peer_fallbacks =
                                accounting.metrics.peer_fallbacks.saturating_add(1);
                            deps.quarantine_source(&source.key());
                            last_error = Some(error);
                            continue;
                        }
                        deps.record_availability(CacheAvailabilityRecord {
                            node_id: candidate.node_id,
                            namespace: namespace.clone(),
                            store_path: Some(store_path.to_string()),
                            manifest_hash: data.manifest_hash,
                            tier: data.tier,
                            expires_at: now
                                + chrono::Duration::seconds(
                                    i64::try_from(deps.options.fetch.availability_ttl_secs)
                                        .unwrap_or(i64::MAX),
                                ),
                            capacity_hint: None,
                            authoritative: true,
                        });
                        return Ok((
                            data.manifest,
                            data.manifest_hash,
                            data.tier,
                            Some(candidate.node_id),
                        ));
                    }
                    Err(error) => {
                        accounting.metrics.peer_failures =
                            accounting.metrics.peer_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        deps.quarantine_source(&source.key());
                        last_error = Some(error);
                    }
                }
            }
            FetchSource::Upstream(config) => {
                let Some(upstream) = &deps.upstream else {
                    accounting.metrics.upstream_http_failures =
                        accounting.metrics.upstream_http_failures.saturating_add(1);
                    accounting.metrics.peer_fallbacks =
                        accounting.metrics.peer_fallbacks.saturating_add(1);
                    last_error = Some(NodError::artifact(
                        "cache.upstream.unavailable",
                        "no upstream HTTP cache adapter is bound",
                    ));
                    continue;
                };
                accounting.metrics.upstream_http_requests =
                    accounting.metrics.upstream_http_requests.saturating_add(1);
                match deps
                    .resolve_upstream_manifest(
                        namespace,
                        store_path,
                        config,
                        upstream,
                        expected_hash,
                    )
                    .await
                {
                    Ok(Some((manifest, hash))) => {
                        return Ok((manifest, hash, CacheTier::Upstream, None));
                    }
                    Ok(None) => {
                        accounting.metrics.upstream_http_failures =
                            accounting.metrics.upstream_http_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        last_error = Some(NodError::artifact(
                            "cache.upstream.not_found",
                            "upstream HTTP cache has no narinfo for store path",
                        ));
                    }
                    Err(error) => {
                        accounting.metrics.upstream_http_failures =
                            accounting.metrics.upstream_http_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        deps.quarantine_source(&source.key());
                        last_error = Some(error);
                    }
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        NodError::artifact(
            "cache.not_found",
            "no authorized source has a manifest for this store path",
        )
    }))
}

async fn discover_candidates(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    paths: &[String],
) -> Result<Vec<CachePeerCandidate>, NodError> {
    let Some(discovery) = &deps.discovery else {
        return Ok(Vec::new());
    };
    let mut by_key: BTreeMap<(String, CacheTier, NodeId), CachePeerCandidate> = BTreeMap::new();
    for path in paths {
        for candidate in discovery.candidates(namespace, path).await? {
            by_key.insert(
                (
                    candidate.endpoint.clone(),
                    candidate.tier,
                    candidate.node_id,
                ),
                candidate,
            );
        }
    }
    Ok(by_key.into_values().collect())
}

fn record_import_availability(
    deps: &PeerDeps,
    namespace: &CacheNamespace,
    store_path: &str,
    manifest_hash: ArtifactHash,
) {
    let Some(node_id) = deps.cache.node_signer_id() else {
        return;
    };
    deps.record_availability(CacheAvailabilityRecord {
        node_id,
        namespace: namespace.clone(),
        store_path: Some(store_path.to_string()),
        manifest_hash,
        tier: CacheTier::Tier0,
        expires_at: deps.cache.now()
            + chrono::Duration::seconds(
                i64::try_from(deps.options.fetch.availability_ttl_secs).unwrap_or(i64::MAX),
            ),
        capacity_hint: None,
        authoritative: true,
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn fetch_locked(
    deps: Arc<PeerDeps>,
    request: &CacheFetchRequest,
    locks: &Mutex<BTreeMap<String, Arc<Mutex<()>>>>,
) -> Result<CacheFetchReport, NodError> {
    validate_nix_store_path(&request.store_path)?;
    request.namespace.validate()?;
    let lock_key = format!("{}\0{}", request.namespace, request.store_path);
    let lock = {
        let mut table = locks.lock().await;
        table
            .entry(lock_key.clone())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    let result = {
        let _guard = lock.lock().await;
        let started = Instant::now();
        let mut accounting = FetchAccounting::default();
        let result = fetch_pipeline(deps.clone(), request, &mut accounting).await;
        drop(_guard);
        drop(lock);
        {
            let mut table = locks.lock().await;
            if table
                .get(&lock_key)
                .is_some_and(|entry| Arc::strong_count(entry) == 1)
            {
                table.remove(&lock_key);
            }
        }
        (started, accounting, result)
    };
    let (started, accounting, result) = result;
    match result {
        Ok(report) => {
            let mut peer = accounting.metrics;
            peer.fetches = peer.fetches.saturating_add(1);
            peer.imports = peer
                .imports
                .saturating_add(usize::from(!report.imported_paths.is_empty()) as u64);
            peer.imported_paths = peer
                .imported_paths
                .saturating_add(report.imported_paths.len() as u64);
            let _ = deps
                .cache
                .add_metrics_checked(
                    &request.namespace,
                    &CacheMetrics {
                        peer,
                        ..Default::default()
                    },
                )
                .await;
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.fetch",
                    "fetch",
                    "completed",
                    format!(
                        "namespace={} path_hash={} bytes_fetched={} chunks_fetched={} imported={} skipped_local={}",
                        request.namespace,
                        nod_domain::cache::nix::store_path_hash(&request.store_path)
                            .unwrap_or("unknown"),
                        report.bytes_fetched,
                        report.chunks_fetched,
                        report.imported_paths.len(),
                        report.local_store_skips
                    ),
                    started,
                )
                .await;
            deps.cache.publish_event(Event::CacheFetchCompleted {
                namespace: request.namespace.to_string(),
                store_path_hash: nod_domain::cache::nix::store_path_hash(&request.store_path)
                    .unwrap_or("unknown")
                    .to_string(),
                chunks_fetched: report.chunks_fetched,
                bytes_fetched: report.bytes_fetched,
                imported_paths: report.imported_paths.len() as u64,
                local_store_skips: report.local_store_skips,
            });
            deps.cache.publish_usage(CacheUsageEvent {
                namespace: request.namespace.clone(),
                operation: CacheUsageOperation::Fetch,
                bytes_in: report.bytes_fetched,
                bytes_out: 0,
                bytes_deduplicated: report.bytes_from_staging,
                bytes_reclaimed: report.staging_bytes_reclaimed,
                requests: 1,
                manifests: report.imported_paths.len() as u64,
                chunks: report.chunks_total,
                chunks_written: report.chunks_fetched,
                chunks_deduplicated: report.chunks_from_staging,
                correlation_id: request.context.correlation_id.clone(),
                actor: request.context.label(),
                at: deps.cache.now(),
            });
            Ok(report)
        }
        Err(error) => {
            let mut peer = accounting.metrics;
            peer.fetch_failures = peer.fetch_failures.saturating_add(1);
            let _ = deps
                .cache
                .add_metrics_checked(
                    &request.namespace,
                    &CacheMetrics {
                        peer,
                        ..Default::default()
                    },
                )
                .await;
            let _ = deps
                .cache
                .audit_cache_operation(
                    &request.context,
                    "cache.fetch",
                    "fetch",
                    "failed",
                    format!(
                        "namespace={} path_hash={} error={}",
                        request.namespace,
                        nod_domain::cache::nix::store_path_hash(&request.store_path)
                            .unwrap_or("unknown"),
                        error_code(&error)
                    ),
                    started,
                )
                .await;
            Err(error)
        }
    }
}

async fn fetch_pipeline(
    deps: Arc<PeerDeps>,
    request: &CacheFetchRequest,
    accounting: &mut FetchAccounting,
) -> Result<CacheFetchReport, NodError> {
    validate_nix_store_path(&request.store_path)?;
    request.namespace.validate()?;
    let namespace = request.namespace.clone();
    let _record = deps.cache.namespace_record_checked(&namespace).await?;
    let limits = deps.cache.options().limits.clone();
    let nix_export = deps.cache.ports().nix_export.clone().ok_or_else(|| {
        NodError::artifact(
            "cache.nix_unavailable",
            "no Nix NAR export adapter is bound",
        )
    })?;
    let storage = deps.cache.ports().storage.clone();

    if !request.closure && nix_export.has_store_path(&request.store_path).await? {
        let metadata = query_local_metadata(&nix_export, &request.store_path).await?;
        accounting.metrics.local_store_skips =
            accounting.metrics.local_store_skips.saturating_add(1);
        accounting.metrics.local_store_bytes_skipped = accounting
            .metrics
            .local_store_bytes_skipped
            .saturating_add(metadata.nar_size);
        return Ok(CacheFetchReport {
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            manifest_hash: None,
            nar_hash: metadata.nar_hash,
            nar_size: metadata.nar_size,
            closure_paths: vec![request.store_path.clone()],
            already_present: true,
            chunks_total: 0,
            chunks_from_staging: 0,
            bytes_from_staging: 0,
            chunks_fetched: 0,
            bytes_fetched: 0,
            local_store_skips: 1,
            bytes_skipped_local: metadata.nar_size,
            imported_paths: Vec::new(),
            gc_root: None,
            staging_bytes_reclaimed: 0,
            staging_chunks_reclaimed: 0,
            sources: Vec::new(),
        });
    }

    let mut manifests: BTreeMap<String, CacheManifest> = BTreeMap::new();
    let mut hashes: BTreeMap<String, ArtifactHash> = BTreeMap::new();
    let mut local_meta: BTreeMap<String, StorePathMetadata> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut scheduled: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<(String, bool)> = vec![(request.store_path.clone(), false)];
    scheduled.insert(request.store_path.clone());
    while let Some((path, expanded)) = stack.pop() {
        if expanded {
            order.push(path);
            continue;
        }
        if let Some(meta) = try_query_local_metadata(&nix_export, &path).await? {
            local_meta.insert(path.clone(), meta.clone());
            stack.push((path.clone(), true));
            for reference in meta.references.iter().rev() {
                if reference == &path {
                    continue;
                }
                if !request.closure && !nix_export.has_store_path(reference).await? {
                    return Err(ArtifactError::ClosureIncomplete(format!(
                        "reference {reference} is not present locally and closure expansion is disabled"
                    ))
                    .into());
                }
                if scheduled.insert(reference.clone()) {
                    stack.push((reference.clone(), false));
                }
            }
            if manifests.len() + local_meta.len() > limits.max_closure_paths {
                return Err(ArtifactError::LimitExceeded(format!(
                    "closure exceeds {} paths",
                    limits.max_closure_paths
                ))
                .into());
            }
            continue;
        }
        match resolve_manifest_for_fetch(&deps, &namespace, &path, None, accounting).await {
            Ok((manifest, hash, _tier, _node)) => {
                stack.push((path.clone(), true));
                let references = manifest.references.clone();
                manifests.insert(path.clone(), manifest);
                hashes.insert(path.clone(), hash);
                for reference in references.iter().rev() {
                    if reference == &path {
                        continue;
                    }
                    if !request.closure && !nix_export.has_store_path(reference).await? {
                        return Err(ArtifactError::ClosureIncomplete(format!(
                            "reference {reference} is not present locally and closure expansion is disabled"
                        ))
                        .into());
                    }
                    if scheduled.insert(reference.clone()) {
                        stack.push((reference.clone(), false));
                    }
                }
                if manifests.len() + local_meta.len() > limits.max_closure_paths {
                    return Err(ArtifactError::LimitExceeded(format!(
                        "closure exceeds {} paths",
                        limits.max_closure_paths
                    ))
                    .into());
                }
            }
            Err(error) => {
                if path == request.store_path {
                    return Err(error);
                }
                return Err(NodError::artifact(
                    "cache.closure",
                    format!(
                        "reference store path could not be resolved: {}",
                        error_code(&error)
                    ),
                ));
            }
        }
    }

    let closure_paths = order.clone();
    let local_store_skips = local_meta.len() as u64;
    let bytes_skipped_local = local_meta
        .values()
        .map(|meta| meta.nar_size)
        .fold(0u64, u64::saturating_add);
    accounting.metrics.local_store_skips = accounting
        .metrics
        .local_store_skips
        .saturating_add(local_store_skips);
    accounting.metrics.local_store_bytes_skipped = accounting
        .metrics
        .local_store_bytes_skipped
        .saturating_add(bytes_skipped_local);

    let import_paths: Vec<String> = order
        .iter()
        .filter(|path| !local_meta.contains_key(*path))
        .cloned()
        .collect();
    let root_meta = local_meta
        .get(&request.store_path)
        .cloned()
        .or_else(|| {
            manifests
                .get(&request.store_path)
                .map(|manifest| StorePathMetadata {
                    store_path: manifest.store_path.clone(),
                    nar_hash: manifest.nar_hash,
                    nar_size: manifest.nar_size,
                    references: manifest.references.clone(),
                    deriver: manifest.deriver.clone(),
                    ca: manifest.ca.clone(),
                    signatures: manifest.sigs.clone(),
                })
        })
        .ok_or_else(|| NodError::internal("resolved closure is missing the requested root path"))?;

    if import_paths.is_empty() {
        if let Some(hash) = hashes.get(&request.store_path) {
            record_import_availability(&deps, &namespace, &request.store_path, *hash);
        }
        return Ok(CacheFetchReport {
            namespace: namespace.clone(),
            store_path: request.store_path.clone(),
            manifest_hash: hashes.get(&request.store_path).copied(),
            nar_hash: root_meta.nar_hash,
            nar_size: root_meta.nar_size,
            closure_paths,
            already_present: true,
            chunks_total: 0,
            chunks_from_staging: 0,
            bytes_from_staging: 0,
            chunks_fetched: 0,
            bytes_fetched: 0,
            local_store_skips,
            bytes_skipped_local,
            imported_paths: Vec::new(),
            gc_root: None,
            staging_bytes_reclaimed: 0,
            staging_chunks_reclaimed: 0,
            sources: Vec::new(),
        });
    }

    let import_manifests: Vec<&CacheManifest> = import_paths
        .iter()
        .filter_map(|path| manifests.get(path))
        .collect();
    if import_manifests.len() != import_paths.len() {
        return Err(NodError::internal(
            "import closure contains a path without a manifest",
        ));
    }
    let needs = unique_stage_needs(&import_manifests)?;
    for need in &needs {
        need.validate(limits.max_chunk_bytes)?;
    }
    let total_import_bytes = import_manifests
        .iter()
        .map(|manifest| manifest.nar_size)
        .fold(0u64, u64::saturating_add);
    ensure_disk_space(
        required_import_space(total_import_bytes),
        nix_export.available_bytes().await?,
    )?;

    let lease = deps.staging.acquire_operation(&namespace, &needs).await?;
    let available: BTreeSet<ArtifactHash> = lease.available_chunks.iter().copied().collect();
    let chunks_total = needs.len() as u64;
    let chunks_from_staging = available.len() as u64;
    let bytes_from_staging = needs
        .iter()
        .filter(|need| available.contains(&need.content_hash))
        .map(|need| need.raw_len)
        .fold(0u64, u64::saturating_add);
    accounting.record_source(
        CacheTier::Tier1,
        None,
        chunks_from_staging,
        bytes_from_staging,
    );
    let missing: Vec<ArtifactHash> = needs
        .iter()
        .filter(|need| !available.contains(&need.content_hash))
        .map(|need| need.content_hash)
        .collect();
    let bytes_fetched = needs
        .iter()
        .filter(|need| !available.contains(&need.content_hash))
        .map(|need| need.raw_len)
        .fold(0u64, u64::saturating_add);
    let mut locations: BTreeMap<ArtifactHash, ChunkLocation> = BTreeMap::new();
    if !missing.is_empty() {
        let mut sorted_paths: Vec<&String> = import_paths.iter().collect();
        sorted_paths.sort();
        for path in sorted_paths {
            let Some(manifest) = manifests.get(path) else {
                continue;
            };
            let Some(manifest_hash) = hashes.get(path).copied() else {
                continue;
            };
            for (index, chunk) in manifest.chunks.iter().enumerate() {
                locations
                    .entry(chunk.content_hash)
                    .or_insert_with(|| ChunkLocation {
                        manifest: manifest.clone(),
                        manifest_hash,
                        chunk_index: index as u32,
                    });
            }
        }
        if let Err(error) = fetch_missing_arc(
            deps.clone(),
            &namespace,
            &missing,
            &locations,
            &lease,
            &limits,
            &import_paths,
            accounting,
        )
        .await
        {
            let _ = deps.staging.finish_failure(&lease).await;
            return Err(error);
        }
    }

    let mut imported_paths = Vec::new();
    let mut root_gc_root = None;
    let mut imported_chunk_hashes = BTreeSet::new();
    for path in &import_paths {
        let Some(manifest) = manifests.get(path).cloned() else {
            let _ = deps.staging.finish_failure(&lease).await;
            return Err(NodError::internal("manifest missing during import"));
        };
        let temp = match storage.create_temp_file("cache-fetch").await {
            Ok(path) => path,
            Err(error) => {
                let _ = deps.staging.finish_failure(&lease).await;
                return Err(error);
            }
        };
        let result: Result<CacheImportOutcome, NodError> = async {
            deps.staging
                .assemble_chunks(&namespace, &manifest, &temp, &limits)
                .await?;
            let record = deps.cache.namespace_record_checked(&namespace).await?;
            nix_export
                .import_nar_manifest(&temp, &manifest, &record.trust, &limits)
                .await
        }
        .await;
        let _ = storage.remove_temp_file(&temp).await;
        match result {
            Ok(outcome) => {
                if outcome.already_present {
                    accounting.metrics.local_store_skips =
                        accounting.metrics.local_store_skips.saturating_add(1);
                    accounting.metrics.local_store_bytes_skipped = accounting
                        .metrics
                        .local_store_bytes_skipped
                        .saturating_add(manifest.nar_size);
                } else {
                    imported_paths.push(path.clone());
                }
                if path == &request.store_path {
                    root_gc_root = Some(outcome.gc_root);
                }
                for chunk in &manifest.chunks {
                    imported_chunk_hashes.insert(chunk.content_hash);
                }
            }
            Err(error) => {
                let _ = deps.staging.finish_failure(&lease).await;
                return Err(error);
            }
        }
    }
    let imported_hashes: Vec<ArtifactHash> = imported_chunk_hashes.into_iter().collect();
    let release = deps
        .staging
        .finish_success(&lease, &imported_hashes)
        .await?;
    let expected_closure: Vec<String> = order.clone();
    nix_export
        .verify_closure_complete(&request.store_path, &expected_closure)
        .await?;
    if let Some(hash) = hashes.get(&request.store_path).copied() {
        record_import_availability(&deps, &namespace, &request.store_path, hash);
    }
    let chunks_fetched = missing.len() as u64;
    let mut sources: Vec<CacheSourceUsage> = accounting
        .sources
        .iter()
        .map(|((tier, node_id), (chunks, bytes))| CacheSourceUsage {
            tier: *tier,
            node_id: *node_id,
            chunks: *chunks,
            bytes: *bytes,
        })
        .collect();
    sources.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.node_id.cmp(&right.node_id))
    });
    Ok(CacheFetchReport {
        namespace: namespace.clone(),
        store_path: request.store_path.clone(),
        manifest_hash: hashes.get(&request.store_path).copied(),
        nar_hash: root_meta.nar_hash,
        nar_size: root_meta.nar_size,
        closure_paths,
        already_present: imported_paths.is_empty() && local_store_skips > 0,
        chunks_total,
        chunks_from_staging,
        bytes_from_staging,
        chunks_fetched,
        bytes_fetched,
        local_store_skips,
        bytes_skipped_local,
        imported_paths,
        gc_root: root_gc_root,
        staging_bytes_reclaimed: release.bytes_reclaimed,
        staging_chunks_reclaimed: release.chunks_reclaimed,
        sources,
    })
}

#[allow(clippy::too_many_arguments)]
async fn fetch_missing_arc(
    deps: Arc<PeerDeps>,
    namespace: &CacheNamespace,
    missing: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    limits: &CacheLimits,
    import_paths: &[String],
    accounting: &mut FetchAccounting,
) -> Result<(), NodError> {
    let candidates = discover_candidates(&deps, namespace, import_paths).await?;
    let mut remaining: BTreeSet<ArtifactHash> = missing.iter().copied().collect();
    let mut last_error: Option<NodError> = None;
    let max_parallel_sources = deps.options.fetch.max_parallel_sources.max(1) as usize;
    while !remaining.is_empty() {
        let now = deps.cache.now();
        let blacklist = deps.blacklist_snapshot();
        let sources: Vec<FetchSource> = select_fetch_sources(
            &candidates,
            &deps.options.upstream_http_caches,
            &blacklist,
            now,
        );
        if sources.is_empty() {
            return Err(last_error.unwrap_or_else(|| {
                NodError::artifact(
                    "cache.fetch.unavailable",
                    "all cache fetch sources are exhausted or quarantined",
                )
            }));
        }
        let group: Vec<FetchSource> = match sources.first() {
            Some(FetchSource::Peer(candidate)) if candidate.tier == CacheTier::Tier0 => {
                vec![sources[0].clone()]
            }
            _ => sources.into_iter().take(max_parallel_sources).collect(),
        };
        let mut group_progress = 0u64;
        let mut group_failed = false;
        let assigned_lists: Vec<Vec<ArtifactHash>> = if group.len() == 1 {
            vec![remaining.iter().copied().collect()]
        } else {
            let hashes: Vec<ArtifactHash> = remaining.iter().copied().collect();
            let mut buckets: Vec<Vec<ArtifactHash>> = vec![Vec::new(); group.len()];
            for (index, hash) in hashes.iter().enumerate() {
                buckets[index % group.len()].push(*hash);
            }
            buckets
        };
        let mut tasks: JoinSet<(FetchSource, FetchSourceOutcome)> = JoinSet::new();
        for (source, assigned) in group.iter().cloned().zip(assigned_lists) {
            if assigned.is_empty() {
                continue;
            }
            if source.tier() == CacheTier::Upstream {
                accounting.metrics.upstream_http_requests =
                    accounting.metrics.upstream_http_requests.saturating_add(1);
            }
            let deps = deps.clone();
            let namespace = namespace.clone();
            let locations = locations.clone();
            let lease = lease.clone();
            let limits = limits.clone();
            tasks.spawn(async move {
                let outcome = fetch_from_source(
                    deps, &source, &assigned, &locations, &lease, &namespace, &limits,
                )
                .await;
                (source, outcome)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((source, outcome)) => {
                    let completed_bytes = outcome
                        .completed
                        .iter()
                        .map(|(_, bytes)| *bytes)
                        .fold(0u64, u64::saturating_add);
                    let mut newly_completed = 0u64;
                    for (hash, _) in &outcome.completed {
                        if remaining.remove(hash) {
                            newly_completed = newly_completed.saturating_add(1);
                        }
                    }
                    group_progress = group_progress.saturating_add(newly_completed);
                    accounting.record_source(
                        source.tier(),
                        source.node_id(),
                        newly_completed,
                        completed_bytes,
                    );
                    if outcome.failed() {
                        group_failed = true;
                        if outcome.corrupt {
                            accounting.metrics.corrupt_chunks =
                                accounting.metrics.corrupt_chunks.saturating_add(1);
                        }
                        accounting.metrics.peer_failures =
                            accounting.metrics.peer_failures.saturating_add(1);
                        accounting.metrics.peer_fallbacks =
                            accounting.metrics.peer_fallbacks.saturating_add(1);
                        if source.tier() == CacheTier::Upstream {
                            accounting.metrics.upstream_http_failures =
                                accounting.metrics.upstream_http_failures.saturating_add(1);
                        }
                        deps.quarantine_source(&source.key());
                        if let Some(error) = outcome.error {
                            last_error = Some(error);
                        }
                    }
                }
                Err(error) => {
                    group_failed = true;
                    accounting.metrics.peer_failures =
                        accounting.metrics.peer_failures.saturating_add(1);
                    last_error = Some(NodError::artifact(
                        "cache.fetch.task",
                        format!("cache fetch source task failed: {error}"),
                    ));
                }
            }
        }
        if group_progress == 0 && !group_failed {
            return Err(NodError::artifact(
                "cache.fetch.incomplete",
                "cache fetch sources completed without providing remaining chunks",
            ));
        }
    }
    Ok(())
}

async fn fetch_from_source(
    deps: Arc<PeerDeps>,
    source: &FetchSource,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    match source {
        FetchSource::Peer(candidate) => {
            fetch_from_peer(
                deps,
                candidate.clone(),
                assigned,
                locations,
                lease,
                namespace,
                limits,
            )
            .await
        }
        FetchSource::Upstream(config) => {
            fetch_from_upstream(
                deps,
                config.clone(),
                assigned,
                locations,
                lease,
                namespace,
                limits,
            )
            .await
        }
    }
}

async fn fetch_from_peer(
    deps: Arc<PeerDeps>,
    candidate: CachePeerCandidate,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    let Some(client) = deps.client.clone() else {
        return FetchSourceOutcome {
            completed: Vec::new(),
            error: Some(NodError::artifact(
                "cache.peer.unavailable",
                "no outbound peer cache client is bound",
            )),
            corrupt: false,
        };
    };
    let mut by_manifest: BTreeMap<(String, ArtifactHash), (CacheManifest, Vec<u32>)> =
        BTreeMap::new();
    for hash in assigned {
        let Some(location) = locations.get(hash) else {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(NodError::internal("chunk location missing during fetch")),
                corrupt: false,
            };
        };
        by_manifest
            .entry((location.manifest.store_path.clone(), location.manifest_hash))
            .or_insert_with(|| (location.manifest.clone(), Vec::new()))
            .1
            .push(location.chunk_index);
    }
    let max_parallel = deps.options.fetch.max_parallel_chunks.max(1) as usize;
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    let mut completed = Vec::new();
    let mut first_error = None;
    let mut corrupt = false;
    for ((store_path, _planned_manifest_hash), (manifest, mut chunk_indices)) in by_manifest {
        // Tier 0 manifests are synthesized and signed per serving node, so
        // their canonical hash/signature can differ between equivalent peers
        // even when the NAR and chunk map are identical. Resolve this source's
        // own manifest and align the chunk request to it before streaming.
        let remote = match tokio::time::timeout(
            timeout,
            client.fetch_manifest(&candidate, namespace, &store_path),
        )
        .await
        {
            Ok(Ok(remote)) => remote,
            Ok(Err(error)) => {
                first_error.get_or_insert(error);
                continue;
            }
            Err(_) => {
                first_error.get_or_insert_with(|| {
                    NodError::timeout("peer manifest request timed out during chunk fetch")
                });
                continue;
            }
        };
        if remote.namespace != *namespace || remote.store_path != store_path {
            corrupt = true;
            first_error.get_or_insert_with(|| {
                NodError::artifact(
                    "cache.peer.invalid",
                    "peer manifest response namespace/store path mismatch",
                )
            });
            continue;
        }
        let remote_hash = match remote.manifest.manifest_hash() {
            Ok(hash) if hash == remote.manifest_hash => hash,
            Ok(_) => {
                corrupt = true;
                first_error.get_or_insert_with(|| {
                    NodError::artifact("cache.peer.invalid", "peer manifest hash mismatch")
                });
                continue;
            }
            Err(error) => {
                corrupt = true;
                first_error.get_or_insert_with(|| NodError::from(error));
                continue;
            }
        };
        if let Err(error) = deps
            .cache
            .verify_incoming_manifest(namespace, &remote.manifest)
            .await
        {
            corrupt = true;
            first_error.get_or_insert(error);
            continue;
        }
        if remote.manifest.nar_hash != manifest.nar_hash
            || remote.manifest.nar_size != manifest.nar_size
            || remote.manifest.chunks != manifest.chunks
        {
            first_error.get_or_insert_with(|| {
                NodError::artifact(
                    "cache.peer.incompatible",
                    "peer manifest content/chunking does not match planned manifest",
                )
            });
            continue;
        }
        let manifest_hash = remote_hash;
        chunk_indices.sort_unstable();
        chunk_indices.dedup();
        let batches: Vec<Vec<u32>> = if candidate.tier == CacheTier::Tier0
            || chunk_indices.len() <= 1
            || max_parallel <= 1
        {
            vec![chunk_indices]
        } else {
            let parts = chunk_indices.len().min(max_parallel);
            let size = chunk_indices.len().div_ceil(parts);
            chunk_indices
                .chunks(size)
                .map(|part| part.to_vec())
                .collect()
        };
        let semaphore = Arc::new(tokio::sync::Semaphore::new(max_parallel));
        let mut tasks = JoinSet::new();
        for batch in batches {
            let permit = match semaphore.clone().acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    first_error.get_or_insert_with(|| {
                        NodError::artifact("cache.fetch.task", "peer fetch semaphore closed")
                    });
                    continue;
                }
            };
            let client = client.clone();
            let staging = deps.staging.clone();
            let candidate = candidate.clone();
            let manifest = manifest.clone();
            let lease = lease.clone();
            let namespace = namespace.clone();
            let store_path = store_path.clone();
            let limits = limits.clone();
            tasks.spawn(async move {
                let _permit = permit;
                let mut batch_completed = Vec::new();
                let request_id = uuid::Uuid::new_v4().to_string();
                let query = CachePeerChunkQuery {
                    request_id: request_id.clone(),
                    namespace,
                    store_path,
                    manifest_hash,
                    chunks: batch.clone(),
                };
                let stream_result =
                    tokio::time::timeout(timeout, client.open_chunk_stream(&candidate, query))
                        .await;
                let mut stream = match stream_result {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(error)) => return (batch_completed, Some(error), false),
                    Err(_) => {
                        return (
                            batch_completed,
                            Some(NodError::timeout("peer chunk stream request timed out")),
                            false,
                        )
                    }
                };
                let requested: BTreeSet<u32> = batch.iter().copied().collect();
                let mut seen = BTreeSet::new();
                let mut error = None;
                let mut corrupt = false;
                loop {
                    let next = tokio::time::timeout(timeout, stream.next_chunk()).await;
                    match next {
                        Ok(Ok(Some(chunk))) => {
                            let index = chunk.chunk_index;
                            if !requested.contains(&index) || !seen.insert(index) {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk index was not requested or duplicated",
                                ));
                                break;
                            }
                            let Some(manifest_chunk) = manifest.chunks.get(index as usize) else {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk index out of manifest bounds",
                                ));
                                break;
                            };
                            if chunk.request_id != request_id
                                || chunk.namespace != manifest.namespace
                                || chunk.store_path != manifest.store_path
                                || chunk.manifest_hash != manifest_hash
                            {
                                corrupt = true;
                                error = Some(NodError::artifact(
                                    "cache.peer.invalid",
                                    "peer chunk metadata does not match request/manifest",
                                ));
                                break;
                            }
                            if let Err(verify_error) = verify_chunk_against_manifest(
                                manifest_chunk,
                                index,
                                &chunk,
                                limits.max_chunk_bytes,
                            ) {
                                corrupt = true;
                                error = Some(NodError::from(verify_error));
                                break;
                            }
                            if let Err(put_error) = staging
                                .put_chunk(
                                    &lease,
                                    &chunk.content_hash,
                                    &chunk.data,
                                    limits.max_chunk_bytes,
                                )
                                .await
                            {
                                corrupt = matches!(
                                    put_error,
                                    NodError::Artifact { ref code, .. }
                                        if code.contains("hash_mismatch")
                                            || code.contains("invalid")
                                );
                                error = Some(put_error);
                                break;
                            }
                            batch_completed.push((chunk.content_hash, chunk.raw_len));
                        }
                        Ok(Ok(None)) => break,
                        Ok(Err(stream_error)) => {
                            error = Some(stream_error);
                            break;
                        }
                        Err(_) => {
                            error = Some(NodError::timeout("peer chunk stream timed out"));
                            break;
                        }
                    }
                }
                let _ = stream.close().await;
                if error.is_none() && seen != requested {
                    error = Some(NodError::artifact(
                        "cache.peer.truncated",
                        "peer chunk stream ended before all requested chunks",
                    ));
                }
                (batch_completed, error, corrupt)
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok((batch_completed, error, batch_corrupt)) => {
                    completed.extend(batch_completed);
                    corrupt |= batch_corrupt;
                    if let Some(error) = error {
                        first_error.get_or_insert(error);
                    }
                }
                Err(error) => {
                    first_error.get_or_insert_with(|| {
                        NodError::artifact(
                            "cache.fetch.task",
                            format!("peer chunk task failed: {error}"),
                        )
                    });
                }
            }
        }
    }
    FetchSourceOutcome {
        completed,
        error: first_error,
        corrupt,
    }
}

async fn fetch_from_upstream(
    deps: Arc<PeerDeps>,
    config: HttpCacheConfig,
    assigned: &[ArtifactHash],
    locations: &BTreeMap<ArtifactHash, ChunkLocation>,
    lease: &CacheStageLease,
    namespace: &CacheNamespace,
    limits: &CacheLimits,
) -> FetchSourceOutcome {
    let Some(upstream) = deps.upstream.clone() else {
        return FetchSourceOutcome {
            completed: Vec::new(),
            error: Some(NodError::artifact(
                "cache.upstream.unavailable",
                "no upstream HTTP cache adapter is bound",
            )),
            corrupt: false,
        };
    };
    let storage = deps.cache.ports().storage.clone();
    let data = deps.cache.ports().data.clone();
    let record = match deps.cache.namespace_record_checked(namespace).await {
        Ok(record) => record,
        Err(error) => {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(error),
                corrupt: false,
            }
        }
    };
    let mut by_manifest: BTreeMap<(String, ArtifactHash), (CacheManifest, Vec<ArtifactHash>)> =
        BTreeMap::new();
    for hash in assigned {
        let Some(location) = locations.get(hash) else {
            return FetchSourceOutcome {
                completed: Vec::new(),
                error: Some(NodError::internal(
                    "chunk location missing during upstream fetch",
                )),
                corrupt: false,
            };
        };
        by_manifest
            .entry((location.manifest.store_path.clone(), location.manifest_hash))
            .or_insert_with(|| (location.manifest.clone(), Vec::new()))
            .1
            .push(*hash);
    }
    let mut completed = Vec::new();
    let mut first_error = None;
    let mut corrupt = false;
    let timeout = Duration::from_secs(deps.options.fetch.request_timeout_secs);
    for ((_, _), (manifest, hashes)) in by_manifest {
        let result: Result<Vec<(ArtifactHash, u64)>, NodError> = async {
            let info = match tokio::time::timeout(
                timeout,
                upstream.fetch_narinfo(&config, &manifest.store_path, limits),
            )
            .await
            {
                Ok(result) => result?,
                Err(_) => return Err(NodError::timeout("upstream narinfo request timed out")),
            };
            let Some(info) = info else {
                return Err(NodError::artifact(
                    "cache.upstream.not_found",
                    "upstream cache has no narinfo for store path",
                ));
            };
            verify_upstream_narinfo_trust(&record.trust, &info)?;
            validate_upstream_narinfo(&info, &manifest, limits)?;
            let temp = storage.create_temp_file("upstream-chunks").await?;
            let result: Result<Vec<(ArtifactHash, u64)>, NodError> = async {
                upstream.download_nar(&config, &info, &temp, limits).await?;
                let spec = ChunkingSpec::parse(&manifest.chunking)?;
                let scan = data
                    .scan_nar_file(
                        &temp,
                        spec,
                        limits,
                        Some(manifest.nar_hash),
                        Some(manifest.nar_size),
                    )
                    .await?;
                if scan.chunks != manifest.chunks {
                    return Err(NodError::artifact(
                        "cache.upstream.parity",
                        "upstream NAR chunking does not match manifest chunk map",
                    ));
                }
                let mut batch_completed = Vec::new();
                for hash in &hashes {
                    let Some(location) = locations.get(hash) else {
                        continue;
                    };
                    let Some(chunk) = manifest.chunks.get(location.chunk_index as usize) else {
                        return Err(NodError::artifact(
                            "cache.upstream.invalid",
                            "manifest chunk index out of bounds",
                        ));
                    };
                    if &chunk.content_hash != hash {
                        return Err(NodError::artifact(
                            "cache.upstream.invalid",
                            "manifest chunk hash/index mismatch",
                        ));
                    }
                    let bytes = storage
                        .read_temp_range(&temp, chunk.offset, chunk.raw_len)
                        .await?;
                    if bytes.len() as u64 != chunk.raw_len {
                        return Err(ArtifactError::HashMismatch {
                            expected: format!("{} bytes", chunk.raw_len),
                            actual: format!("{} bytes", bytes.len()),
                        }
                        .into());
                    }
                    let actual = ArtifactHash::of_bytes(&bytes);
                    if actual != *hash {
                        return Err(ArtifactError::HashMismatch {
                            expected: hash.to_hex(),
                            actual: actual.to_hex(),
                        }
                        .into());
                    }
                    deps.staging
                        .put_chunk(lease, hash, &bytes, limits.max_chunk_bytes)
                        .await?;
                    batch_completed.push((*hash, chunk.raw_len));
                }
                Ok(batch_completed)
            }
            .await;
            let _ = storage.remove_temp_file(&temp).await;
            result
        }
        .await;
        match result {
            Ok(batch_completed) => completed.extend(batch_completed),
            Err(error) => {
                corrupt = matches!(
                    error,
                    NodError::Artifact { ref code, .. }
                        if code.contains("hash_mismatch") || code.contains("parity")
                );
                first_error.get_or_insert(error);
            }
        }
    }
    FetchSourceOutcome {
        completed,
        error: first_error,
        corrupt,
    }
}

impl CachePeerService {
    /// Fetches, verifies and imports a store path/closure from authorized
    /// peers or explicit upstream HTTP caches.
    pub async fn fetch(&self, request: CacheFetchRequest) -> Result<CacheFetchReport, NodError> {
        fetch_locked(self.deps.clone(), &request, &self.fetch_locks).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_selection_orders_tiers_and_honors_quarantine_and_expiry() {
        let peer0 = nod_domain::identity::NodeKeypair::from_secret_bytes([1; 32]).node_id();
        let peer2 = nod_domain::identity::NodeKeypair::from_secret_bytes([2; 32]).node_id();
        let now = nod_domain::time::from_unix_secs(100);
        let candidates = vec![
            CachePeerCandidate {
                name: "cache".into(),
                node_id: peer2,
                endpoint: "ticket2".into(),
                tier: CacheTier::Tier2,
                expires_at: None,
                max_concurrent_requests: 4,
                max_bytes_per_sec: 0,
            },
            CachePeerCandidate {
                name: "edge".into(),
                node_id: peer0,
                endpoint: "ticket0".into(),
                tier: CacheTier::Tier0,
                expires_at: Some(nod_domain::time::from_unix_secs(200)),
                max_concurrent_requests: 4,
                max_bytes_per_sec: 0,
            },
            CachePeerCandidate {
                name: "stale".into(),
                node_id: nod_domain::identity::NodeKeypair::from_secret_bytes([3; 32]).node_id(),
                endpoint: "ticket3".into(),
                tier: CacheTier::Tier0,
                expires_at: Some(nod_domain::time::from_unix_secs(99)),
                max_concurrent_requests: 1,
                max_bytes_per_sec: 0,
            },
        ];
        let upstream = vec![
            HttpCacheConfig {
                base_url: "http://upstream-a".into(),
                timeout_secs: Some(5),
            },
            HttpCacheConfig {
                base_url: "http://upstream-b".into(),
                timeout_secs: Some(5),
            },
        ];
        let selected = select_fetch_sources(&candidates, &upstream, &BTreeMap::new(), now);
        let keys: Vec<String> = selected.iter().map(FetchSource::key).collect();
        assert_eq!(keys[0], format!("peer:{peer0}:tier0"));
        assert_eq!(keys[1], format!("peer:{peer2}:tier2"));
        assert_eq!(keys[2], "upstream:http://upstream-a");
        assert_eq!(keys[3], "upstream:http://upstream-b");
        let mut blacklist = BTreeMap::new();
        blacklist.insert(
            format!("peer:{peer0}:tier0"),
            nod_domain::time::from_unix_secs(150),
        );
        let selected = select_fetch_sources(&candidates, &upstream, &blacklist, now);
        assert_eq!(selected[0].key(), format!("peer:{peer2}:tier2"));
        assert_eq!(selected.len(), 3);
    }
}
