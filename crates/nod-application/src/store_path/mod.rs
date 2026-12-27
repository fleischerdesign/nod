//! Core store-path distribution application service (`StoreDistributionService`):
//! client-side delta closure pull and server-side core-scope serving through
//! domain ports (zero direct transport/Nix/staging implementation).

pub mod distribution;
pub mod fetch_plan;
pub mod locks;
pub mod plan;
pub mod pull;
pub mod serve;
pub mod verify;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use nod_domain::artifact::ArtifactHash;
use nod_domain::canonical::canonical_json;
use nod_domain::event::Event;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::OperationJournalPort;
use nod_domain::ports::store_path::{
    StorePathPorts, StorePathServiceLimits, StorePathSourceIdentityPort, StorePathStagingPort,
};
use nod_domain::store_path::manifest::validate_label;
use nod_domain::store_path::path::path_hash_key;
use nod_domain::store_path::{
    PublishedRoot, StoreCleanupLimits, StoreClosureEntry, StoreClosureRef, StorePathError,
    StorePathGcLease, StorePathManifest, StorePathMetadata, StorePathStageStats,
    StoreStagingLimits, StoreTrustPolicy,
};
use nod_domain::time::{now, to_unix_secs, Timestamp};

/// Per-peer serving grant (explicit `[peers.<name>].store_serve = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePeerGrant {
    /// Maximum concurrent requests/streams from this peer (0/1 minimum).
    pub max_concurrent_requests: u32,
    /// Per-peer bandwidth cap in bytes/sec (0 = unlimited).
    pub max_bytes_per_sec: u64,
}

impl Default for StorePeerGrant {
    fn default() -> Self {
        Self {
            max_concurrent_requests: 8,
            max_bytes_per_sec: 0,
        }
    }
}

/// Service configuration independent of `[cache]` and `[artifacts]`.
#[derive(Debug, Clone)]
pub struct StoreDistributionOptions {
    /// This node's identity (serving/signing subject).
    pub node_id: NodeId,
    /// Optional node signing key used for served pages/manifests.
    pub signing_key: Option<Arc<NodeKeypair>>,
    /// Optional local Iroh endpoint ticket returned in published refs.
    pub local_ticket: Option<String>,
    /// Pull trust policy.
    pub trust: StoreTrustPolicy,
    /// Path/manifest/transfer bounds.
    pub limits: StorePathServiceLimits,
    /// Whether core serving is enabled on this node.
    pub serve_enabled: bool,
    /// Static root paths published for serving at startup.
    pub serve_paths: Vec<String>,
    /// Maximum concurrent NAR exports/chunk streams.
    pub max_concurrent_exports: usize,
    /// Global per-second request cap (0 = unlimited).
    pub max_requests_per_sec: u32,
    /// Global bandwidth cap in bytes/sec (0 = unlimited).
    pub max_bandwidth_bytes_per_sec: u64,
    /// Bounded served manifest metadata cache entries.
    pub manifest_cache_entries: usize,
    /// Explicit per-peer serving grants (default deny).
    pub peer_grants: BTreeMap<NodeId, StorePeerGrant>,
    /// Staging quota/disk-reserve policy used by pull/serve preflight.
    pub staging: StoreStagingLimits,
    /// Cleanup TTLs.
    pub cleanup: StoreCleanupLimits,
}

impl StoreDistributionOptions {
    /// Default options for a client-only node (serving disabled, pulls denied
    /// until trust/grants are configured).
    pub fn new(node_id: NodeId) -> Self {
        Self {
            node_id,
            signing_key: None,
            local_ticket: None,
            trust: StoreTrustPolicy::default(),
            limits: StorePathServiceLimits::default(),
            serve_enabled: false,
            serve_paths: Vec::new(),
            max_concurrent_exports: 4,
            max_requests_per_sec: 0,
            max_bandwidth_bytes_per_sec: 0,
            manifest_cache_entries: 256,
            peer_grants: BTreeMap::new(),
            staging: StoreStagingLimits::default(),
            cleanup: StoreCleanupLimits::default(),
        }
    }

    /// Adds an explicit serving grant for `peer`.
    pub fn with_peer_grant(mut self, peer: NodeId, grant: StorePeerGrant) -> Self {
        self.peer_grants.insert(peer, grant);
        self
    }

    /// Binds the node signing key.
    pub fn with_signing_key(mut self, key: Arc<NodeKeypair>) -> Self {
        self.node_id = key.node_id();
        self.signing_key = Some(key);
        self
    }

    /// Enables serving with optional static root paths.
    pub fn with_serving(mut self, enabled: bool, serve_paths: Vec<String>) -> Self {
        self.serve_enabled = enabled;
        self.serve_paths = serve_paths;
        self
    }
}

const MAX_DENIED_EVENTS_PER_PEER_PER_SEC: u32 = 1;
const MAX_DENIED_EVENTS_GLOBAL_PER_SEC: u32 = 100;
const MAX_TRACKED_PEERS: usize = 1024;

#[derive(Debug, Clone, Default)]
struct GlobalRateState {
    second: Option<u64>,
    count: u32,
    denied_event_second: Option<u64>,
    denied_events: u32,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PeerServeState {
    active: u32,
    rate_second: Option<u64>,
    rate_count: u32,
    denied_event_second: Option<u64>,
    denied_event_count: u32,
    denied_suppressed: u64,
    requests_served: u64,
    bytes_served: u64,
    denied: u64,
    rate_limited: u64,
    busy: u64,
    failures: u64,
}

#[derive(Debug, Default)]
pub(crate) struct ManifestCache {
    entries: BTreeMap<ArtifactHash, StorePathManifest>,
    order: VecDeque<ArtifactHash>,
    max_entries: usize,
}

impl ManifestCache {
    /// Creates a bounded manifest metadata cache.
    pub(crate) fn new(max_entries: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            order: VecDeque::new(),
            max_entries: max_entries.max(1),
        }
    }

    pub(crate) fn get(&mut self, key: &ArtifactHash) -> Option<StorePathManifest> {
        let manifest = self.entries.get(key).cloned()?;
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
        }
        self.order.push_back(*key);
        Some(manifest)
    }

    pub(crate) fn insert(&mut self, key: ArtifactHash, manifest: StorePathManifest) {
        if !self.entries.contains_key(&key) {
            self.order.push_back(key);
        }
        self.entries.insert(key, manifest);
        while self.entries.len() > self.max_entries {
            let Some(victim) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&victim);
        }
    }

    pub(crate) fn invalidate(&mut self, key: &ArtifactHash) {
        self.entries.remove(key);
        if let Some(position) = self.order.iter().position(|item| item == key) {
            self.order.remove(position);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Guard enforcing per-peer/global request concurrency and rate limits; drops
/// release the active request slot.
pub(crate) struct ServeGuard {
    peer: NodeId,
    peers: Arc<StdMutex<BTreeMap<NodeId, PeerServeState>>>,
    bandwidth_limit: u64,
}

impl std::fmt::Debug for ServeGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeGuard")
            .field("peer", &self.peer)
            .field("bandwidth_limit", &self.bandwidth_limit)
            .finish()
    }
}

impl ServeGuard {
    pub(crate) fn bandwidth_limit(&self) -> u64 {
        self.bandwidth_limit
    }

    pub(crate) fn record_bytes(&self, bytes: u64) {
        let mut peers = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = peers.get_mut(&self.peer) {
            state.bytes_served = state.bytes_served.saturating_add(bytes);
        }
    }

    pub(crate) fn record_failure(&self) {
        let mut peers = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = peers.get_mut(&self.peer) {
            state.failures = state.failures.saturating_add(1);
        }
    }
}

impl Drop for ServeGuard {
    fn drop(&mut self) {
        let mut peers = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = peers.get_mut(&self.peer) {
            state.active = state.active.saturating_sub(1);
        }
    }
}

/// Expected closure membership derived once at publication/reload for a
/// published root. Manifest/chunk authorization and closure pages use this
/// sorted snapshot instead of re-querying the full local closure per request.
#[derive(Debug, Clone)]
pub(crate) struct PublishedMembership {
    pub(crate) root_entry: StoreClosureEntry,
    pub(crate) entries: Vec<StoreClosureEntry>,
}

impl PublishedMembership {
    fn entry_for_path(&self, path: &str) -> Option<&StoreClosureEntry> {
        self.entries
            .binary_search_by(|entry| entry.path.as_str().cmp(path))
            .ok()
            .map(|index| &self.entries[index])
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MembershipCandidate {
    pub(crate) published: PublishedRoot,
    pub(crate) root_entry: StoreClosureEntry,
    pub(crate) entry: StoreClosureEntry,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct PublishedState {
    pub(crate) roots: BTreeMap<String, PublishedRoot>,
    pub(crate) memberships: BTreeMap<String, PublishedMembership>,
    pub(crate) leases: BTreeMap<String, StorePathGcLease>,
}

/// Shared exported NAR temp file keyed by `(path, nar_hash, nar_size)`.
pub(crate) type ExportKey = (String, nod_domain::store_path::NixSha256, u64);

pub(crate) struct SharedExport {
    pub(crate) path: PathBuf,
    staging: Arc<dyn StorePathStagingPort>,
    active: Arc<StdMutex<BTreeMap<ExportKey, Weak<SharedExport>>>>,
    key: ExportKey,
    cleaned: AtomicBool,
}

impl SharedExport {
    pub(crate) fn new(
        path: PathBuf,
        staging: Arc<dyn StorePathStagingPort>,
        active: Arc<StdMutex<BTreeMap<ExportKey, Weak<SharedExport>>>>,
        key: ExportKey,
    ) -> Self {
        Self {
            path,
            staging,
            active,
            key,
            cleaned: AtomicBool::new(false),
        }
    }

    pub(crate) async fn cleanup(&self) {
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active.get(&self.key).is_some_and(|weak| {
                weak.strong_count() == 0 || weak.strong_count() == 1 || weak.upgrade().is_none()
            }) {
                active.remove(&self.key);
            }
        }
        let _ = self.staging.remove_temp_path(&self.path).await;
    }
}

impl std::fmt::Debug for SharedExport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedExport")
            .field("path", &self.path)
            .finish()
    }
}

impl Drop for SharedExport {
    fn drop(&mut self) {
        if self.cleaned.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if active
                .get(&self.key)
                .is_some_and(|weak| weak.strong_count() == 0 || weak.upgrade().is_none())
            {
                active.remove(&self.key);
            }
        }
        let staging = self.staging.clone();
        let path = self.path.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = staging.remove_temp_path(&path).await;
            });
        }
    }
}

/// Core store-path distribution service.
pub struct StoreDistributionService {
    pub(crate) ports: StorePathPorts,
    pub(crate) options: StoreDistributionOptions,
    journal: Option<Arc<dyn OperationJournalPort>>,
    journal_lock: tokio::sync::Mutex<()>,
    pub(crate) active_ops: StdMutex<BTreeSet<String>>,
    pub(crate) quarantine: StdMutex<BTreeMap<NodeId, (Timestamp, String)>>,
    pub(crate) published: StdMutex<PublishedState>,
    pub(crate) publication_lock: tokio::sync::Mutex<()>,
    pub(crate) export_active: Arc<StdMutex<BTreeMap<ExportKey, Weak<SharedExport>>>>,
    pub(crate) export_locks: StdMutex<BTreeMap<ExportKey, Arc<tokio::sync::Mutex<()>>>>,
    pub(crate) manifest_cache: StdMutex<ManifestCache>,
    pub(crate) serve_semaphore: Arc<tokio::sync::Semaphore>,
    pub(crate) peers: Arc<StdMutex<BTreeMap<NodeId, PeerServeState>>>,
    global_rate: Arc<StdMutex<GlobalRateState>>,
    pub(crate) request_seq: AtomicU64,
    events: Option<Arc<dyn EventSink>>,
    source_identity: Option<Arc<dyn StorePathSourceIdentityPort>>,
}

impl std::fmt::Debug for StoreDistributionService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoreDistributionService")
            .field("options", &self.options)
            .finish_non_exhaustive()
    }
}

impl StoreDistributionService {
    /// Builds the service over its ports and options.
    pub fn new(ports: StorePathPorts, options: StoreDistributionOptions) -> Self {
        let manifest_cache = ManifestCache::new(options.manifest_cache_entries);
        let exports = options.max_concurrent_exports.max(1);
        Self {
            ports,
            options,
            journal: None,
            journal_lock: tokio::sync::Mutex::new(()),
            active_ops: StdMutex::new(BTreeSet::new()),
            quarantine: StdMutex::new(BTreeMap::new()),
            published: StdMutex::new(PublishedState::default()),
            publication_lock: tokio::sync::Mutex::new(()),
            export_active: Arc::new(StdMutex::new(BTreeMap::new())),
            export_locks: StdMutex::new(BTreeMap::new()),
            manifest_cache: StdMutex::new(manifest_cache),
            serve_semaphore: Arc::new(tokio::sync::Semaphore::new(exports)),
            peers: Arc::new(StdMutex::new(BTreeMap::new())),
            global_rate: Arc::new(StdMutex::new(GlobalRateState::default())),
            request_seq: AtomicU64::new(0),
            events: None,
            source_identity: None,
        }
    }

    /// Binds an event sink for typed store-path distribution events.
    pub fn with_event_sink(mut self, sink: Arc<dyn EventSink>) -> Self {
        self.events = Some(sink);
        self
    }

    /// Binds the local identity revocation/rotation lifecycle check applied to
    /// store source nodes before requests.
    pub fn with_source_identity(mut self, check: Arc<dyn StorePathSourceIdentityPort>) -> Self {
        self.source_identity = Some(check);
        self
    }

    pub(crate) fn verify_source_identity(
        &self,
        source: NodeId,
        now: Timestamp,
    ) -> Result<(), StorePathError> {
        if let Some(check) = &self.source_identity {
            check.verify_source_identity(source, now)?;
        }
        Ok(())
    }

    pub(crate) fn emit_event(&self, event: Event) {
        if let Some(sink) = &self.events {
            sink.emit(event);
        }
    }

    /// Current active export-stream count (gauge).
    pub fn active_exports(&self) -> u32 {
        let total = self.options.max_concurrent_exports.max(1);
        let available = self.serve_semaphore.available_permits();
        u32::try_from(total.saturating_sub(available)).unwrap_or(u32::MAX)
    }

    /// Current persistent staging usage snapshot.
    pub async fn staging_stats(&self) -> Result<StorePathStageStats, StorePathError> {
        self.ports.staging.stats().await
    }

    /// Binds a persisted operation journal for pull idempotency/resume.
    pub fn with_journal(mut self, journal: Arc<dyn OperationJournalPort>) -> Self {
        self.journal = Some(journal);
        self
    }

    /// Binds a signing key after construction.
    pub fn set_signing_key(&mut self, key: Arc<NodeKeypair>) {
        self.options.node_id = key.node_id();
        self.options.signing_key = Some(key);
    }

    /// Access the service ports (tests/diagnostics).
    pub fn ports(&self) -> &StorePathPorts {
        &self.ports
    }

    /// Service options.
    pub fn options(&self) -> &StoreDistributionOptions {
        &self.options
    }

    pub(crate) fn next_request_id(&self, prefix: &str) -> String {
        let seq = self.request_seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{seq}", uuid::Uuid::new_v4())
    }

    pub(crate) fn signer(&self) -> Result<Arc<NodeKeypair>, StorePathError> {
        self.options.signing_key.clone().ok_or_else(|| {
            StorePathError::Unavailable("store serving signing key is not configured".into())
        })
    }

    /// Disk preflight against both the Nix store filesystem and the
    /// staging/state/temp filesystem, preserving configured `min_free_bytes`.
    pub(crate) async fn preflight_disk(
        &self,
        store_required: u64,
        staging_required: u64,
    ) -> Result<(), StorePathError> {
        let min_free = self.options.staging.min_free_bytes;
        let store_total = store_required.saturating_add(min_free);
        if store_total > 0 {
            let available = self.ports.nix.available_bytes().await?;
            if available < store_total {
                return Err(StorePathError::DiskSpace {
                    required: store_total,
                    available,
                });
            }
        }
        let staging_total = staging_required.saturating_add(min_free);
        if staging_total > 0 {
            let available = self.ports.staging.available_bytes().await?;
            if available < staging_total {
                return Err(StorePathError::DiskSpace {
                    required: staging_total,
                    available,
                });
            }
        }
        Ok(())
    }

    /// Enforces the staging hard/percent quota including current temp files
    /// and an optional additional allocation.
    pub(crate) async fn check_staging_quota(&self, additional: u64) -> Result<(), StorePathError> {
        let stats = self.ports.staging.stats().await?;
        if stats.effective_max_bytes == 0 {
            return Ok(());
        }
        let used = stats
            .used_bytes
            .saturating_add(stats.reserved_bytes)
            .saturating_add(additional);
        if used > stats.effective_max_bytes {
            return Err(StorePathError::StagingQuota(format!(
                "staging quota exceeded: {used} > {} bytes",
                stats.effective_max_bytes
            )));
        }
        Ok(())
    }

    /// Incremental check that the staging filesystem still preserves the
    /// configured minimum free reserve while metadata is written.
    pub(crate) async fn check_staging_reserve(&self) -> Result<(), StorePathError> {
        let min_free = self.options.staging.min_free_bytes;
        if min_free == 0 {
            return Ok(());
        }
        let available = self.ports.staging.available_bytes().await?;
        if available < min_free {
            return Err(StorePathError::DiskSpace {
                required: min_free,
                available,
            });
        }
        Ok(())
    }

    /// Startup/reload: cleans stale staging/temp/leases, reloads and verifies
    /// published roots, and publishes configured static serve paths.
    pub async fn initialize(&self) -> Result<(), StorePathError> {
        self.ports.staging.cleanup_temp().await?;
        self.ports.staging.cleanup_expired().await?;
        self.ports.gc_leases.cleanup_stale_leases().await?;
        self.reload_published_roots().await?;
        self.publish_static_serve_paths().await?;
        Ok(())
    }

    /// Periodic maintenance/reload: expires TTL state, reloads external
    /// publications from `published.json`, and ensures configured static serve
    /// paths remain registered.
    pub async fn maintenance(&self) -> Result<(), StorePathError> {
        self.ports.staging.cleanup_temp().await?;
        self.ports.staging.cleanup_expired().await?;
        self.ports.gc_leases.cleanup_stale_leases().await?;
        self.reload_published_roots().await?;
        self.publish_static_serve_paths().await?;
        Ok(())
    }

    async fn publish_static_serve_paths(&self) -> Result<(), StorePathError> {
        if !self.options.serve_enabled {
            return Ok(());
        }
        for path in self.options.serve_paths.clone() {
            let already = self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .roots
                .contains_key(&path);
            if !already {
                self.publish_closure(&path, "static", None).await?;
            }
        }
        Ok(())
    }

    /// Reloads and verifies `published.json`, dropping expired/stale entries,
    /// preserving active GC-root publication anchors and emitting change
    /// events for newly observed publications.
    pub async fn reload_published_roots(&self) -> Result<(), StorePathError> {
        let _publication = self.publication_lock.lock().await;
        let previous = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let mut previous_leases = previous.leases.clone();
        let now_ts = now();
        let loaded = self.ports.state.load_published_roots().await?;
        let mut state = PublishedState::default();
        let mut created_leases: Vec<StorePathGcLease> = Vec::new();
        let mut reloaded = Vec::new();
        let mut dropped_roots = Vec::new();
        for entry in loaded {
            let valid = entry.validate().is_ok() && !entry.is_expired(now_ts);
            if !valid {
                dropped_roots.push(entry.root.clone());
                continue;
            }
            if previous.roots.get(&entry.root) == Some(&entry)
                && previous.memberships.contains_key(&entry.root)
                && previous_leases.contains_key(&entry.root)
            {
                let root_key = entry.root.clone();
                let lease = previous_leases
                    .remove(&root_key)
                    .expect("checked previous lease");
                let membership = previous
                    .memberships
                    .get(&root_key)
                    .cloned()
                    .expect("checked previous membership");
                state.roots.insert(root_key.clone(), entry);
                state.memberships.insert(root_key.clone(), membership);
                state.leases.insert(root_key, lease);
                continue;
            }
            match self.local_closure_index(&entry.root).await {
                Ok(index)
                    if index.summary.digest == entry.closure_digest
                        && index.summary.path_count == entry.path_count
                        && index.summary.total_nar_bytes == entry.total_nar_bytes =>
                {
                    let root_key = entry.root.clone();
                    let lease = if let Some(lease) = previous_leases.remove(&root_key) {
                        lease
                    } else {
                        match self.ports.gc_leases.register_export_lease(&root_key).await {
                            Ok(lease) => {
                                created_leases.push(lease.clone());
                                lease
                            }
                            Err(error) => {
                                for lease in &created_leases {
                                    let _ = self.ports.gc_leases.release_lease(lease).await;
                                }
                                return Err(error);
                            }
                        }
                    };
                    reloaded.push((
                        path_hash_key(&entry.root).unwrap_or_default(),
                        entry.closure_digest,
                    ));
                    state.roots.insert(root_key.clone(), entry);
                    state.memberships.insert(
                        root_key.clone(),
                        PublishedMembership {
                            root_entry: index.root_entry,
                            entries: index.entries,
                        },
                    );
                    state.leases.insert(root_key, lease);
                }
                _ => dropped_roots.push(entry.root.clone()),
            }
        }
        // Reconcile only dropped entries under the state flock rather than
        // replacing the full registry, so concurrent publications from other
        // processes are never lost.
        for root in dropped_roots {
            self.ports.state.remove_published_root(&root).await?;
        }
        let obsolete_leases: Vec<StorePathGcLease> = previous_leases.into_values().collect();
        {
            let mut published = self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *published = state;
        }
        for lease in obsolete_leases {
            let _ = self.ports.gc_leases.release_lease(&lease).await;
        }
        for (root_hash, digest) in reloaded {
            self.emit_event(Event::StorePathPublicationChanged {
                root_hash,
                closure_digest: digest.to_hex(),
                published: true,
                reason: Some("reloaded".into()),
            });
        }
        Ok(())
    }

    /// Registers a verified closure root for serving and returns its pinned
    /// reference. `ttl_secs` `None` means no expiry.
    pub async fn publish_closure(
        &self,
        root: &str,
        owner: &str,
        ttl_secs: Option<u64>,
    ) -> Result<StoreClosureRef, StorePathError> {
        nod_domain::store_path::validate_nix_store_path(root)?;
        validate_label("published root owner", owner)?;
        let lock_timeout = std::time::Duration::from_secs(
            self.options.limits.transfer.request_timeout_secs.max(1),
        );
        let _root_lock = locks::lock_root(&*self.ports.locks, root, lock_timeout).await?;
        let index = self.local_closure_index(root).await?;
        let summary = index.summary.clone();
        let entry = PublishedRoot {
            root: root.to_string(),
            closure_digest: summary.digest,
            path_count: summary.path_count,
            total_nar_bytes: summary.total_nar_bytes,
            owner: owner.to_string(),
            expires_at: ttl_secs.map(|secs| {
                now() + chrono::Duration::seconds(i64::try_from(secs).unwrap_or(i64::MAX))
            }),
        };
        entry.validate()?;
        let _publication = self.publication_lock.lock().await;
        let existing_lease = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .leases
            .get(root)
            .cloned();
        let (lease, created) = match existing_lease {
            Some(lease) => (lease, false),
            None => (
                self.ports.gc_leases.register_export_lease(root).await?,
                true,
            ),
        };
        if let Err(error) = self.ports.state.put_published_root(&entry).await {
            if created {
                let _ = self.ports.gc_leases.release_lease(&lease).await;
            }
            return Err(error);
        }
        {
            let mut published = self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            published.roots.insert(root.to_string(), entry);
            published.memberships.insert(
                root.to_string(),
                PublishedMembership {
                    root_entry: index.root_entry,
                    entries: index.entries,
                },
            );
            published.leases.insert(root.to_string(), lease);
        }
        self.emit_event(Event::StorePathPublicationChanged {
            root_hash: path_hash_key(root).unwrap_or_default(),
            closure_digest: summary.digest.to_hex(),
            published: true,
            reason: Some("published".into()),
        });
        Ok(StoreClosureRef {
            root: root.to_string(),
            closure_digest: summary.digest,
            source_node_id: self.options.node_id,
            source_ticket: self.options.local_ticket.clone(),
        })
    }

    /// Removes a published root registration (idempotent).
    pub async fn unpublish_closure(&self, root: &str) -> Result<(), StorePathError> {
        nod_domain::store_path::validate_nix_store_path(root)?;
        let lock_timeout = std::time::Duration::from_secs(
            self.options.limits.transfer.request_timeout_secs.max(1),
        );
        let _root_lock = locks::lock_root(&*self.ports.locks, root, lock_timeout).await?;
        let _publication = self.publication_lock.lock().await;
        self.ports.state.remove_published_root(root).await?;
        let (digest, lease) = {
            let mut published = self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let digest = published
                .roots
                .remove(root)
                .map(|entry| entry.closure_digest);
            published.memberships.remove(root);
            let lease = published.leases.remove(root);
            (digest, lease)
        };
        if let Some(lease) = lease {
            let _ = self.ports.gc_leases.release_lease(&lease).await;
        }
        if let Some(digest) = digest {
            self.emit_event(Event::StorePathPublicationChanged {
                root_hash: path_hash_key(root).unwrap_or_default(),
                closure_digest: digest.to_hex(),
                published: false,
                reason: Some("unpublished".into()),
            });
        }
        Ok(())
    }

    /// Currently published roots snapshot.
    pub fn published_roots(&self) -> Vec<PublishedRoot> {
        let now_ts = now();
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .values()
            .filter(|entry| !entry.is_expired(now_ts))
            .cloned()
            .collect()
    }

    /// Whether a source node is currently quarantined.
    pub fn is_source_quarantined(&self, node: NodeId) -> bool {
        let now_ts = now();
        let mut quarantine = self
            .quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        quarantine.retain(|_, (until, _)| *until > now_ts);
        quarantine.contains_key(&node)
    }

    pub(crate) fn quarantine_source(&self, node: NodeId, error: &StorePathError) {
        let ttl = self.options.limits.transfer.quarantine_secs;
        if ttl == 0 {
            return;
        }
        let until = now() + chrono::Duration::seconds(i64::try_from(ttl).unwrap_or(i64::MAX));
        let reason = error.code().to_string();
        self.quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(node, (until, reason.clone()));
        self.emit_event(Event::StorePathSourceQuarantined {
            peer_node_id: node.to_hex(),
            reason,
        });
    }

    pub(crate) fn record_source_failure(&self, node: NodeId, error: &StorePathError) {
        self.emit_event(Event::StorePathFallback {
            reason: error.code().to_string(),
        });
        if crate::store_path::fetch_plan::should_quarantine(error) {
            self.quarantine_source(node, error);
        }
    }

    pub(crate) fn quarantine_snapshot(&self) -> BTreeMap<NodeId, (Timestamp, String)> {
        self.quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Enforces the global store-serving request rate cap before any peer
    /// authorization or denial accounting/events.
    fn reserve_global_request(&self, peer: NodeId, now_sec: u64) -> Result<(), StorePathError> {
        if self.options.max_requests_per_sec == 0 {
            return Ok(());
        }
        let mut global = self
            .global_rate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if global.second != Some(now_sec) {
            global.second = Some(now_sec);
            global.count = 0;
        }
        if global.count >= self.options.max_requests_per_sec {
            drop(global);
            let mut peers = self
                .peers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = peers.get_mut(&peer) {
                state.rate_limited = state.rate_limited.saturating_add(1);
            }
            return Err(StorePathError::RateLimited(
                "global store serving request rate cap reached".into(),
            ));
        }
        global.count = global.count.saturating_add(1);
        Ok(())
    }

    /// Authorizes a peer for core store serving and enforces global request
    /// rate, per-peer concurrency and denial-event budgets.
    pub(crate) fn authorize_peer(&self, peer: NodeId) -> Result<ServeGuard, StorePathError> {
        let now_sec = to_unix_secs(now());
        self.reserve_global_request(peer, now_sec)?;
        if !self.options.serve_enabled {
            self.record_denied(peer, "serving_disabled", now_sec);
            return Err(StorePathError::Denied(
                "store serving is disabled on this node".into(),
            ));
        }
        let Some(grant) = self.options.peer_grants.get(&peer).cloned() else {
            self.record_denied(peer, "peer_not_granted", now_sec);
            return Err(StorePathError::Denied(
                "peer is not granted store_serve".into(),
            ));
        };
        let mut peers = self
            .peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let state = peers.entry(peer).or_default();
        if state.rate_second != Some(now_sec) {
            state.rate_second = Some(now_sec);
            state.rate_count = 0;
        }
        let concurrency = grant.max_concurrent_requests.max(1);
        if state.active >= concurrency {
            state.busy = state.busy.saturating_add(1);
            return Err(StorePathError::Busy(
                "peer store serving concurrency cap reached".into(),
            ));
        }
        state.active = state.active.saturating_add(1);
        state.rate_count = state.rate_count.saturating_add(1);
        state.requests_served = state.requests_served.saturating_add(1);
        drop(peers);
        let bandwidth_limit = combine_bandwidth(
            self.options.max_bandwidth_bytes_per_sec,
            grant.max_bytes_per_sec,
        );
        Ok(ServeGuard {
            peer,
            peers: self.peers.clone(),
            bandwidth_limit,
        })
    }

    /// Records a denial counter and emits a bounded-rate `StorePathDenied`
    /// event (at most one per peer per second and a bounded global budget).
    fn record_denied(&self, peer: NodeId, reason: &str, now_sec: u64) {
        let mut emit = false;
        {
            let mut peers = self
                .peers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(state) = peers.get_mut(&peer) {
                state.denied = state.denied.saturating_add(1);
                if state.denied_event_second != Some(now_sec) {
                    state.denied_event_second = Some(now_sec);
                    state.denied_event_count = 0;
                }
                if state.denied_event_count >= MAX_DENIED_EVENTS_PER_PEER_PER_SEC {
                    state.denied_suppressed = state.denied_suppressed.saturating_add(1);
                } else {
                    state.denied_event_count = state.denied_event_count.saturating_add(1);
                    emit = true;
                }
            } else if peers.len() < MAX_TRACKED_PEERS {
                let state = peers.entry(peer).or_default();
                state.denied = 1;
                state.denied_event_second = Some(now_sec);
                state.denied_event_count = 1;
                emit = true;
            } else {
                // Do not grow the per-peer state map without bound; the global
                // denial event budget still caps emitted events.
                emit = true;
            }
        }
        if emit {
            let global_cap = if self.options.max_requests_per_sec > 0 {
                self.options
                    .max_requests_per_sec
                    .clamp(1, MAX_DENIED_EVENTS_GLOBAL_PER_SEC)
            } else {
                MAX_DENIED_EVENTS_GLOBAL_PER_SEC
            };
            let mut global = self
                .global_rate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if global.denied_event_second != Some(now_sec) {
                global.denied_event_second = Some(now_sec);
                global.denied_events = 0;
            }
            if global.denied_events >= global_cap {
                emit = false;
            } else {
                global.denied_events = global.denied_events.saturating_add(1);
            }
        }
        if emit {
            self.emit_event(Event::StorePathDenied {
                peer_node_id: peer.to_hex(),
                scope: "core".into(),
                reason: reason.to_string(),
            });
        }
    }

    pub(crate) fn try_acquire_export_permit(
        &self,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, StorePathError> {
        self.serve_semaphore
            .clone()
            .try_acquire_owned()
            .map_err(|_| StorePathError::Busy("store export concurrency limit reached".into()))
    }

    /// Removes expired publication entries from the local registry (and their
    /// GC-root anchors), with on-disk reconciliation by root id.
    pub(crate) async fn purge_expired_publications(&self) {
        let now_ts = now();
        let expired: Vec<(String, Option<StorePathGcLease>)> = {
            let _publication = self.publication_lock.lock().await;
            let mut published = self
                .published
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let roots: Vec<String> = published
                .roots
                .iter()
                .filter(|(_, entry)| entry.is_expired(now_ts))
                .map(|(root, _)| root.clone())
                .collect();
            roots
                .into_iter()
                .map(|root| {
                    published.roots.remove(&root);
                    published.memberships.remove(&root);
                    let lease = published.leases.remove(&root);
                    (root, lease)
                })
                .collect()
        };
        for (root, lease) in expired {
            let _ = self.ports.state.remove_published_root(&root).await;
            if let Some(lease) = lease {
                let _ = self.ports.gc_leases.release_lease(&lease).await;
            }
        }
    }

    pub(crate) async fn load_published_entry(
        &self,
        root: &str,
    ) -> Result<PublishedRoot, StorePathError> {
        let entry = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .roots
            .get(root)
            .cloned();
        let Some(entry) = entry else {
            return Err(StorePathError::Denied(
                "requested root is not published for serving".into(),
            ));
        };
        if entry.is_expired(now()) {
            let expired = {
                let _publication = self.publication_lock.lock().await;
                let mut published = self
                    .published
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if published
                    .roots
                    .get(root)
                    .is_some_and(|current| current.is_expired(now()))
                {
                    published.roots.remove(root);
                    published.memberships.remove(root);
                    Some(published.leases.remove(root))
                } else {
                    None
                }
            };
            let _ = self.ports.state.remove_published_root(root).await;
            if let Some(Some(lease)) = expired {
                let _ = self.ports.gc_leases.release_lease(&lease).await;
            }
            return Err(StorePathError::Denied(
                "requested root publication expired".into(),
            ));
        }
        Ok(entry)
    }

    /// Membership lookup for one published root/path (bounded index lookup).
    pub(crate) fn membership_entry(
        &self,
        root: &str,
        path: &str,
    ) -> Result<Option<(StoreClosureEntry, Option<StoreClosureEntry>)>, StorePathError> {
        let published = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(published_root) = published.roots.get(root) else {
            return Err(StorePathError::Denied(
                "requested root is not published for serving".into(),
            ));
        };
        if published_root.is_expired(now()) {
            return Err(StorePathError::Denied(
                "requested root publication expired".into(),
            ));
        }
        let Some(membership) = published.memberships.get(root) else {
            return Err(StorePathError::ClosureStale(
                "published root membership index is unavailable; republish or reload".into(),
            ));
        };
        Ok(Some((
            membership.root_entry.clone(),
            membership.entry_for_path(path).cloned(),
        )))
    }

    /// Bounded lookup of one closure page slice from the precomputed
    /// membership snapshot (no full closure rescan per request).
    pub(crate) fn membership_page(
        &self,
        root: &str,
        offset: u64,
        limit: usize,
    ) -> Result<(StoreClosureEntry, Vec<StoreClosureEntry>), StorePathError> {
        let published = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(published_root) = published.roots.get(root) else {
            return Err(StorePathError::Denied(
                "requested root is not published for serving".into(),
            ));
        };
        if published_root.is_expired(now()) {
            return Err(StorePathError::Denied(
                "requested root publication expired".into(),
            ));
        }
        let Some(membership) = published.memberships.get(root) else {
            return Err(StorePathError::ClosureStale(
                "published root membership index is unavailable; republish or reload".into(),
            ));
        };
        if membership.entries.len() as u64 != published_root.path_count {
            return Err(StorePathError::ClosureStale(
                "published root membership index is incomplete".into(),
            ));
        }
        let start = usize::try_from(offset).map_err(|_| {
            StorePathError::Closure(format!("closure page offset {offset} is out of range"))
        })?;
        if start >= membership.entries.len() {
            return Err(StorePathError::Closure(format!(
                "closure page offset {offset} is outside published closure"
            )));
        }
        let end = start.saturating_add(limit).min(membership.entries.len());
        Ok((
            membership.root_entry.clone(),
            membership.entries[start..end].to_vec(),
        ))
    }

    /// Finds published roots whose membership index contains `path`.
    pub(crate) fn membership_candidates(&self, path: &str) -> (Vec<MembershipCandidate>, bool) {
        let now_ts = now();
        let published = self
            .published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut candidates = Vec::new();
        let mut missing_membership = false;
        for (root, entry) in &published.roots {
            if entry.is_expired(now_ts) {
                continue;
            }
            let Some(membership) = published.memberships.get(root) else {
                missing_membership = true;
                continue;
            };
            if let Some(found) = membership.entry_for_path(path) {
                candidates.push(MembershipCandidate {
                    published: entry.clone(),
                    root_entry: membership.root_entry.clone(),
                    entry: found.clone(),
                });
            }
        }
        (candidates, missing_membership)
    }

    pub(crate) fn invalidate_membership(&self, root: &str) {
        self.published
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .memberships
            .remove(root);
    }

    /// Scans a local closure once, returning summary plus the membership index.
    pub(crate) async fn local_closure_index(
        &self,
        root: &str,
    ) -> Result<LocalClosureIndex, StorePathError> {
        // Check local presence before registering the export lease so a
        // missing/collected root reports store.not_found instead of a GC-root
        // add-root failure.
        let _ = self.ports.nix.query_path_metadata(root).await?;
        let lease = self.ports.gc_leases.register_export_lease(root).await?;
        let result = self.local_closure_index_leased(root).await;
        let _ = self.ports.gc_leases.release_lease(&lease).await;
        result
    }

    async fn local_closure_index_leased(
        &self,
        root: &str,
    ) -> Result<LocalClosureIndex, StorePathError> {
        let limits = &self.options.limits.paths;
        let mut stream = self.ports.nix.query_closure(root, limits).await?;
        let mut accumulator = nod_domain::store_path::ClosureDigestAccumulator::new(root, limits)?;
        let mut path_count = 0u64;
        let mut total_nar_bytes = 0u64;
        let mut root_entry: Option<StoreClosureEntry> = None;
        let mut entries: BTreeMap<String, StoreClosureEntry> = BTreeMap::new();
        let result: Result<(), StorePathError> = async {
            while let Some(batch) = stream.next_batch(256).await? {
                for entry in batch {
                    if entry.path == root {
                        root_entry = Some(entry.clone());
                    }
                    path_count = path_count.saturating_add(1);
                    if path_count > limits.max_closure_paths as u64 {
                        return Err(StorePathError::Limit(format!(
                            "closure exceeds {} paths",
                            limits.max_closure_paths
                        )));
                    }
                    total_nar_bytes =
                        total_nar_bytes.checked_add(entry.nar_size).ok_or_else(|| {
                            StorePathError::Limit("closure total NAR bytes overflow".into())
                        })?;
                    accumulator.push_entry(&entry)?;
                    entries.insert(entry.path.clone(), entry);
                }
            }
            Ok(())
        }
        .await;
        let _ = stream.close().await;
        result?;
        let Some(root_entry) = root_entry else {
            return Err(StorePathError::Closure(format!(
                "root `{root}` is missing from local closure"
            )));
        };
        let digest = accumulator.finish()?;
        Ok(LocalClosureIndex {
            summary: LocalClosureSummary {
                digest,
                path_count,
                total_nar_bytes,
            },
            root_entry,
            entries: entries.into_values().collect(),
        })
    }
}

/// Summary of a local Nix closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalClosureSummary {
    pub(crate) digest: ArtifactHash,
    pub(crate) path_count: u64,
    pub(crate) total_nar_bytes: u64,
}

/// One-shot local closure scan result carrying the derived membership index.
#[derive(Debug, Clone)]
pub(crate) struct LocalClosureIndex {
    pub(crate) summary: LocalClosureSummary,
    pub(crate) root_entry: StoreClosureEntry,
    pub(crate) entries: Vec<StoreClosureEntry>,
}

fn combine_bandwidth(global: u64, per_peer: u64) -> u64 {
    match (global, per_peer) {
        (0, 0) => 0,
        (0, value) | (value, 0) => value,
        (left, right) => left.min(right),
    }
}

/// Computes the bounded manifest-cache key for local path metadata.
pub(crate) fn metadata_cache_key(
    metadata: &StorePathMetadata,
) -> Result<ArtifactHash, StorePathError> {
    let bytes =
        canonical_json(metadata).map_err(|error| StorePathError::Invalid(error.to_string()))?;
    Ok(ArtifactHash::of_bytes(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_cache_is_bounded_and_stale_key_changes() {
        let mut cache = ManifestCache::new(2);
        let key1 = ArtifactHash::of_bytes(b"1");
        let key2 = ArtifactHash::of_bytes(b"2");
        let key3 = ArtifactHash::of_bytes(b"3");
        let manifest = |path: &str| StorePathManifest {
            version: 1,
            store_path: path.into(),
            nar_hash: nod_domain::store_path::NixSha256::of_bytes(b"nar"),
            nar_size: 1,
            chunking: "fastcdc-v1:64/128/512".into(),
            chunks: vec![nod_domain::store_path::NarChunk {
                content_hash: ArtifactHash::of_bytes(b"chunk"),
                offset: 0,
                raw_len: 1,
            }],
            references: Vec::new(),
            deriver: None,
            ca: None,
            sigs: Vec::new(),
            provenance: Default::default(),
            serving_node_id: NodeKeypair::from_secret_bytes([1; 32]).node_id(),
            signature: None,
            created_at: nod_domain::time::from_unix_secs(0),
        };
        let path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root";
        cache.insert(key1, manifest(path));
        cache.insert(key2, manifest(path));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key1).is_some());
        cache.insert(key3, manifest(path));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key2).is_none());
        cache.invalidate(&key3);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn bandwidth_combines_conservatively() {
        assert_eq!(combine_bandwidth(0, 0), 0);
        assert_eq!(combine_bandwidth(0, 10), 10);
        assert_eq!(combine_bandwidth(5, 0), 5);
        assert_eq!(combine_bandwidth(5, 10), 5);
    }
}
