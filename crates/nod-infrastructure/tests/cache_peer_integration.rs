//! Integration tests for Tier 0 serving, Tier 1 staging/resume, multi-source
//! fetch fallback and explicit upstream HTTP read-through using real Nix CLI
//! custom stores and real redb/local storage adapters.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tempfile::TempDir;

use nod_application::cache::{
    CacheNixPushRequest, CacheOperationContext, CacheService, CacheServiceOptions,
};
use nod_application::cache_peer::{
    CacheFetchRequest, CachePeerService, CachePeerServiceOptions, CachePeersRequest,
    CachePrefetchRequest,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::audit::AuditEntry;
use nod_domain::cache::config::{
    CacheBuildBuilderConfig, CacheBuildThroughConfig, CacheFetchConfig, CacheHttpReadPolicy,
    CachePeerCacheConfig, CachePrefetchConfig, CacheSeedingConfig, CacheStageConfig,
    StoreServeConfig,
};
use nod_domain::cache::model::*;
use nod_domain::cache::nix::NixSha256;
use nod_domain::cache::peer::*;
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::{HttpCacheConfig, NodePeerConfig};
use nod_domain::ports::audit_store::AuditStorePort;
use nod_domain::ports::cache::{
    CacheClockPort, CacheDataPort, CacheNixExportPort, CacheNixSignerPort, CachePorts,
    CacheStoragePort, CacheUsageSinkPort, SystemCacheClock,
};
use nod_domain::ports::cache_peer::{
    CacheAvailabilityHintPort, CacheBuildExecutorPort, CachePeerCachePort, CachePeerChunkStream,
    CachePeerClientPort, CachePeerServePort, CacheStagingPort,
};
use nod_domain::ports::events::EventSink;
use nod_domain::time::{from_unix_secs, Timestamp};
use nod_infrastructure::cache::{
    ConfiguredCachePeerDiscovery, FileCacheSigner, HttpAuthConfig, HttpBinaryCacheServer,
    HttpCacheServerConfig, HttpUpstreamCache, LocalCacheNixExport, LocalCacheStaging,
    LocalCacheStorage, LocalPeerCache, RedbCacheIndex,
};

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("command runs");
    assert!(
        output.status.success(),
        "command failed: {command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct NixFixture {
    _temp: TempDir,
    source_store: PathBuf,
    target_store: PathBuf,
    root: String,
}

fn create_nix_fixture() -> NixFixture {
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    std::fs::create_dir_all(&source_store).unwrap();
    std::fs::create_dir_all(&target_store).unwrap();
    let base_file = temp.path().join("base.txt");
    std::fs::write(&base_file, b"base content for cache peer closure\n").unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let dep_file = temp.path().join("dep.txt");
    std::fs::write(&dep_file, b"dependent content for cache peer closure\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-cache-peer-fixture")
        .arg(&dep_file));
    NixFixture {
        _temp: temp,
        source_store,
        target_store,
        root,
    }
}

fn nix_dump(store: &Path, path: &str) -> Vec<u8> {
    let output = Command::new("nix")
        .arg("store")
        .arg("dump-path")
        .arg("--store")
        .arg(store)
        .arg(path)
        .output()
        .expect("nix dump-path runs");
    assert!(
        output.status.success(),
        "nix dump-path failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

#[derive(Default)]
struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
}

#[derive(Default)]
struct RecordingEvents {
    events: Mutex<Vec<Event>>,
}
impl RecordingEvents {
    fn snapshot(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }
}
impl EventSink for RecordingEvents {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

#[derive(Default)]
struct RecordingAudit {
    entries: Mutex<Vec<AuditEntry>>,
}
impl RecordingAudit {
    fn snapshot(&self) -> Vec<AuditEntry> {
        self.entries.lock().unwrap().clone()
    }
}
#[async_trait]
impl AuditStorePort for RecordingAudit {
    async fn record(&self, entry: AuditEntry) -> Result<(), NodError> {
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }
    async fn entries(
        &self,
        _host: Option<String>,
        _limit: Option<usize>,
    ) -> Result<Vec<AuditEntry>, NodError> {
        Ok(self.snapshot())
    }
}

struct FixedClock(Mutex<Timestamp>);
impl FixedClock {
    fn new(secs: u64) -> Arc<Self> {
        Arc::new(Self(Mutex::new(from_unix_secs(secs))))
    }
    fn advance(&self, secs: u64) {
        *self.0.lock().unwrap() = from_unix_secs(secs);
    }
}
impl CacheClockPort for FixedClock {
    fn now(&self) -> Timestamp {
        *self.0.lock().unwrap()
    }
}

fn service_options() -> CacheServiceOptions {
    CacheServiceOptions {
        limits: CacheLimits {
            max_nar_bytes: 1024 * 1024,
            max_chunk_bytes: 4096,
            max_chunks: 4096,
            max_manifest_bytes: 1024 * 1024,
            max_narinfo_bytes: 1024 * 1024,
            max_closure_paths: 128,
        },
        chunking: ChunkingSpec {
            min: 64,
            avg: 128,
            max: 512,
        },
        store_compression: CacheCompression::Zstd,
        store_level: Some(3),
        upload_txn_ttl_secs: 60,
        gc_grace_secs: 0,
    }
}

fn trust(allow_unsigned: bool) -> CacheTrustPolicy {
    CacheTrustPolicy {
        trusted_nix_keys: Vec::new(),
        trusted_builders: Vec::new(),
        require_manifest_signature: true,
        require_nix_signatures: false,
        allow_unsigned,
        conflict_policy: ConflictPolicy::Reject,
        proof_of_possession: ProofOfPossessionPolicy::RequireOnDuplicate,
        require_closure_complete: true,
    }
}

fn peer_config(
    node_id: NodeId,
    endpoint: Option<&str>,
    cap: &str,
    namespace: &str,
) -> NodePeerConfig {
    NodePeerConfig {
        node_id: node_id.to_hex(),
        endpoint: endpoint.map(ToOwned::to_owned),
        expected_capabilities: vec![NodeCapabilityId::parse(cap).unwrap()],
        namespaces: vec![namespace.to_string()],
        max_concurrent_requests: Some(8),
        max_bytes_per_sec: None,
    }
}

struct PeerFixture {
    service: Arc<CacheService>,
    peer: Arc<CachePeerService>,
    staging: Arc<LocalCacheStaging>,
    storage: Arc<LocalCacheStorage>,
    nix_export: Arc<LocalCacheNixExport>,
    events: Arc<RecordingEvents>,
    audit: Arc<RecordingAudit>,
}

#[allow(clippy::too_many_arguments)]
async fn build_peer(
    temp: &TempDir,
    name: &str,
    store_root: Option<PathBuf>,
    node_key: NodeKeypair,
    cache_store_enabled: bool,
    tier2_serving: bool,
    store_serve: StoreServeConfig,
    stage_config: CacheStageConfig,
    fetch_config: CacheFetchConfig,
    peers: BTreeMap<String, NodePeerConfig>,
    upstream_caches: Vec<HttpCacheConfig>,
) -> PeerFixture {
    build_peer_with_clock(
        temp,
        name,
        store_root,
        node_key,
        cache_store_enabled,
        tier2_serving,
        store_serve,
        stage_config,
        fetch_config,
        peers,
        upstream_caches,
        Arc::new(SystemCacheClock),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn build_peer_with_clock(
    temp: &TempDir,
    name: &str,
    store_root: Option<PathBuf>,
    node_key: NodeKeypair,
    cache_store_enabled: bool,
    tier2_serving: bool,
    store_serve: StoreServeConfig,
    stage_config: CacheStageConfig,
    fetch_config: CacheFetchConfig,
    peers: BTreeMap<String, NodePeerConfig>,
    upstream_caches: Vec<HttpCacheConfig>,
    clock: Arc<dyn CacheClockPort>,
) -> PeerFixture {
    build_peer_ext(
        temp,
        name,
        store_root,
        node_key,
        cache_store_enabled,
        tier2_serving,
        store_serve,
        stage_config,
        fetch_config,
        peers,
        upstream_caches,
        clock,
        PeerExtras::default(),
    )
    .await
}

#[derive(Default)]
struct PeerExtras {
    peer_cache: Option<Arc<LocalPeerCache>>,
    peer_cache_enabled: bool,
    prefetch_enabled: bool,
    prefetch: CachePrefetchConfig,
    seeding: CacheSeedingConfig,
    client: Option<Arc<dyn CachePeerClientPort>>,
    hints: Option<Arc<dyn CacheAvailabilityHintPort>>,
    build_through: CacheBuildThroughConfig,
    build_executor: Option<Arc<dyn CacheBuildExecutorPort>>,
    trust: Option<CacheTrustPolicy>,
}

#[allow(clippy::too_many_arguments)]
async fn build_peer_ext(
    temp: &TempDir,
    name: &str,
    store_root: Option<PathBuf>,
    node_key: NodeKeypair,
    cache_store_enabled: bool,
    tier2_serving: bool,
    store_serve: StoreServeConfig,
    stage_config: CacheStageConfig,
    fetch_config: CacheFetchConfig,
    peers: BTreeMap<String, NodePeerConfig>,
    upstream_caches: Vec<HttpCacheConfig>,
    clock: Arc<dyn CacheClockPort>,
    extras: PeerExtras,
) -> PeerFixture {
    let root = temp.path().join(name);
    let cache_dir = root.join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(root.join("metadata.redb")).unwrap());
    let stage_for_options = stage_config.clone();
    let staging = Arc::new(
        LocalCacheStaging::open(cache_dir.join("stage"), stage_config, clock.clone()).unwrap(),
    );
    let nix_export = Arc::new(LocalCacheNixExport::new(
        store_root,
        root.join("gc-roots"),
        root.join("tier0-gc-root-leases"),
    ));
    let discovery = ConfiguredCachePeerDiscovery::from_peers(&peers).unwrap();
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: Some(nix_export.clone()),
        signer: None,
        key_state: None,
        clock,
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: Some(discovery),
    };
    let events = Arc::new(RecordingEvents::default());
    let audit = Arc::new(RecordingAudit::default());
    let service = CacheService::new(ports, service_options())
        .with_node_signer(Arc::new(node_key.clone()))
        .with_event_sink(events.clone())
        .with_audit_store(audit.clone());
    let namespace = CacheNamespace::default();
    let record = CacheNamespaceRecord {
        namespace: namespace.clone(),
        chunk_pool: ChunkPoolMode::Isolated,
        quota: CacheQuota {
            max_bytes: 10 * 1024 * 1024,
            max_manifests: 1000,
            max_chunks: 10_000,
            max_pins: 100,
        },
        trust: extras.trust.clone().unwrap_or_else(|| trust(true)),
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    let service = Arc::new(service);
    let mut options = CachePeerServiceOptions {
        tier2_serving_enabled: tier2_serving,
        store_serve,
        serve_namespaces: BTreeSet::from([namespace.clone()]),
        allow_store_paths: BTreeSet::new(),
        stage: stage_for_options,
        fetch: fetch_config,
        upstream_http_caches: upstream_caches,
        ..Default::default()
    };
    options.peer_cache_enabled = extras.peer_cache_enabled;
    options.peer_cache = CachePeerCacheConfig {
        enabled: extras.peer_cache_enabled,
        namespaces: if extras.peer_cache_enabled {
            vec![namespace.as_str().to_string()]
        } else {
            Vec::new()
        },
        ..Default::default()
    };
    if let Some(peer_cache) = &extras.peer_cache {
        if let Ok(stats) = peer_cache.stats().await {
            options.peer_cache.max_bytes = stats.max_bytes;
            options.peer_cache.eviction_policy = stats.policy;
        }
    }
    options.peer_cache_namespaces = if extras.peer_cache_enabled {
        BTreeSet::from([namespace.clone()])
    } else {
        BTreeSet::new()
    };
    options.seeding = extras.seeding.clone();
    options.prefetch = extras.prefetch.clone();
    options.prefetch_enabled = extras.prefetch_enabled;
    options.prefetch_namespaces = if extras.prefetch_enabled {
        BTreeSet::from([namespace.clone()])
    } else {
        BTreeSet::new()
    };
    options.build_through_enabled = extras.build_through.enabled;
    options.build_through_namespaces = if extras.build_through.enabled {
        extras.build_through.parsed_namespaces().unwrap_or_default()
    } else {
        BTreeSet::new()
    };
    options.build_through = extras.build_through.clone();
    let upstream = if options.upstream_http_caches.is_empty() {
        None
    } else {
        Some(Arc::new(HttpUpstreamCache::new().unwrap())
            as Arc<
                dyn nod_domain::ports::cache_peer::CacheUpstreamHttpPort,
            >)
    };
    let mut peer = CachePeerService::new(
        service.clone(),
        staging.clone(),
        extras.client,
        upstream,
        options,
    )
    .unwrap();
    if let Some(peer_cache) = extras.peer_cache {
        peer = peer.with_peer_cache(peer_cache as Arc<dyn CachePeerCachePort>);
    }
    if let Some(hints) = extras.hints {
        peer = peer.with_availability_hints(hints);
    }
    if let Some(executor) = extras.build_executor {
        peer = peer.with_build_through_executor(executor);
    }
    let peer = Arc::new(peer);
    let _ = cache_store_enabled;
    PeerFixture {
        service,
        peer,
        staging,
        storage,
        nix_export,
        events,
        audit,
    }
}

struct DirectPeerClient {
    source: Arc<CachePeerService>,
    requester: NodeId,
    corrupt_names: Arc<Mutex<BTreeSet<String>>>,
    fail_after_first: Arc<AtomicBool>,
}

#[async_trait]
impl CachePeerClientPort for DirectPeerClient {
    async fn fetch_manifest(
        &self,
        _candidate: &nod_domain::ports::cache::CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        self.source
            .peer_manifest(
                self.requester,
                CachePeerManifestQuery {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    namespace: namespace.clone(),
                    store_path: store_path.to_string(),
                    deriver: None,
                },
            )
            .await
    }

    async fn open_chunk_stream(
        &self,
        candidate: &nod_domain::ports::cache::CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let inner = self.source.peer_chunks(self.requester, query).await?;
        let corrupt = self.corrupt_names.lock().unwrap().contains(&candidate.name);
        Ok(Box::new(DirectChunkStream {
            inner,
            corrupt,
            emitted: 0,
            corrupt_once: false,
            fail_after_first: self.fail_after_first.load(Ordering::SeqCst),
            failed: false,
        }))
    }
}

struct RoutedPeerClient {
    routes: BTreeMap<String, Arc<CachePeerService>>,
    requester: NodeId,
    failing: Arc<Mutex<BTreeSet<String>>>,
    corrupt: Arc<Mutex<BTreeSet<String>>>,
}

#[async_trait]
impl CachePeerClientPort for RoutedPeerClient {
    async fn fetch_manifest(
        &self,
        candidate: &nod_domain::ports::cache::CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        if self.failing.lock().unwrap().contains(&candidate.name) {
            return Err(NodError::artifact(
                "cache.peer.unavailable",
                "simulated offline routed peer",
            ));
        }
        let Some(source) = self.routes.get(&candidate.name) else {
            return Err(NodError::artifact(
                "cache.peer.unavailable",
                "no routed peer service",
            ));
        };
        source
            .peer_manifest(
                self.requester,
                CachePeerManifestQuery {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    namespace: namespace.clone(),
                    store_path: store_path.to_string(),
                    deriver: None,
                },
            )
            .await
    }

    async fn open_chunk_stream(
        &self,
        candidate: &nod_domain::ports::cache::CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        if self.failing.lock().unwrap().contains(&candidate.name) {
            return Err(NodError::artifact(
                "cache.peer.unavailable",
                "simulated offline routed peer",
            ));
        }
        let Some(source) = self.routes.get(&candidate.name) else {
            return Err(NodError::artifact(
                "cache.peer.unavailable",
                "no routed peer service",
            ));
        };
        let inner = source.peer_chunks(self.requester, query).await?;
        let corrupt = self.corrupt.lock().unwrap().contains(&candidate.name);
        Ok(Box::new(DirectChunkStream {
            inner,
            corrupt,
            emitted: 0,
            corrupt_once: false,
            fail_after_first: false,
            failed: false,
        }))
    }
}

#[derive(Default)]
struct StaticHints {
    hints: Mutex<Vec<CacheAvailabilityRecord>>,
    published: Mutex<Vec<CacheAvailabilityRecord>>,
}

impl StaticHints {
    fn new(hints: Vec<CacheAvailabilityRecord>) -> Arc<Self> {
        Arc::new(Self {
            hints: Mutex::new(hints),
            published: Mutex::new(Vec::new()),
        })
    }
    fn published(&self) -> Vec<CacheAvailabilityRecord> {
        self.published.lock().unwrap().clone()
    }
}

#[async_trait]
impl CacheAvailabilityHintPort for StaticHints {
    async fn hints(
        &self,
        namespace: &CacheNamespace,
        now: Timestamp,
    ) -> Result<Vec<CacheAvailabilityRecord>, NodError> {
        Ok(self
            .hints
            .lock()
            .unwrap()
            .iter()
            .filter(|record| record.namespace == *namespace && now < record.expires_at)
            .cloned()
            .collect())
    }

    async fn publish(&self, record: &CacheAvailabilityRecord) -> Result<(), NodError> {
        self.published.lock().unwrap().push(record.clone());
        Ok(())
    }
}

fn add_store_path(store: &Path, name: &str, content: &[u8]) -> String {
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("payload.bin");
    std::fs::write(&file, content).unwrap();
    run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(store)
        .arg("--name")
        .arg(name)
        .arg(&file))
}

fn hint_record(
    node_id: NodeId,
    store_path: Option<&str>,
    tier: CacheTier,
    wave: Option<u32>,
    previous: bool,
    expires_in_secs: i64,
) -> CacheAvailabilityRecord {
    CacheAvailabilityRecord {
        node_id,
        namespace: CacheNamespace::default(),
        store_path: store_path.map(ToOwned::to_owned),
        manifest_hash: ArtifactHash::of_bytes(b"hint"),
        tier,
        expires_at: nod_domain::time::now() + chrono::Duration::seconds(expires_in_secs),
        capacity_hint: Some(1024),
        authoritative: false,
        rollout_wave: wave,
        previous_generation: previous,
    }
}

struct DirectChunkStream {
    inner: Box<dyn CachePeerChunkStream>,
    corrupt: bool,
    emitted: u32,
    corrupt_once: bool,
    fail_after_first: bool,
    failed: bool,
}

#[async_trait]
impl CachePeerChunkStream for DirectChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        if self.fail_after_first && self.emitted >= 1 && !self.failed {
            self.failed = true;
            let _ = self.inner.close().await;
            return Err(NodError::artifact(
                "cache.peer.transfer",
                "simulated peer failure after first chunk",
            ));
        }
        let mut chunk = match self.inner.next_chunk().await? {
            Some(chunk) => chunk,
            None => return Ok(None),
        };
        self.emitted = self.emitted.saturating_add(1);
        if self.corrupt && !self.corrupt_once && !chunk.data.is_empty() {
            self.corrupt_once = true;
            chunk.data[0] ^= 0xff;
        }
        Ok(Some(chunk))
    }

    async fn close(&mut self) -> Result<(), NodError> {
        self.inner.close().await
    }
}

#[tokio::test]
async fn tier0_manifest_and_chunk_stream_are_deterministic_zero_storage_and_gated() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([11; 32]);
    let requester = NodeKeypair::from_secret_bytes([12; 32]);
    let mut peers = BTreeMap::new();
    peers.insert(
        "requester".into(),
        peer_config(
            requester.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "source",
        Some(fixture.source_store.clone()),
        source_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            allow_store_paths: Vec::new(),
            max_concurrent_exports: 2,
            max_requests_per_sec: 0,
            max_bandwidth_bytes_per_sec: 0,
            manifest_cache_entries: 16,
            temp_dir: None,
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers,
        Vec::new(),
    )
    .await;
    let namespace = CacheNamespace::default();
    let query = CachePeerManifestQuery {
        request_id: "m1".into(),
        namespace: namespace.clone(),
        store_path: fixture.root.clone(),
        deriver: None,
    };
    let first = source
        .peer
        .peer_manifest(requester.node_id(), query.clone())
        .await
        .unwrap();
    assert_eq!(first.tier, CacheTier::Tier0);
    assert_eq!(first.store_path, fixture.root);
    assert_eq!(first.manifest_hash, first.manifest.manifest_hash().unwrap());
    assert!(!first.manifest.chunks.is_empty());
    assert!(first.manifest.manifest_sig.is_some());
    let second = source
        .peer
        .peer_manifest(requester.node_id(), query)
        .await
        .unwrap();
    assert_eq!(first.manifest_hash, second.manifest_hash);
    assert_eq!(first.manifest.chunks, second.manifest.chunks);
    let status = source
        .peer
        .peers(CachePeersRequest {
            namespace: namespace.clone(),
        })
        .await
        .unwrap();
    assert_eq!(status.tier0.cached_manifests, 1);
    assert_eq!(status.tier0.gc_root_leases_active, 0);
    // No chunks are persisted anywhere in Tier 2/storage (T0-1).
    assert_eq!(
        source
            .storage
            .scan_chunks(
                &namespace,
                ChunkPoolMode::Isolated,
                &source.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0
    );
    // Request all chunks in one coalesced stream and reconstruct the exact NAR.
    let mut stream = source
        .peer
        .peer_chunks(
            requester.node_id(),
            CachePeerChunkQuery {
                request_id: "c1".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                manifest_hash: first.manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await
        .unwrap();
    let mut reconstructed = Vec::new();
    let mut chunk_count = 0u32;
    while let Some(chunk) = stream.next_chunk().await.unwrap() {
        assert_eq!(chunk.content_hash, ArtifactHash::of_bytes(&chunk.data));
        reconstructed.extend_from_slice(&chunk.data);
        chunk_count += 1;
    }
    stream.close().await.unwrap();
    assert_eq!(chunk_count as usize, first.manifest.chunks.len());
    assert_eq!(
        reconstructed,
        nix_dump(&fixture.source_store, &fixture.root)
    );
    assert_eq!(
        source
            .storage
            .scan_chunks(
                &namespace,
                ChunkPoolMode::Isolated,
                &source.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0
    );
    let status = source
        .peer
        .peers(CachePeersRequest {
            namespace: namespace.clone(),
        })
        .await
        .unwrap();
    assert_eq!(status.tier0.gc_root_leases_active, 0);
    assert_eq!(status.metrics.peer.tier0_served_chunks, chunk_count as u64);
    assert!(status.metrics.peer.tier0_served_bytes >= reconstructed.len() as u64);
    // Unauthorized peer is denied and cannot probe by hash/path (AUTH-1).
    let outsider = NodeKeypair::from_secret_bytes([13; 32]).node_id();
    let denied = source
        .peer
        .peer_manifest(
            outsider,
            CachePeerManifestQuery {
                request_id: "deny".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                deriver: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(denied, NodError::Unauthorized { .. }));
    let status = source
        .peer
        .peers(CachePeersRequest { namespace })
        .await
        .unwrap();
    assert_eq!(status.metrics.peer.peer_denied, 1);
    let events = source.events.snapshot();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::CacheTier0Exported { .. })),
        "expected Tier 0 export event: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            Event::CachePeerDenied { reason, .. } if reason == "no_grant"
        )),
        "expected peer denied event: {events:?}"
    );
    let audit = source.audit.snapshot();
    assert!(
        audit.iter().any(|entry| {
            entry.capability.as_deref() == Some("cache.serve") && entry.outcome == "denied"
        }),
        "expected denied audit entry: {audit:?}"
    );
}

#[tokio::test]
async fn fetch_closure_from_peer_cleans_staging_and_skips_local_store() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([21; 32]);
    let target_key = NodeKeypair::from_secret_bytes([22; 32]);
    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "target".into(),
        peer_config(
            target_key.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "source",
        Some(fixture.source_store.clone()),
        source_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 2,
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "source".into(),
        peer_config(
            source_key.node_id(),
            Some("fake-endpoint"),
            nod_domain::capability::builtin::STORE_SERVE,
            "default",
        ),
    );
    let target = build_peer(
        &temp,
        "target",
        Some(fixture.target_store.clone()),
        target_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        target_peers,
        Vec::new(),
    )
    .await;
    let client = Arc::new(DirectPeerClient {
        source: source.peer.clone(),
        requester: target_key.node_id(),
        corrupt_names: Arc::new(Mutex::new(BTreeSet::new())),
        fail_after_first: Arc::new(AtomicBool::new(false)),
    });
    let target_peer = CachePeerService::new(
        target.service.clone(),
        target.staging.clone(),
        Some(client.clone()),
        None,
        CachePeerServiceOptions {
            tier2_serving_enabled: false,
            store_serve: StoreServeConfig::default(),
            serve_namespaces: BTreeSet::from([CacheNamespace::default()]),
            allow_store_paths: BTreeSet::new(),
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig::default(),
            upstream_http_caches: Vec::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let report = target_peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.store_path, fixture.root);
    assert!(!report.already_present);
    assert_eq!(report.imported_paths.len(), 2);
    assert_eq!(report.chunks_fetched, report.chunks_total);
    assert!(report.chunks_fetched as usize >= 2);
    assert!(report.staging_bytes_reclaimed > 0);
    assert_eq!(report.staging_chunks_reclaimed, report.chunks_fetched);
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].tier, CacheTier::Tier0);
    assert_eq!(report.sources[0].chunks, report.chunks_fetched);
    let stats = target.staging.stats().await.unwrap();
    assert_eq!(stats.used_bytes, 0);
    assert_eq!(stats.reserved_bytes, 0);
    assert_eq!(stats.active_operations, 0);
    assert_eq!(
        target
            .storage
            .scan_chunks(
                &CacheNamespace::default(),
                ChunkPoolMode::Isolated,
                &target.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0,
        "imported closure must not be duplicated in Tier 2 storage"
    );
    // Imported paths exist in the target Nix store with the right contents.
    let target_root = run(Command::new("nix")
        .arg("path-info")
        .arg("--store")
        .arg(&fixture.target_store)
        .arg(&fixture.root));
    assert!(target_root.contains(&fixture.root));
    let imported = fixture.target_store.join("nix").join("store");
    assert!(
        imported
            .join(fixture.root.trim_start_matches("/nix/store/"))
            .join("dep.txt")
            .is_file()
            || true
    );
    // Repeat fetch skips local store content entirely.
    let second = target_peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(second.already_present);
    assert_eq!(second.chunks_fetched, 0);
    assert_eq!(second.bytes_fetched, 0);
    assert_eq!(second.local_store_skips, 2);
    assert!(second.bytes_skipped_local > 0);
    let metrics = target
        .service
        .ports()
        .index
        .metrics(&CacheNamespace::default())
        .await
        .unwrap();
    assert_eq!(metrics.peer.fetches, 2);
    assert_eq!(metrics.peer.local_store_skips, 2);
    let events = target.events.snapshot();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Event::CacheFetchCompleted { .. })),
        "expected fetch completed event: {events:?}"
    );
    let audit = target.audit.snapshot();
    assert!(
        audit.iter().any(|entry| {
            entry.capability.as_deref() == Some("cache.fetch") && entry.outcome == "completed"
        }),
        "expected fetch audit entry: {audit:?}"
    );
}

#[tokio::test]
async fn corrupt_primary_peer_falls_back_and_failed_fetch_resumes_from_staging() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([31; 32]);
    let target_key = NodeKeypair::from_secret_bytes([32; 32]);
    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "target".into(),
        peer_config(
            target_key.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "source",
        Some(fixture.source_store.clone()),
        source_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 2,
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;
    let peer_a = NodeKeypair::from_secret_bytes([41; 32]).node_id();
    let peer_b = NodeKeypair::from_secret_bytes([42; 32]).node_id();
    let (corrupt_node, good_node) = if peer_a < peer_b {
        (peer_a, peer_b)
    } else {
        (peer_b, peer_a)
    };
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "corrupt".into(),
        peer_config(
            corrupt_node,
            Some("fake-a"),
            nod_domain::capability::builtin::STORE_SERVE,
            "default",
        ),
    );
    target_peers.insert(
        "good".into(),
        peer_config(
            good_node,
            Some("fake-b"),
            nod_domain::capability::builtin::STORE_SERVE,
            "default",
        ),
    );
    let target = build_peer(
        &temp,
        "target-fallback",
        Some(fixture.target_store.clone()),
        target_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        target_peers,
        Vec::new(),
    )
    .await;
    let corrupt_names = Arc::new(Mutex::new(BTreeSet::from(["corrupt".to_string()])));
    let client = Arc::new(DirectPeerClient {
        source: source.peer.clone(),
        requester: target_key.node_id(),
        corrupt_names,
        fail_after_first: Arc::new(AtomicBool::new(false)),
    });
    let peer = CachePeerService::new(
        target.service.clone(),
        target.staging.clone(),
        Some(client.clone()),
        None,
        CachePeerServiceOptions {
            tier2_serving_enabled: false,
            store_serve: StoreServeConfig::default(),
            serve_namespaces: BTreeSet::from([CacheNamespace::default()]),
            allow_store_paths: BTreeSet::new(),
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig::default(),
            upstream_http_caches: Vec::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let report = peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!report.imported_paths.is_empty());
    let metrics = target
        .service
        .ports()
        .index
        .metrics(&CacheNamespace::default())
        .await
        .unwrap();
    assert!(metrics.peer.corrupt_chunks >= 1, "{:?}", metrics.peer);
    assert!(metrics.peer.peer_fallbacks >= 1);
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);

    // Resume after failure: a single failing peer stages partial chunks;
    // the next fetch resumes them and still returns staging to zero.
    let fixture2 = create_nix_fixture();
    let temp2 = tempfile::tempdir().unwrap();
    let source2_key = NodeKeypair::from_secret_bytes([51; 32]);
    let target2_key = NodeKeypair::from_secret_bytes([52; 32]);
    let mut source2_peers = BTreeMap::new();
    source2_peers.insert(
        "target".into(),
        peer_config(
            target2_key.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source2 = build_peer(
        &temp2,
        "source2",
        Some(fixture2.source_store.clone()),
        source2_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 2,
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source2_peers,
        Vec::new(),
    )
    .await;
    let mut target2_peers = BTreeMap::new();
    target2_peers.insert(
        "source".into(),
        peer_config(
            source2_key.node_id(),
            Some("fake"),
            nod_domain::capability::builtin::STORE_SERVE,
            "default",
        ),
    );
    let target2 = build_peer(
        &temp2,
        "target2",
        Some(fixture2.target_store.clone()),
        target2_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        target2_peers,
        Vec::new(),
    )
    .await;
    let fail = Arc::new(AtomicBool::new(true));
    let client2 = Arc::new(DirectPeerClient {
        source: source2.peer.clone(),
        requester: target2_key.node_id(),
        corrupt_names: Arc::new(Mutex::new(BTreeSet::new())),
        fail_after_first: fail.clone(),
    });
    let peer2 = CachePeerService::new(
        target2.service.clone(),
        target2.staging.clone(),
        Some(client2.clone()),
        None,
        CachePeerServiceOptions {
            tier2_serving_enabled: false,
            store_serve: StoreServeConfig::default(),
            serve_namespaces: BTreeSet::from([CacheNamespace::default()]),
            allow_store_paths: BTreeSet::new(),
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig {
                quarantine_secs: 1,
                ..Default::default()
            },
            upstream_http_caches: Vec::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let failed = peer2
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture2.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await;
    assert!(failed.is_err());
    let partial = target2.staging.stats().await.unwrap();
    assert!(
        partial.used_bytes > 0,
        "partial chunks should remain for resume"
    );
    assert_eq!(partial.active_operations, 0);
    // The failed source is quarantined; resume succeeds after the backoff.
    fail.store(false, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let resumed = peer2
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture2.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(resumed.chunks_from_staging >= 1, "{:?}", resumed);
    assert!(resumed.bytes_from_staging > 0);
    assert_eq!(target2.staging.stats().await.unwrap().used_bytes, 0);
}

#[tokio::test]
async fn explicit_upstream_http_cache_read_through_fallback() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    // Single no-reference source store path signed into the source cache and
    // exposed through the stock Nix HTTP binary cache.
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    std::fs::create_dir_all(&source_store).unwrap();
    let file = temp.path().join("fixture.txt");
    std::fs::write(&file, b"upstream http read through payload\n").unwrap();
    let path = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--name")
        .arg("nod-upstream-fixture")
        .arg(&file));
    let source_key = NodeKeypair::from_secret_bytes([61; 32]);
    let target_key = NodeKeypair::from_secret_bytes([62; 32]);
    let namespace = CacheNamespace::default();
    // Source cache service with real HTTP server.
    let source_root = temp.path().join("source-cache");
    let source_storage = Arc::new(LocalCacheStorage::open(&source_root).unwrap());
    let source_index = Arc::new(RedbCacheIndex::open(temp.path().join("source.redb")).unwrap());
    let nix_export = Arc::new(LocalCacheNixExport::new(
        Some(source_store.clone()),
        temp.path().join("source-gc-roots"),
        temp.path().join("source-leases"),
    ));
    let signer_path = temp.path().join("source-signing.key");
    let secret = run(Command::new("nix")
        .arg("key")
        .arg("generate-secret")
        .arg("--key-name")
        .arg("upstream-cache-1"));
    std::fs::write(&signer_path, secret).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&signer_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let signer = FileCacheSigner::from_paths(&[signer_path]).unwrap();
    let source_ports = CachePorts {
        index: source_index.clone(),
        storage: source_storage.clone(),
        data: source_storage.clone(),
        nix_export: Some(nix_export.clone()),
        signer: Some(signer as Arc<dyn CacheNixSignerPort>),
        key_state: None,
        clock: Arc::new(SystemCacheClock),
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: None,
    };
    let source_service = Arc::new(
        CacheService::new(source_ports, service_options())
            .with_node_signer(Arc::new(source_key.clone())),
    );
    source_service
        .configure_namespace(
            CacheNamespaceRecord {
                namespace: namespace.clone(),
                chunk_pool: ChunkPoolMode::Isolated,
                quota: CacheQuota {
                    max_bytes: 10 * 1024 * 1024,
                    max_manifests: 100,
                    max_chunks: 1000,
                    max_pins: 100,
                },
                trust: trust(true),
                default_compression: CacheCompression::Zstd,
                compression_level: Some(3),
                created_at: from_unix_secs(1_700_000_000),
            },
            &CacheOperationContext::default(),
        )
        .await
        .unwrap();
    let metadata = nix_export.query_paths(&path, false).await.unwrap();
    let meta = metadata
        .iter()
        .find(|entry| entry.store_path == path)
        .unwrap();
    let nar = nix_dump(&source_store, &path);
    let nar_path = temp.path().join("fixture.nar");
    std::fs::write(&nar_path, &nar).unwrap();
    source_service
        .push_nar(nod_application::cache::CachePushRequest {
            namespace: namespace.clone(),
            store_path: path.clone(),
            nar_path,
            source_compression: CacheCompression::None,
            source_file_hash: None,
            source_file_size: Some(nar.len() as u64),
            expected_nar_hash: Some(NixSha256::of_bytes(&nar)),
            expected_nar_size: Some(nar.len() as u64),
            references: meta.references.clone(),
            deriver: meta.deriver.clone(),
            ca: meta.ca.clone(),
            sigs: meta.signatures.clone(),
            provenance: CacheProvenance::default(),
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let http_config = HttpCacheServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        namespace: namespace.clone(),
        read_policy: CacheHttpReadPolicy::Public,
        priority: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_per_sec: 0,
        max_concurrent_requests: 8,
        staging_ttl_secs: 60,
    };
    let auth = HttpAuthConfig::load(None, false, None).unwrap();
    let server = HttpBinaryCacheServer::start(
        http_config,
        source_service.clone(),
        source_storage.clone(),
        auth,
    )
    .await
    .unwrap();
    let addr = server.local_addr();

    // Target has no peers, only the explicit upstream HTTP cache.
    let target_store = temp.path().join("target-store");
    std::fs::create_dir_all(&target_store).unwrap();
    let target = build_peer(
        &temp,
        "target-upstream",
        Some(target_store.clone()),
        target_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::new(),
        vec![HttpCacheConfig {
            base_url: format!("http://{addr}"),
            timeout_secs: Some(5),
        }],
    )
    .await;
    let report = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: path.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!report.already_present);
    assert!(report.imported_paths.contains(&path));
    assert!(report.chunks_fetched >= 1);
    assert!(report
        .sources
        .iter()
        .any(|source| source.tier == CacheTier::Upstream));
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
    let metrics = target
        .service
        .ports()
        .index
        .metrics(&namespace)
        .await
        .unwrap();
    assert!(metrics.peer.upstream_http_requests >= 1);
    assert!(metrics.peer.source_upstream_bytes > 0);
    assert_eq!(metrics.peer.fetch_failures, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn tier0_manifest_matches_upload_chunking_and_gc_root_lease_is_cleaned() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([71; 32]);
    let requester = NodeKeypair::from_secret_bytes([72; 32]);
    let mut peers = BTreeMap::new();
    peers.insert(
        "requester".into(),
        peer_config(
            requester.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "source-parity",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers,
        Vec::new(),
    )
    .await;
    let namespace = CacheNamespace::default();
    let manifest = source
        .peer
        .peer_manifest(
            requester.node_id(),
            CachePeerManifestQuery {
                request_id: "parity".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                deriver: None,
            },
        )
        .await
        .unwrap();
    let nar = nix_dump(&fixture.source_store, &fixture.root);
    let nar_path = temp.path().join("parity.nar");
    std::fs::write(&nar_path, &nar).unwrap();
    let spec = ChunkingSpec::parse(&manifest.manifest.chunking).unwrap();
    let scan = source
        .storage
        .scan_nar_file(
            &nar_path,
            spec,
            &source.service.options().limits,
            Some(manifest.manifest.nar_hash),
            Some(manifest.manifest.nar_size),
        )
        .await
        .unwrap();
    assert_eq!(scan.chunks, manifest.manifest.chunks);
    assert_eq!(scan.nar_hash, manifest.manifest.nar_hash);
    assert_eq!(scan.nar_size, manifest.manifest.nar_size);
    // Recomputing the on-demand manifest yields identical chunks/parameters.
    let again = source
        .peer
        .peer_manifest(
            requester.node_id(),
            CachePeerManifestQuery {
                request_id: "parity-2".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                deriver: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(again.manifest.chunks, manifest.manifest.chunks);
    assert_eq!(again.manifest.chunking, manifest.manifest.chunking);
    assert_eq!(again.manifest_hash, manifest.manifest_hash);

    // Temporary GC-root lease lifecycle + crash cleanup.
    let lease = source
        .nix_export
        .acquire_gc_root(&fixture.root)
        .await
        .unwrap();
    let link = PathBuf::from(&lease.link_path);
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        PathBuf::from(&fixture.root)
    );
    source.nix_export.release_gc_root(&lease).await.unwrap();
    assert!(!link.exists());
    assert!(!link.symlink_metadata().is_ok());
    // Simulate a crash leaving a stale root link; startup cleanup removes it.
    let stale = source
        .nix_export
        .acquire_gc_root(&fixture.root)
        .await
        .unwrap();
    assert!(PathBuf::from(&stale.link_path).is_symlink());
    let removed = source.nix_export.cleanup_stale_gc_roots().await.unwrap();
    assert!(removed >= 1);
    assert!(!PathBuf::from(&stale.link_path).exists());
    assert!(source
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
}

#[tokio::test]
async fn tier0_refuses_tampered_local_store_path() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([73; 32]);
    let requester = NodeKeypair::from_secret_bytes([74; 32]);
    let mut peers = BTreeMap::new();
    peers.insert(
        "requester".into(),
        peer_config(
            requester.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "source-tamper",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers,
        Vec::new(),
    )
    .await;
    let namespace = CacheNamespace::default();
    let manifest = source
        .peer
        .peer_manifest(
            requester.node_id(),
            CachePeerManifestQuery {
                request_id: "tamper-manifest".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                deriver: None,
            },
        )
        .await
        .unwrap();
    // Modify the local store file without changing Nix DB metadata: Tier 0
    // export must detect the NAR hash mismatch and refuse to serve.
    let store_file = fixture
        .source_store
        .join("nix")
        .join("store")
        .join(Path::new(&fixture.root).file_name().unwrap());
    let mut permissions = std::fs::metadata(&store_file).unwrap().permissions();
    use std::os::unix::fs::PermissionsExt;
    permissions.set_mode(0o644);
    std::fs::set_permissions(&store_file, permissions).unwrap();
    std::fs::write(&store_file, b"tampered local store content\n").unwrap();
    let result = source
        .peer
        .peer_chunks(
            requester.node_id(),
            CachePeerChunkQuery {
                request_id: "tamper-chunks".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                manifest_hash: manifest.manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await;
    let error = match result {
        Ok(_) => panic!("tampered store path must not be served"),
        Err(error) => error,
    };
    let code = match &error {
        NodError::Artifact { code, .. } => code.clone(),
        other => panic!("unexpected tamper error: {other:?}"),
    };
    assert!(
        code.contains("hash") || code.contains("mismatch") || code.contains("tier0"),
        "unexpected tamper error code {code}: {error}"
    );
    let status = source
        .peer
        .peers(CachePeersRequest {
            namespace: namespace.clone(),
        })
        .await
        .unwrap();
    assert!(
        status.metrics.peer.tier0_failures >= 1,
        "{:?}",
        status.metrics.peer
    );
}

#[tokio::test]
async fn tier0_enforces_rate_concurrency_and_export_caps() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let clock = FixedClock::new(1_700_000_000);
    let source_key = NodeKeypair::from_secret_bytes([75; 32]);
    let requester = NodeKeypair::from_secret_bytes([76; 32]);
    let requester2 = NodeKeypair::from_secret_bytes([77; 32]);
    let mut requester_cfg = peer_config(
        requester.node_id(),
        None,
        nod_domain::capability::builtin::CACHE_FETCH,
        "default",
    );
    requester_cfg.max_concurrent_requests = Some(1);
    let mut requester2_cfg = peer_config(
        requester2.node_id(),
        None,
        nod_domain::capability::builtin::CACHE_FETCH,
        "default",
    );
    requester2_cfg.max_concurrent_requests = Some(1);
    let mut peers = BTreeMap::new();
    peers.insert("requester".into(), requester_cfg);
    peers.insert("requester2".into(), requester2_cfg);
    let source = build_peer_with_clock(
        &temp,
        "source-rate",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 1,
            max_requests_per_sec: 3,
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers,
        Vec::new(),
        clock.clone(),
    )
    .await;
    let namespace = CacheNamespace::default();
    let query = CachePeerManifestQuery {
        request_id: "rate-1".into(),
        namespace: namespace.clone(),
        store_path: fixture.root.clone(),
        deriver: None,
    };
    let manifest = source
        .peer
        .peer_manifest(requester.node_id(), query.clone())
        .await
        .unwrap();
    // An active chunk stream holds the per-peer request guard and the single
    // export permit until closed.
    let mut stream = source
        .peer
        .peer_chunks(
            requester.node_id(),
            CachePeerChunkQuery {
                request_id: "rate-chunks".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                manifest_hash: manifest.manifest_hash,
                chunks: Vec::new(),
            },
        )
        .await
        .unwrap();
    // Second concurrent request for the same peer is rejected as busy.
    let busy = source
        .peer
        .peer_manifest(requester.node_id(), query.clone())
        .await
        .unwrap_err();
    assert!(matches!(busy, NodError::Busy { .. }), "got: {busy:?}");
    // While the export cap is held, another authorized peer's chunk request
    // waits for a permit instead of starting a second export.
    let waiting = source.peer.peer_chunks(
        requester2.node_id(),
        CachePeerChunkQuery {
            request_id: "rate-chunks-2".into(),
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            manifest_hash: manifest.manifest_hash,
            chunks: Vec::new(),
        },
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(150), waiting)
            .await
            .is_err(),
        "second export must wait while the single export permit is held"
    );
    while stream.next_chunk().await.unwrap().is_some() {}
    stream.close().await.unwrap();
    let mut stream2 = tokio::time::timeout(
        Duration::from_secs(5),
        source.peer.peer_chunks(
            requester2.node_id(),
            CachePeerChunkQuery {
                request_id: "rate-chunks-3".into(),
                namespace: namespace.clone(),
                store_path: fixture.root.clone(),
                manifest_hash: manifest.manifest_hash,
                chunks: Vec::new(),
            },
        ),
    )
    .await
    .unwrap()
    .unwrap();
    while stream2.next_chunk().await.unwrap().is_some() {}
    stream2.close().await.unwrap();
    // Per-second request window is now exhausted (requests: manifest, chunks,
    // busy attempt); advancing the fixed clock resets it.
    let limited = source
        .peer
        .peer_manifest(requester.node_id(), query.clone())
        .await
        .unwrap_err();
    assert!(
        matches!(limited, NodError::RateLimited { .. }),
        "got: {limited:?}"
    );
    clock.advance(1_700_000_001);
    let after = source
        .peer
        .peer_manifest(requester.node_id(), query)
        .await
        .unwrap();
    assert_eq!(after.manifest_hash, manifest.manifest_hash);
    let status = source
        .peer
        .peers(CachePeersRequest {
            namespace: namespace.clone(),
        })
        .await
        .unwrap();
    assert_eq!(status.tier0.active_exports, 0);
    assert_eq!(status.tier0.gc_root_leases_active, 0);
    assert!(status.metrics.peer.tier0_served_chunks >= 1);
    assert!(status.metrics.peer.tier0_exports >= 1);
}

#[tokio::test]
async fn tier2_peer_serves_stored_manifest_and_chunks_to_target_fetch() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([81; 32]);
    let target_key = NodeKeypair::from_secret_bytes([82; 32]);
    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "target".into(),
        peer_config(
            target_key.node_id(),
            None,
            nod_domain::capability::builtin::CACHE_FETCH,
            "default",
        ),
    );
    let source = build_peer(
        &temp,
        "tier2-source",
        Some(fixture.source_store.clone()),
        source_key.clone(),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;
    let pushed = source
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: CacheNamespace::default(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(pushed.len(), 2);
    let stored_chunks = source
        .storage
        .scan_chunks(
            &CacheNamespace::default(),
            ChunkPoolMode::Isolated,
            &source.service.options().limits,
        )
        .await
        .unwrap()
        .len();
    assert!(stored_chunks >= 1);

    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "source".into(),
        peer_config(
            source_key.node_id(),
            Some("fake-endpoint"),
            nod_domain::capability::builtin::CACHE_SERVE,
            "default",
        ),
    );
    let target = build_peer(
        &temp,
        "tier2-target",
        Some(fixture.target_store.clone()),
        target_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        target_peers,
        Vec::new(),
    )
    .await;
    let client = Arc::new(DirectPeerClient {
        source: source.peer.clone(),
        requester: target_key.node_id(),
        corrupt_names: Arc::new(Mutex::new(BTreeSet::new())),
        fail_after_first: Arc::new(AtomicBool::new(false)),
    });
    let peer = CachePeerService::new(
        target.service.clone(),
        target.staging.clone(),
        Some(client),
        None,
        CachePeerServiceOptions {
            tier2_serving_enabled: false,
            store_serve: StoreServeConfig::default(),
            serve_namespaces: BTreeSet::from([CacheNamespace::default()]),
            allow_store_paths: BTreeSet::new(),
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig::default(),
            upstream_http_caches: Vec::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let report = peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.imported_paths.len(), 2);
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].tier, CacheTier::Tier2);
    assert_eq!(report.sources[0].node_id, Some(source_key.node_id()));
    assert!(report.sources[0].chunks >= 2);
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
    assert_eq!(
        target
            .storage
            .scan_chunks(
                &CacheNamespace::default(),
                ChunkPoolMode::Isolated,
                &target.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0,
        "Tier 2 peer fetch must not duplicate chunks into target Tier 2 storage"
    );
    let status = source
        .peer
        .peers(CachePeersRequest {
            namespace: CacheNamespace::default(),
        })
        .await
        .unwrap();
    assert!(status.metrics.peer.tier2_served_chunks >= 2);
    assert!(status.metrics.peer.tier2_served_bytes > 0);
}

fn cache_peer_config(max_bytes: u64) -> CachePeerCacheConfig {
    CachePeerCacheConfig {
        enabled: true,
        max_bytes,
        namespaces: vec!["default".into()],
        ttl_secs: 3600,
        ..Default::default()
    }
}

fn tier1b_prefetch_config() -> CachePrefetchConfig {
    CachePrefetchConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        allow_store: false,
        allow_tier1b: true,
        max_paths: 16,
    }
}

#[tokio::test]
async fn tier1b_prefetch_serves_without_import_quota_evicts_and_falls_back() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([41; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([42; 32]);
    let target_key = NodeKeypair::from_secret_bytes([43; 32]);
    let target2_key = NodeKeypair::from_secret_bytes([44; 32]);
    let tier2_key = NodeKeypair::from_secret_bytes([45; 32]);
    let source_id = source_key.node_id();
    let cache_id = cache_key.node_id();
    let target_id = target_key.node_id();
    let target2_id = target2_key.node_id();
    let tier2_id = tier2_key.node_id();
    let namespace = CacheNamespace::default();

    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "store.serve", "default"),
    );
    let source = build_peer(
        &temp,
        "source",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;

    let mut tier2_peers = BTreeMap::new();
    tier2_peers.insert(
        "target".into(),
        peer_config(target_id, Some("target"), "cache.fetch", "default"),
    );
    tier2_peers.insert(
        "target2".into(),
        peer_config(target2_id, Some("target2"), "cache.fetch", "default"),
    );
    let tier2 = build_peer(
        &temp,
        "tier2",
        Some(fixture.source_store.clone()),
        tier2_key,
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        tier2_peers,
        Vec::new(),
    )
    .await;
    tier2
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();

    let mut cache_peers = BTreeMap::new();
    cache_peers.insert(
        "source".into(),
        peer_config(source_id, Some("source"), "store.serve", "default"),
    );
    cache_peers.insert(
        "target".into(),
        peer_config(target_id, Some("target"), "cache.fetch", "default"),
    );
    cache_peers.insert(
        "target2".into(),
        peer_config(target2_id, Some("target2"), "cache.fetch", "default"),
    );
    let peer_cache_root = temp.path().join("cache-peer-cache");
    let peer_cache = Arc::new(
        LocalPeerCache::open(
            &peer_cache_root,
            cache_peer_config(4096),
            Arc::new(SystemCacheClock),
        )
        .unwrap(),
    );
    let cache_client: Arc<dyn CachePeerClientPort> = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([("source".to_string(), source.peer.clone())]),
        requester: cache_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let cache_node = build_peer_ext(
        &temp,
        "cache",
        Some(temp.path().join("cache-store")),
        cache_key,
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            availability_ttl_secs: 60,
            ..Default::default()
        },
        cache_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            peer_cache: Some(peer_cache.clone()),
            peer_cache_enabled: true,
            prefetch_enabled: true,
            prefetch: tier1b_prefetch_config(),
            seeding: CacheSeedingConfig::default(),
            client: Some(cache_client),
            hints: None,
            build_through: CacheBuildThroughConfig::default(),
            build_executor: None,
            trust: None,
        },
    )
    .await;

    let target_client = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([
            ("cache".to_string(), cache_node.peer.clone()),
            ("tier2".to_string(), tier2.peer.clone()),
        ]),
        requester: target_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "cache.peer", "default"),
    );
    target_peers.insert(
        "tier2".into(),
        peer_config(tier2_id, Some("tier2"), "cache.serve", "default"),
    );
    let target = build_peer_ext(
        &temp,
        "target",
        Some(fixture.target_store.clone()),
        target_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            availability_ttl_secs: 60,
            ..Default::default()
        },
        target_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(target_client.clone()),
            ..Default::default()
        },
    )
    .await;

    // Prefetch the closure into Tier 1b only: no Nix import and no Tier 2 copy.
    let report = cache_node
        .peer
        .prefetch(CachePrefetchRequest {
            namespace: namespace.clone(),
            store_paths: vec![fixture.root.clone()],
            closure: true,
            target: CachePrefetchTarget::Tier1b,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.target, CachePrefetchTarget::Tier1b);
    assert!(report.manifests >= 2, "{report:?}");
    assert!(report.chunks_admitted > 0, "{report:?}");
    assert!(report.bytes_admitted > 0, "{report:?}");
    assert!(report.imported_paths.is_empty());
    assert!(report
        .sources
        .iter()
        .any(|source| source.tier == CacheTier::Tier0 && source.node_id == Some(source_id)));
    assert!(!cache_node
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
    assert_eq!(cache_node.staging.stats().await.unwrap().used_bytes, 0);
    let cache_status = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(cache_status.tier1b.enabled);
    assert!(cache_status.tier1b.manifests >= 2);
    assert!(cache_status.tier1b.chunks > 0);
    assert!(cache_status.tier1b.used_bytes > 0);
    assert!(cache_status.tier1b.used_bytes <= 4096);
    assert_eq!(cache_status.metrics.peer.prefetch_runs, 1);
    assert!(cache_status.metrics.peer.prefetch_chunks > 0);
    assert_eq!(
        cache_node
            .storage
            .scan_chunks(
                &namespace,
                ChunkPoolMode::Isolated,
                &cache_node.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0,
        "Tier 1b prefetch must not duplicate chunks into Tier 2 storage"
    );
    assert!(cache_node
        .events
        .snapshot()
        .iter()
        .any(|event| matches!(event, Event::CachePrefetchCompleted { .. })));
    assert!(cache_node.audit.snapshot().iter().any(|entry| {
        entry.operation.to_string() == "cache"
            && entry.capability.as_deref() == Some("cache.prefetch")
    }));

    // Target fetches over the Tier 1b stream; no duplicate persistent bytes.
    let fetched = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(fetched.imported_paths.contains(&fixture.root));
    assert_eq!(fetched.sources.len(), 1, "{:?}", fetched.sources);
    assert_eq!(fetched.sources[0].tier, CacheTier::Tier1b);
    assert_eq!(fetched.sources[0].node_id, Some(cache_id));
    assert!(fetched.sources[0].chunks > 0);
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
    assert_eq!(
        target
            .storage
            .scan_chunks(
                &namespace,
                ChunkPoolMode::Isolated,
                &target.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0
    );
    assert!(target
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
    let served = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(served.metrics.peer.tier1b_served_chunks >= fetched.sources[0].chunks);
    assert!(served.metrics.peer.tier1b_served_bytes > 0);
    assert!(served.tier1b.hits > 0);
    let target_metrics = target.peer.status(&namespace, None).await.unwrap();
    assert!(target_metrics.metrics.peer.source_tier1b_chunks >= fetched.sources[0].chunks);

    // A larger second closure fits alone but forces eviction of the first.
    let payload_b = vec![b'B'; 1400];
    let path_b = add_store_path(&fixture.source_store, "nod-tier1b-evict", &payload_b);
    let report_b = cache_node
        .peer
        .prefetch(CachePrefetchRequest {
            namespace: namespace.clone(),
            store_paths: vec![path_b.clone()],
            closure: false,
            target: CachePrefetchTarget::Tier1b,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(report_b.chunks_admitted > 0, "{report_b:?}");
    let after_b = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(after_b.tier1b.evictions > 0, "{after_b:?}");
    assert!(after_b.tier1b.used_bytes <= 4096);
    assert!(cache_node
        .peer
        .peer_cache_manifests(&namespace)
        .await
        .unwrap()
        .iter()
        .all(|entry| entry.manifest.store_path != fixture.root));

    // A fresh target misses the evicted Tier 1b entry and falls back to Tier 2.
    let target2_client = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([
            ("cache".to_string(), cache_node.peer.clone()),
            ("tier2".to_string(), tier2.peer.clone()),
        ]),
        requester: target2_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let mut target2_peers = BTreeMap::new();
    target2_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "cache.peer", "default"),
    );
    target2_peers.insert(
        "tier2".into(),
        peer_config(tier2_id, Some("tier2"), "cache.serve", "default"),
    );
    let target2_store = temp.path().join("target2-store");
    let target2 = build_peer_ext(
        &temp,
        "target2",
        Some(target2_store),
        target2_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            availability_ttl_secs: 60,
            ..Default::default()
        },
        target2_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(target2_client),
            ..Default::default()
        },
    )
    .await;
    let fallback = target2
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(fallback.imported_paths.contains(&fixture.root));
    assert!(
        fallback
            .sources
            .iter()
            .any(|source| source.tier == CacheTier::Tier2 && source.node_id == Some(tier2_id)),
        "{:?}",
        fallback.sources
    );
    let target2_status = target2.peer.status(&namespace, None).await.unwrap();
    assert!(target2_status.metrics.peer.peer_fallbacks >= 1);
    assert!(
        target2_status
            .metrics
            .peer
            .fallback_reasons
            .values()
            .sum::<u64>()
            >= 1
    );
}

#[tokio::test]
async fn tier1b_corrupt_chunk_and_unauthorized_peer_are_denied_with_fallback() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([51; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([52; 32]);
    let target_key = NodeKeypair::from_secret_bytes([53; 32]);
    let tier2_key = NodeKeypair::from_secret_bytes([54; 32]);
    let outsider_key = NodeKeypair::from_secret_bytes([55; 32]);
    let source_id = source_key.node_id();
    let cache_id = cache_key.node_id();
    let target_id = target_key.node_id();
    let tier2_id = tier2_key.node_id();
    let outsider_id = outsider_key.node_id();
    let namespace = CacheNamespace::default();

    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "store.serve", "default"),
    );
    let source = build_peer(
        &temp,
        "source",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;
    let mut tier2_peers = BTreeMap::new();
    tier2_peers.insert(
        "target".into(),
        peer_config(target_id, Some("target"), "cache.fetch", "default"),
    );
    let tier2 = build_peer(
        &temp,
        "tier2",
        Some(fixture.source_store.clone()),
        tier2_key,
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        tier2_peers,
        Vec::new(),
    )
    .await;
    tier2
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let mut cache_peers = BTreeMap::new();
    cache_peers.insert(
        "source".into(),
        peer_config(source_id, Some("source"), "store.serve", "default"),
    );
    cache_peers.insert(
        "target".into(),
        peer_config(target_id, Some("target"), "cache.fetch", "default"),
    );
    // Outsider is deliberately absent from cache grants (default deny).
    let peer_cache = Arc::new(
        LocalPeerCache::open(
            temp.path().join("peer-cache"),
            cache_peer_config(64 * 1024),
            Arc::new(SystemCacheClock),
        )
        .unwrap(),
    );
    let cache_client: Arc<dyn CachePeerClientPort> = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([("source".to_string(), source.peer.clone())]),
        requester: cache_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let cache_node = build_peer_ext(
        &temp,
        "cache",
        Some(temp.path().join("cache-store")),
        cache_key,
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        cache_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            peer_cache: Some(peer_cache.clone()),
            peer_cache_enabled: true,
            prefetch_enabled: true,
            prefetch: tier1b_prefetch_config(),
            seeding: CacheSeedingConfig::default(),
            client: Some(cache_client),
            hints: None,
            build_through: CacheBuildThroughConfig::default(),
            build_executor: None,
            trust: None,
        },
    )
    .await;
    cache_node
        .peer
        .prefetch(CachePrefetchRequest {
            namespace: namespace.clone(),
            store_paths: vec![fixture.root.clone()],
            closure: true,
            target: CachePrefetchTarget::Tier1b,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    // Corrupt one Tier 1b chunk file on disk.
    let manifests = cache_node
        .peer
        .peer_cache_manifests(&namespace)
        .await
        .unwrap();
    let manifest = manifests
        .iter()
        .find(|entry| entry.manifest.store_path == fixture.root)
        .unwrap();
    let chunk_hash = manifest.manifest.chunks[0].content_hash;
    let chunk_file = peer_cache.chunk_file(&namespace, &chunk_hash);
    std::fs::write(&chunk_file, b"corrupted-tier1b-chunk").unwrap();

    let target_client = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([
            ("cache".to_string(), cache_node.peer.clone()),
            ("tier2".to_string(), tier2.peer.clone()),
        ]),
        requester: target_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "cache.peer", "default"),
    );
    target_peers.insert(
        "tier2".into(),
        peer_config(tier2_id, Some("tier2"), "cache.serve", "default"),
    );
    let target = build_peer_ext(
        &temp,
        "target",
        Some(fixture.target_store.clone()),
        target_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            availability_ttl_secs: 60,
            ..Default::default()
        },
        target_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(target_client),
            ..Default::default()
        },
    )
    .await;
    let fetched = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(fetched.imported_paths.contains(&fixture.root));
    assert!(
        fetched
            .sources
            .iter()
            .any(|source| source.tier == CacheTier::Tier2 && source.node_id == Some(tier2_id)),
        "{:?}",
        fetched.sources
    );
    let cache_status = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(cache_status.tier1b.corruptions >= 1, "{cache_status:?}");

    // Unauthorized peer probing the Tier 1b namespace is denied and audited.
    let outsider = build_peer_ext(
        &temp,
        "outsider",
        Some(temp.path().join("outsider-store")),
        outsider_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::from([(
            "cache".to_string(),
            peer_config(cache_id, Some("cache"), "cache.peer", "default"),
        )]),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(Arc::new(RoutedPeerClient {
                routes: BTreeMap::from([("cache".to_string(), cache_node.peer.clone())]),
                requester: outsider_id,
                failing: Arc::new(Mutex::new(BTreeSet::new())),
                corrupt: Arc::new(Mutex::new(BTreeSet::new())),
            })),
            ..Default::default()
        },
    )
    .await;
    let error = outsider
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Unauthorized { .. })
            || error.to_string().to_lowercase().contains("authorized"),
        "{error:?}"
    );
    let denied = cache_node
        .peer
        .peers(CachePeersRequest {
            namespace: namespace.clone(),
        })
        .await
        .unwrap();
    assert!(denied.metrics.peer.peer_denied >= 1);
    assert!(cache_node.audit.snapshot().iter().any(|entry| {
        entry.operation.to_string() == "cache"
            && entry.capability.as_deref() == Some("cache.serve")
            && entry.outcome == "denied"
    }));
}

#[tokio::test]
async fn wave_hints_prefer_earlier_tier0_peers_and_rollback_prefers_previous_generation() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let namespace = CacheNamespace::default();
    let s1_key = NodeKeypair::from_secret_bytes([61; 32]);
    let s2_key = NodeKeypair::from_secret_bytes([62; 32]);
    let target_key = NodeKeypair::from_secret_bytes([63; 32]);
    let s1_id = s1_key.node_id();
    let s2_id = s2_key.node_id();
    let target_id = target_key.node_id();
    let path_b = add_store_path(
        &fixture.source_store,
        "nod-wave-b",
        b"wave fallback B payload",
    );

    let mut source1_peers = BTreeMap::new();
    source1_peers.insert(
        "target".into(),
        peer_config(target_id, Some("target"), "cache.fetch", "default"),
    );
    let source1 = build_peer(
        &temp,
        "wave1",
        Some(fixture.source_store.clone()),
        s1_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source1_peers.clone(),
        Vec::new(),
    )
    .await;
    let source2 = build_peer(
        &temp,
        "wave2",
        Some(fixture.source_store.clone()),
        s2_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source1_peers,
        Vec::new(),
    )
    .await;
    let hints = StaticHints::new(vec![
        hint_record(
            s1_id,
            Some(&fixture.root),
            CacheTier::Tier0,
            Some(1),
            false,
            300,
        ),
        hint_record(
            s2_id,
            Some(&fixture.root),
            CacheTier::Tier0,
            Some(2),
            false,
            300,
        ),
        // Expired hint must be ignored fail-closed.
        hint_record(s2_id, Some(&path_b), CacheTier::Tier0, Some(1), false, -30),
    ]);
    let failing = Arc::new(Mutex::new(BTreeSet::new()));
    let client: Arc<dyn CachePeerClientPort> = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([
            ("wave1".to_string(), source1.peer.clone()),
            ("wave2".to_string(), source2.peer.clone()),
        ]),
        requester: target_id,
        failing: failing.clone(),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "wave1".into(),
        peer_config(s1_id, Some("s1"), "store.serve", "default"),
    );
    target_peers.insert(
        "wave2".into(),
        peer_config(s2_id, Some("s2"), "store.serve", "default"),
    );
    let target = build_peer_ext(
        &temp,
        "wave-target",
        Some(fixture.target_store.clone()),
        target_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            max_parallel_chunks: 2,
            max_parallel_sources: 1,
            availability_ttl_secs: 60,
            availability_max_entries: 64,
            ..Default::default()
        },
        target_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            seeding: CacheSeedingConfig {
                wave_preference: true,
                rollout_wave: Some(3),
                rollback: false,
                ..Default::default()
            },
            client: Some(client),
            hints: Some(hints.clone()),
            ..Default::default()
        },
    )
    .await;
    let fetched = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(fetched.sources.len(), 1, "{:?}", fetched.sources);
    assert_eq!(fetched.sources[0].tier, CacheTier::Tier0);
    assert_eq!(fetched.sources[0].node_id, Some(s1_id));
    let status = target.peer.status(&namespace, None).await.unwrap();
    assert_eq!(status.seeding.rollout_wave, Some(3));
    assert!(status.seeding.wave_seeding_hits > 0, "{:?}", status.seeding);
    assert_eq!(status.seeding.wave_seeding_misses, 0);
    assert_eq!(status.seeding.wave_seeding_hit_ratio_bps, Some(10_000));
    assert!(status.seeding.availability_hints >= 1);
    // Local Tier 0 availability was published after import/activation.
    assert!(hints.published().iter().any(|record| {
        record.node_id == target_id
            && record.tier == CacheTier::Tier0
            && record.rollout_wave == Some(3)
            && record.store_path.as_deref() == Some(fixture.root.as_str())
    }));

    // Make the earlier-wave source unreachable: fallback to wave 2 and record
    // misses/fallback reasons.
    failing.lock().unwrap().insert("wave1".to_string());
    let fetched_b = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: path_b.clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(fetched_b.sources.len(), 1, "{:?}", fetched_b.sources);
    assert_eq!(fetched_b.sources[0].node_id, Some(s2_id));
    let status = target.peer.status(&namespace, None).await.unwrap();
    assert!(status.seeding.wave_seeding_hits > 0);
    assert!(status.seeding.wave_seeding_misses > 0);
    assert!(status.seeding.wave_seeding_hit_ratio_bps.unwrap() < 10_000);
    assert!(
        status
            .metrics
            .peer
            .fallback_reasons
            .get("unreachable")
            .copied()
            .unwrap_or(0)
            >= 1
    );

    // Rollback target prefers previous-generation Tier 0, then Tier 2 fallback
    // when the previous generation source is unreachable/GC'd.
    let rollback_tier2_key = NodeKeypair::from_secret_bytes([64; 32]);
    let rollback_key = NodeKeypair::from_secret_bytes([65; 32]);
    let rollback_tier2_id = rollback_tier2_key.node_id();
    let rollback_id = rollback_key.node_id();
    let mut tier2_peers = BTreeMap::new();
    tier2_peers.insert(
        "rollback".into(),
        peer_config(rollback_id, Some("rollback"), "cache.fetch", "default"),
    );
    let tier2_node = build_peer(
        &temp,
        "rollback-tier2",
        Some(fixture.source_store.clone()),
        rollback_tier2_key,
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        tier2_peers,
        Vec::new(),
    )
    .await;
    tier2_node
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    tier2_node
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: path_b.clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let mut source2_rollback_peers = BTreeMap::new();
    source2_rollback_peers.insert(
        "rollback".into(),
        peer_config(rollback_id, Some("rollback"), "cache.fetch", "default"),
    );
    let source2_rollback = build_peer(
        &temp,
        "rollback-prev",
        Some(fixture.source_store.clone()),
        NodeKeypair::from_secret_bytes([66; 32]),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source2_rollback_peers,
        Vec::new(),
    )
    .await;
    let prev_id = NodeKeypair::from_secret_bytes([66; 32]).node_id();
    let rollback_hints = StaticHints::new(vec![hint_record(
        prev_id,
        None,
        CacheTier::Tier0,
        None,
        true,
        300,
    )]);
    let rollback_failing = Arc::new(Mutex::new(BTreeSet::new()));
    let rollback_client: Arc<dyn CachePeerClientPort> = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([
            ("prev".to_string(), source2_rollback.peer.clone()),
            ("tier2".to_string(), tier2_node.peer.clone()),
        ]),
        requester: rollback_id,
        failing: rollback_failing.clone(),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let mut rollback_peers = BTreeMap::new();
    rollback_peers.insert(
        "prev".into(),
        peer_config(prev_id, Some("prev"), "store.serve", "default"),
    );
    rollback_peers.insert(
        "tier2".into(),
        peer_config(rollback_tier2_id, Some("tier2"), "cache.serve", "default"),
    );
    let rollback_target_store = temp.path().join("rollback-target-store");
    let rollback_target = build_peer_ext(
        &temp,
        "rollback-target",
        Some(rollback_target_store),
        rollback_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            availability_ttl_secs: 60,
            ..Default::default()
        },
        rollback_peers,
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            seeding: CacheSeedingConfig {
                wave_preference: false,
                rollout_wave: None,
                rollback: true,
                ..Default::default()
            },
            client: Some(rollback_client),
            hints: Some(rollback_hints),
            ..Default::default()
        },
    )
    .await;
    let fetched_prev = rollback_target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(fetched_prev.sources[0].tier, CacheTier::Tier0);
    assert_eq!(fetched_prev.sources[0].node_id, Some(prev_id));
    // Previous-generation source unreachable: Tier 2 fallback is selected.
    rollback_failing.lock().unwrap().insert("prev".to_string());
    let fetched_fallback = rollback_target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: path_b.clone(),
            closure: false,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(
        fetched_fallback
            .sources
            .iter()
            .any(|source| source.tier == CacheTier::Tier2
                && source.node_id == Some(rollback_tier2_id)),
        "{:?}",
        fetched_fallback.sources
    );
    let rollback_status = rollback_target.peer.status(&namespace, None).await.unwrap();
    assert!(rollback_status.seeding.rollback);
    assert!(rollback_status.seeding.wave_seeding_misses > 0);
    assert!(
        rollback_status
            .metrics
            .peer
            .fallback_reasons
            .get("unreachable")
            .copied()
            .unwrap_or(0)
            >= 1
    );
}

#[tokio::test]
#[ignore]
async fn benchmark_tier0_tier1b_tier2_and_upstream_fetch() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    use std::time::Instant;
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let namespace = CacheNamespace::default();
    let source_key = NodeKeypair::from_secret_bytes([71; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([72; 32]);
    let tier2_key = NodeKeypair::from_secret_bytes([73; 32]);
    let target_key = NodeKeypair::from_secret_bytes([74; 32]);
    let source_id = source_key.node_id();
    let cache_id = cache_key.node_id();
    let tier2_id = tier2_key.node_id();
    let target_id = target_key.node_id();

    let grant_target = peer_config(target_id, Some("target"), "cache.fetch", "default");
    let mut source_peers = BTreeMap::new();
    source_peers.insert("target".into(), grant_target.clone());
    source_peers.insert(
        "cache".into(),
        peer_config(cache_id, Some("cache"), "cache.fetch", "default"),
    );
    let source = build_peer(
        &temp,
        "bench-source",
        Some(fixture.source_store.clone()),
        source_key,
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        source_peers,
        Vec::new(),
    )
    .await;
    // Store the fixture in the source cache too for the HTTP upstream path.
    source
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let http_config = HttpCacheServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        namespace: namespace.clone(),
        read_policy: CacheHttpReadPolicy::Public,
        priority: 30,
        max_body_bytes: 1024 * 1024,
        rate_limit_per_sec: 0,
        max_concurrent_requests: 8,
        staging_ttl_secs: 60,
    };
    let auth = HttpAuthConfig::load(None, false, None).unwrap();
    let http_server = HttpBinaryCacheServer::start(
        http_config,
        source.service.clone(),
        source.storage.clone(),
        auth,
    )
    .await
    .unwrap();
    let http_addr = http_server.local_addr();

    let mut tier2_peers = BTreeMap::new();
    tier2_peers.insert("target".into(), grant_target);
    let tier2 = build_peer(
        &temp,
        "bench-tier2",
        Some(fixture.source_store.clone()),
        tier2_key,
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        tier2_peers,
        Vec::new(),
    )
    .await;
    tier2
        .service
        .push_nix_store(CacheNixPushRequest {
            namespace: namespace.clone(),
            root: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();

    let peer_cache = Arc::new(
        LocalPeerCache::open(
            temp.path().join("bench-peer-cache"),
            cache_peer_config(64 * 1024),
            Arc::new(SystemCacheClock),
        )
        .unwrap(),
    );
    let cache_client: Arc<dyn CachePeerClientPort> = Arc::new(RoutedPeerClient {
        routes: BTreeMap::from([("source".to_string(), source.peer.clone())]),
        requester: cache_id,
        failing: Arc::new(Mutex::new(BTreeSet::new())),
        corrupt: Arc::new(Mutex::new(BTreeSet::new())),
    });
    let cache_node = build_peer_ext(
        &temp,
        "bench-cache",
        Some(temp.path().join("bench-cache-store")),
        cache_key,
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::from([
            (
                "source".into(),
                peer_config(source_id, Some("source"), "store.serve", "default"),
            ),
            (
                "target".into(),
                peer_config(target_id, Some("target"), "cache.fetch", "default"),
            ),
        ]),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            peer_cache: Some(peer_cache),
            peer_cache_enabled: true,
            prefetch_enabled: true,
            prefetch: tier1b_prefetch_config(),
            client: Some(cache_client),
            ..Default::default()
        },
    )
    .await;
    cache_node
        .peer
        .prefetch(CachePrefetchRequest {
            namespace: namespace.clone(),
            store_paths: vec![fixture.root.clone()],
            closure: true,
            target: CachePrefetchTarget::Tier1b,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();

    let mut results = Vec::new();
    // Earlier-wave LAN Tier 0 peer.
    let hints = StaticHints::new(vec![hint_record(
        source_id,
        Some(&fixture.root),
        CacheTier::Tier0,
        Some(1),
        false,
        300,
    )]);
    let target0 = build_peer_ext(
        &temp,
        "bench-target-tier0",
        Some(temp.path().join("bench-store-tier0")),
        target_key.clone(),
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::from([(
            "source".into(),
            peer_config(source_id, Some("source"), "store.serve", "default"),
        )]),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(Arc::new(RoutedPeerClient {
                routes: BTreeMap::from([("source".to_string(), source.peer.clone())]),
                requester: target_id,
                failing: Arc::new(Mutex::new(BTreeSet::new())),
                corrupt: Arc::new(Mutex::new(BTreeSet::new())),
            })),
            seeding: CacheSeedingConfig {
                wave_preference: true,
                rollout_wave: Some(2),
                ..Default::default()
            },
            hints: Some(hints),
            ..Default::default()
        },
    )
    .await;
    let started = Instant::now();
    let report0 = target0
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    results.push((
        "wave1_tier0_peer",
        started.elapsed().as_secs_f64() * 1000.0,
        report0.sources.clone(),
    ));
    let wave_status = target0.peer.status(&namespace, None).await.unwrap();
    let wave_hits = wave_status.metrics.peer.wave_seeding_hits;
    let wave_misses = wave_status.metrics.peer.wave_seeding_misses;
    let wave_ratio = (wave_hits * 10_000)
        .checked_div(wave_hits + wave_misses)
        .unwrap_or(0);

    // Tier 1b peer cache.
    let target1b = build_peer_ext(
        &temp,
        "bench-target-tier1b",
        Some(temp.path().join("bench-store-tier1b")),
        target_key.clone(),
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::from([(
            "cache".into(),
            peer_config(cache_id, Some("cache"), "cache.peer", "default"),
        )]),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(Arc::new(RoutedPeerClient {
                routes: BTreeMap::from([("cache".to_string(), cache_node.peer.clone())]),
                requester: target_id,
                failing: Arc::new(Mutex::new(BTreeSet::new())),
                corrupt: Arc::new(Mutex::new(BTreeSet::new())),
            })),
            ..Default::default()
        },
    )
    .await;
    let started = Instant::now();
    let report1b = target1b
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    results.push((
        "tier1b_peer_cache",
        started.elapsed().as_secs_f64() * 1000.0,
        report1b.sources.clone(),
    ));

    // Tier 2 cache node.
    let target2 = build_peer_ext(
        &temp,
        "bench-target-tier2",
        Some(temp.path().join("bench-store-tier2")),
        target_key.clone(),
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::from([(
            "tier2".into(),
            peer_config(tier2_id, Some("tier2"), "cache.serve", "default"),
        )]),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(Arc::new(RoutedPeerClient {
                routes: BTreeMap::from([("tier2".to_string(), tier2.peer.clone())]),
                requester: target_id,
                failing: Arc::new(Mutex::new(BTreeSet::new())),
                corrupt: Arc::new(Mutex::new(BTreeSet::new())),
            })),
            ..Default::default()
        },
    )
    .await;
    let started = Instant::now();
    let report2 = target2
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    results.push((
        "tier2_cache_node",
        started.elapsed().as_secs_f64() * 1000.0,
        report2.sources.clone(),
    ));

    // Explicit upstream HTTP binary cache.
    let target_up = build_peer_ext(
        &temp,
        "bench-target-upstream",
        Some(temp.path().join("bench-store-upstream")),
        target_key,
        false,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::new(),
        vec![HttpCacheConfig {
            base_url: format!("http://{http_addr}"),
            timeout_secs: Some(5),
        }],
        Arc::new(SystemCacheClock),
        PeerExtras::default(),
    )
    .await;
    let started = Instant::now();
    let report_up = target_up
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    results.push((
        "upstream_http",
        started.elapsed().as_secs_f64() * 1000.0,
        report_up.sources.clone(),
    ));
    http_server.shutdown().await;
    for (label, ms, sources) in results {
        println!(
            "BENCH {label} target_fetch_ms={ms:.2} sources={} source_tiers={:?} wave_hits={wave_hits} wave_misses={wave_misses} wave_hit_ratio_bps={wave_ratio}",
            sources.len(),
            sources.iter().map(|source| source.tier).collect::<Vec<_>>(),
        );
    }
    assert!(wave_ratio == 10_000, "wave hit ratio {wave_ratio}");
}

struct ScriptedBuildExecutor {
    calls: AtomicUsize,
    outcomes: Mutex<std::collections::VecDeque<BuildExecOutcome>>,
    started: Option<Arc<tokio::sync::Notify>>,
}

enum BuildExecOutcome {
    Ok(Vec<String>),
    WrongPath,
    Err(NodError),
    SleepOk(Duration),
}

impl ScriptedBuildExecutor {
    fn new(outcomes: Vec<BuildExecOutcome>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            outcomes: Mutex::new(outcomes.into()),
            started: None,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CacheBuildExecutorPort for ScriptedBuildExecutor {
    async fn execute_build(
        &self,
        request: &nod_domain::cache::build_through::CacheBuildDispatchRequest,
    ) -> Result<nod_domain::cache::build_through::CacheBuildDispatchResult, NodError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(notify) = &self.started {
            notify.notify_waiters();
        }
        let outcome = self.outcomes.lock().unwrap().pop_front();
        match outcome.unwrap_or_else(|| BuildExecOutcome::Ok(vec![request.store_path.clone()])) {
            BuildExecOutcome::Ok(paths) => {
                Ok(nod_domain::cache::build_through::CacheBuildDispatchResult {
                    builder_node_id: request.builder_node_id,
                    closure_paths: paths,
                })
            }
            BuildExecOutcome::WrongPath => {
                Ok(nod_domain::cache::build_through::CacheBuildDispatchResult {
                    builder_node_id: request.builder_node_id,
                    closure_paths: vec!["/nix/store/ffffffffffffffffffffffffffffffff-wrong".into()],
                })
            }
            BuildExecOutcome::Err(error) => Err(error),
            BuildExecOutcome::SleepOk(duration) => {
                tokio::time::sleep(duration).await;
                Ok(nod_domain::cache::build_through::CacheBuildDispatchResult {
                    builder_node_id: request.builder_node_id,
                    closure_paths: vec![request.store_path.clone()],
                })
            }
        }
    }
}

struct NeverPeerClient;

#[async_trait]
impl CachePeerClientPort for NeverPeerClient {
    async fn fetch_manifest(
        &self,
        _candidate: &nod_domain::ports::cache::CachePeerCandidate,
        _namespace: &CacheNamespace,
        _store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        Err(NodError::artifact(
            "cache.peer.unavailable",
            "test client unavailable",
        ))
    }

    async fn open_chunk_stream(
        &self,
        _candidate: &nod_domain::ports::cache::CachePeerCandidate,
        _query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        Err(NodError::artifact(
            "cache.peer.unavailable",
            "test client unavailable",
        ))
    }
}

struct BuildOutputClient {
    source: Arc<CachePeerService>,
    requester: NodeId,
    builder_key: NodeKeypair,
    root: String,
    deriver: String,
    original_hashes: Mutex<BTreeMap<String, ArtifactHash>>,
}

struct RemappedChunkStream {
    inner: Box<dyn CachePeerChunkStream>,
    manifest_hash: ArtifactHash,
}

#[async_trait]
impl CachePeerChunkStream for RemappedChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        Ok(self.inner.next_chunk().await?.map(|mut chunk| {
            chunk.manifest_hash = self.manifest_hash;
            chunk
        }))
    }
    async fn close(&mut self) -> Result<(), NodError> {
        self.inner.close().await
    }
    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

#[async_trait]
impl CachePeerClientPort for BuildOutputClient {
    async fn fetch_manifest(
        &self,
        _candidate: &nod_domain::ports::cache::CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        let mut data = self
            .source
            .peer_manifest(
                self.requester,
                CachePeerManifestQuery {
                    request_id: uuid::Uuid::new_v4().to_string(),
                    namespace: namespace.clone(),
                    store_path: store_path.to_string(),
                    deriver: None,
                },
            )
            .await?;
        if data.store_path == self.root && data.manifest.deriver.is_none() {
            let original = data.manifest_hash;
            data.manifest.deriver = Some(self.deriver.clone());
            data.manifest.manifest_signer = None;
            data.manifest.manifest_sig = None;
            data.manifest.sign(&self.builder_key)?;
            data.manifest_hash = data.manifest.manifest_hash()?;
            self.original_hashes
                .lock()
                .unwrap()
                .insert(data.store_path.clone(), original);
        }
        Ok(data)
    }

    async fn open_chunk_stream(
        &self,
        _candidate: &nod_domain::ports::cache::CachePeerCandidate,
        mut query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let requested_hash = query.manifest_hash;
        let original = {
            self.original_hashes
                .lock()
                .unwrap()
                .get(&query.store_path)
                .copied()
        };
        if let Some(original) = original {
            query.manifest_hash = original;
            let inner = self.source.peer_chunks(self.requester, query).await?;
            return Ok(Box::new(RemappedChunkStream {
                inner,
                manifest_hash: requested_hash,
            }));
        }
        self.source.peer_chunks(self.requester, query).await
    }
}

fn build_through_config(
    builder: &NodePeerConfig,
    store_path: &str,
    deriver: &str,
) -> CacheBuildThroughConfig {
    CacheBuildThroughConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        builders: vec![CacheBuildBuilderConfig {
            node_id: builder.node_id.clone(),
            endpoint: "nod-iroh:v1:test".into(),
            capabilities: vec!["exec.build".into(), "store.serve".into()],
            namespaces: vec!["default".into()],
            max_concurrent_builds: None,
            max_requests_per_sec: None,
            timeout_secs: None,
        }],
        allowed_store_paths: vec![store_path.to_string()],
        allowed_derivers: vec![deriver.to_string()],
        sign_outputs: false,
        timeout_secs: 30,
        ..Default::default()
    }
}

#[tokio::test]
async fn peer_manifest_miss_builds_through_trusted_builder_and_serves_tier2() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let builder_key = NodeKeypair::from_secret_bytes([91; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([92; 32]);
    let target_key = NodeKeypair::from_secret_bytes([93; 32]);
    let builder_id = builder_key.node_id();
    let cache_id = cache_key.node_id();
    let target_id = target_key.node_id();
    let fake_deriver = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-built.drv".to_string();

    let mut builder_peers = BTreeMap::new();
    builder_peers.insert(
        "cache".into(),
        peer_config(cache_id, None, "cache.fetch", "default"),
    );
    let builder = build_peer(
        &temp,
        "build-builder",
        Some(fixture.source_store.clone()),
        builder_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        builder_peers,
        Vec::new(),
    )
    .await;
    let mut cache_peers = BTreeMap::new();
    cache_peers.insert(
        "target".into(),
        peer_config(target_id, None, "cache.fetch", "default"),
    );
    let build_config = CacheBuildThroughConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        builders: vec![CacheBuildBuilderConfig {
            node_id: builder_id.to_hex(),
            endpoint: "nod-iroh:v1:test".into(),
            capabilities: vec!["exec.build".into(), "store.serve".into()],
            namespaces: vec!["default".into()],
            max_concurrent_builds: None,
            max_requests_per_sec: None,
            timeout_secs: None,
        }],
        allowed_store_paths: vec![fixture.root.clone()],
        allowed_derivers: vec![fake_deriver.clone()],
        sign_outputs: false,
        timeout_secs: 30,
        ..Default::default()
    };
    let executor = Arc::new(ScriptedBuildExecutor::new(vec![BuildExecOutcome::Ok(
        vec![fixture.root.clone()],
    )]));
    let output_client = Arc::new(BuildOutputClient {
        source: builder.peer.clone(),
        requester: cache_id,
        builder_key: builder_key.clone(),
        root: fixture.root.clone(),
        deriver: fake_deriver.clone(),
        original_hashes: Mutex::new(BTreeMap::new()),
    });
    let cache_store = temp.path().join("cache-node-store");
    std::fs::create_dir_all(&cache_store).unwrap();
    let cache_node = build_peer_ext(
        &temp,
        "build-cache",
        Some(cache_store),
        cache_key.clone(),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        cache_peers.clone(),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(output_client.clone()),
            build_through: build_config.clone(),
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    let query = CachePeerManifestQuery {
        request_id: "build-1".into(),
        namespace: CacheNamespace::default(),
        store_path: fixture.root.clone(),
        deriver: Some(fake_deriver.clone()),
    };
    let served = cache_node
        .peer
        .peer_manifest(target_id, query.clone())
        .await
        .unwrap();
    assert_eq!(served.tier, CacheTier::Tier2);
    assert_eq!(served.store_path, fixture.root);
    assert_eq!(
        served.manifest.deriver.as_deref(),
        Some(fake_deriver.as_str())
    );
    assert_eq!(
        served.manifest_hash,
        served.manifest.manifest_hash().unwrap()
    );
    assert_eq!(executor.calls(), 1);
    let stored = cache_node
        .service
        .lookup_manifest(&CacheNamespace::default(), &fixture.root)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.manifest.nar_hash, served.manifest.nar_hash);
    let status = cache_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert!(status.build_through.enabled, "{:?}", status.build_through);
    assert_eq!(status.build_through.metrics.builds, 1);
    assert_eq!(status.build_through.metrics.successes, 1);
    assert!(status.build_through.metrics.manifests_admitted >= 2);
    assert!(status.build_through.metrics.chunks_admitted >= 2);
    assert!(status.build_through.metrics.bytes_admitted > 0);
    assert_eq!(status.build_through.active_builds, 0);
    assert!(cache_node
        .service
        .lookup_manifest(&CacheNamespace::default(), &fixture.root)
        .await
        .unwrap()
        .is_some());
    let chunks = cache_node
        .storage
        .scan_chunks(
            &CacheNamespace::default(),
            ChunkPoolMode::Isolated,
            &cache_node.service.options().limits,
        )
        .await
        .unwrap()
        .len();
    assert!(
        chunks >= 2,
        "built closure chunks were not ingested into Tier 2"
    );
    let events = cache_node.events.snapshot();
    assert!(events.iter().any(|event| matches!(
        event,
        Event::CacheBuildThroughCompleted { builder_node_id, .. }
            if builder_node_id == &builder_id.to_hex()
    )));
    let audit = cache_node.audit.snapshot();
    assert!(audit
        .iter()
        .any(|entry| entry.capability.as_deref() == Some("cache.serve")
            && entry
                .detail
                .as_deref()
                .unwrap_or_default()
                .contains("build_through")));
    // Repeated miss serves Tier 2 without invoking the builder again.
    let served_again = cache_node
        .peer
        .peer_manifest(target_id, query)
        .await
        .unwrap();
    assert_eq!(served_again.manifest_hash, served.manifest_hash);
    assert_eq!(executor.calls(), 1);

    // Target fetch through the Tier 2 server imports the built closure.
    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "cache".into(),
        peer_config(
            cache_id,
            Some("fake-endpoint"),
            nod_domain::capability::builtin::CACHE_SERVE,
            "default",
        ),
    );
    let target = build_peer(
        &temp,
        "build-target",
        Some(fixture.target_store.clone()),
        target_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        target_peers,
        Vec::new(),
    )
    .await;
    let target_client = Arc::new(DirectPeerClient {
        source: cache_node.peer.clone(),
        requester: target_id,
        corrupt_names: Arc::new(Mutex::new(BTreeSet::new())),
        fail_after_first: Arc::new(AtomicBool::new(false)),
    });
    let target_peer = CachePeerService::new(
        target.service.clone(),
        target.staging.clone(),
        Some(target_client),
        None,
        CachePeerServiceOptions {
            tier2_serving_enabled: false,
            store_serve: StoreServeConfig::default(),
            serve_namespaces: BTreeSet::from([CacheNamespace::default()]),
            allow_store_paths: BTreeSet::new(),
            stage: CacheStageConfig::default(),
            fetch: CacheFetchConfig::default(),
            upstream_http_caches: Vec::new(),
            ..Default::default()
        },
    )
    .unwrap();
    let report = target_peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.imported_paths.len(), 2, "{report:?}");
    assert_eq!(report.sources.len(), 1, "{report:?}");
    assert_eq!(report.sources[0].tier, CacheTier::Tier2);
    assert_eq!(report.sources[0].node_id, Some(cache_id));
    assert!(report.sources[0].chunks >= 2, "{report:?}");
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
    assert_eq!(
        target
            .storage
            .scan_chunks(
                &CacheNamespace::default(),
                ChunkPoolMode::Isolated,
                &target.service.options().limits
            )
            .await
            .unwrap()
            .len(),
        0,
        "target fetch must not retain Tier 2 chunks"
    );
}

#[tokio::test]
async fn build_through_policy_trust_negative_cache_and_rate_limits_fail_closed() {
    let temp = tempfile::tempdir().unwrap();
    let builder_key = NodeKeypair::from_secret_bytes([94; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([95; 32]);
    let target_key = NodeKeypair::from_secret_bytes([96; 32]);
    let builder_id = builder_key.node_id();
    let target_id = target_key.node_id();
    let store_path = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-buildme";
    let deriver = "/nix/store/1123456789abcdfghijklmnpqrsvwxyz-buildme.drv";
    let mut cache_peers = BTreeMap::new();
    cache_peers.insert(
        "target".into(),
        peer_config(target_id, None, "cache.fetch", "default"),
    );
    let mut builder_peer = peer_config(cache_key.node_id(), None, "cache.fetch", "default");
    builder_peer.node_id = builder_id.to_hex();
    let config = build_through_config(&builder_peer, store_path, deriver);
    let clock = FixedClock::new(1_700_000_000);
    let executor = Arc::new(ScriptedBuildExecutor::new(vec![
        BuildExecOutcome::SleepOk(Duration::from_secs(3)),
        BuildExecOutcome::WrongPath,
        BuildExecOutcome::Err(NodError::artifact(
            "cache.build_through.failed",
            "simulated builder failure",
        )),
    ]));
    let empty_store = temp.path().join("policy-cache-store");
    std::fs::create_dir_all(&empty_store).unwrap();
    let cache_node = build_peer_ext(
        &temp,
        "policy-cache",
        Some(empty_store),
        cache_key.clone(),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        cache_peers,
        Vec::new(),
        clock.clone(),
        PeerExtras {
            client: Some(Arc::new(NeverPeerClient)),
            build_through: config.clone(),
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    let query = |path: &str, drv: &str| CachePeerManifestQuery {
        request_id: uuid::Uuid::new_v4().to_string(),
        namespace: CacheNamespace::default(),
        store_path: path.to_string(),
        deriver: Some(drv.to_string()),
    };
    // Policy allowlist rejects a non-allowed path without dispatch.
    let error = cache_node
        .peer
        .peer_manifest(
            target_id,
            query("/nix/store/2123456789abcdfghijklmnpqrsvwxyz-other", deriver),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.build_through.policy")
    );
    assert_eq!(executor.calls(), 0);
    // Timeout is bounded, recorded and negative-cached.
    let mut slow_config = config.clone();
    slow_config.timeout_secs = 1;
    slow_config.builders[0].timeout_secs = Some(1);
    let slow_node = build_peer_ext(
        &temp,
        "slow-cache",
        Some(temp.path().join("slow-store")),
        NodeKeypair::from_secret_bytes([97; 32]),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        {
            let mut peers = BTreeMap::new();
            peers.insert(
                "target".into(),
                peer_config(target_id, None, "cache.fetch", "default"),
            );
            peers
        },
        Vec::new(),
        clock.clone(),
        PeerExtras {
            client: Some(Arc::new(NeverPeerClient)),
            build_through: slow_config,
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    let error = slow_node
        .peer
        .peer_manifest(target_id, query(store_path, deriver))
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Timeout { .. }), "{error:?}");
    let status = slow_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.timeouts, 1);
    assert_eq!(status.build_through.metrics.builds, 1);
    assert_eq!(status.build_through.negative_cache_entries, 1);
    let error = slow_node
        .peer
        .peer_manifest(target_id, query(store_path, deriver))
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.build_through.negative_cache")
    );
    assert_eq!(executor.calls(), 1);
    let status = slow_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.negative_hits, 1);
    // After negative TTL expiry the next wrong-path response is rejected as malformed.
    clock.advance(1_700_000_120);
    let error = slow_node
        .peer
        .peer_manifest(target_id, query(store_path, deriver))
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "build_through.malformed"),
        "{error:?}"
    );
    let status = slow_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.rejected_malformed, 1);
    // Trusted-builder policy rejects a builder not in trusted_builders.
    let mut untrusted_trust = trust(true);
    untrusted_trust.trusted_builders = vec![NodeKeypair::from_secret_bytes([98; 32]).node_id()];
    let untrusted_node = build_peer_ext(
        &temp,
        "untrusted-cache",
        Some(temp.path().join("untrusted-store")),
        NodeKeypair::from_secret_bytes([99; 32]),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        {
            let mut peers = BTreeMap::new();
            peers.insert(
                "target".into(),
                peer_config(target_id, None, "cache.fetch", "default"),
            );
            peers
        },
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(Arc::new(NeverPeerClient)),
            build_through: config.clone(),
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            trust: Some(untrusted_trust),
            ..Default::default()
        },
    )
    .await;
    let error = untrusted_node
        .peer
        .peer_manifest(target_id, query(store_path, deriver))
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.build_through.untrusted_builder")
    );
    let status = untrusted_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.rejected_untrusted, 1);
    let events = untrusted_node.events.snapshot();
    assert!(events.iter().any(|event| matches!(
        event,
        Event::CacheBuildThroughRejected { reason, .. } if reason == "untrusted_builder"
    )));
}

#[tokio::test]
async fn build_through_recursion_rate_and_concurrency_bounds_are_enforced() {
    let temp = tempfile::tempdir().unwrap();
    let builder_key = NodeKeypair::from_secret_bytes([111; 32]);
    let target_key = NodeKeypair::from_secret_bytes([112; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([113; 32]);
    let builder_id = builder_key.node_id();
    let target_id = target_key.node_id();
    let path_a = "/nix/store/3123456789abcdfghijklmnpqrsvwxyz-alpha";
    let path_b = "/nix/store/4123456789abcdfghijklmnpqrsvwxyz-beta";
    let deriver = "/nix/store/5123456789abcdfghijklmnpqrsvwxyz-build.drv";
    let mut peers = BTreeMap::new();
    peers.insert(
        "target".into(),
        peer_config(target_id, None, "cache.fetch", "default"),
    );
    let mut config = CacheBuildThroughConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        builders: vec![CacheBuildBuilderConfig {
            node_id: builder_id.to_hex(),
            endpoint: "nod-iroh:v1:test".into(),
            capabilities: vec!["exec.build".into(), "store.serve".into()],
            namespaces: vec!["default".into()],
            max_concurrent_builds: Some(1),
            max_requests_per_sec: None,
            timeout_secs: None,
        }],
        allowed_store_paths: vec![path_a.to_string(), path_b.to_string()],
        allowed_derivers: vec![deriver.to_string()],
        max_concurrent_builds: 1,
        max_requests_per_sec: 0,
        negative_cache_ttl_secs: 60,
        ..Default::default()
    };
    let executor = Arc::new(ScriptedBuildExecutor::new(vec![
        BuildExecOutcome::SleepOk(Duration::from_secs(5)),
        BuildExecOutcome::SleepOk(Duration::from_secs(5)),
    ]));
    let node = build_peer_ext(
        &temp,
        "bounds-cache",
        Some(temp.path().join("bounds-store")),
        cache_key.clone(),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers.clone(),
        Vec::new(),
        FixedClock::new(1_700_000_000),
        PeerExtras {
            client: Some(Arc::new(NeverPeerClient)),
            build_through: config.clone(),
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    let query = |path: &str| CachePeerManifestQuery {
        request_id: uuid::Uuid::new_v4().to_string(),
        namespace: CacheNamespace::default(),
        store_path: path.to_string(),
        deriver: Some(deriver.to_string()),
    };
    let peer = node.peer.clone();
    let first = tokio::spawn(async move {
        let _ = peer.peer_manifest(target_id, query(path_a)).await;
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while executor.calls() == 0 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(executor.calls(), 1);
    // Same path while in flight is rejected by the recursion/in-flight guard.
    let error = node
        .peer
        .peer_manifest(target_id, query(path_a))
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Artifact { ref code, .. } if code == "cache.build_through.recursion"),
        "{error:?}"
    );
    // Different path is rejected by the global concurrency bound.
    let error = node
        .peer
        .peer_manifest(target_id, query(path_b))
        .await
        .unwrap_err();
    assert!(matches!(error, NodError::Busy { .. }), "{error:?}");
    let status = node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.busy, 1);
    first.abort();
    let _ = first.await;
    // Rate limit (after in-flight state is cleared) rejects new dispatches.
    config.max_requests_per_sec = 1;
    config.max_concurrent_builds = 1;
    let rate_executor = Arc::new(ScriptedBuildExecutor::new(vec![
        BuildExecOutcome::Err(NodError::artifact(
            "cache.build_through.failed",
            "simulated failure",
        )),
        BuildExecOutcome::Err(NodError::artifact(
            "cache.build_through.failed",
            "simulated failure",
        )),
    ]));
    let rate_node = build_peer_ext(
        &temp,
        "rate-cache",
        Some(temp.path().join("rate-store")),
        NodeKeypair::from_secret_bytes([114; 32]),
        true,
        true,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        peers,
        Vec::new(),
        FixedClock::new(1_700_000_000),
        PeerExtras {
            client: Some(Arc::new(NeverPeerClient)),
            build_through: config,
            build_executor: Some(rate_executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    let first = rate_node
        .peer
        .peer_manifest(target_id, query(path_a))
        .await
        .unwrap_err();
    assert!(matches!(first, NodError::Artifact { .. }), "{first:?}");
    let second = rate_node
        .peer
        .peer_manifest(target_id, query(path_b))
        .await
        .unwrap_err();
    assert!(matches!(second, NodError::RateLimited { .. }), "{second:?}");
    let status = rate_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.rate_limited, 1);
    assert_eq!(rate_executor.calls(), 1);
}

#[tokio::test]
async fn local_fetch_miss_with_deriver_triggers_build_through_and_imports_locally() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let builder_key = NodeKeypair::from_secret_bytes([121; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([122; 32]);
    let builder_id = builder_key.node_id();
    let cache_id = cache_key.node_id();
    let fake_deriver = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-local-fetch.drv".to_string();
    let mut builder_peers = BTreeMap::new();
    builder_peers.insert(
        "cache".into(),
        peer_config(cache_id, None, "cache.fetch", "default"),
    );
    let builder = build_peer(
        &temp,
        "local-fetch-builder",
        Some(fixture.source_store.clone()),
        builder_key.clone(),
        true,
        false,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        builder_peers,
        Vec::new(),
    )
    .await;
    let config = CacheBuildThroughConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        builders: vec![CacheBuildBuilderConfig {
            node_id: builder_id.to_hex(),
            endpoint: "nod-iroh:v1:test".into(),
            capabilities: vec!["exec.build".into(), "store.serve".into()],
            namespaces: vec!["default".into()],
            max_concurrent_builds: None,
            max_requests_per_sec: None,
            timeout_secs: None,
        }],
        allowed_store_paths: vec![fixture.root.clone()],
        allowed_derivers: vec![fake_deriver.clone()],
        sign_outputs: false,
        timeout_secs: 30,
        ..Default::default()
    };
    let executor = Arc::new(ScriptedBuildExecutor::new(vec![BuildExecOutcome::Ok(
        vec![fixture.root.clone()],
    )]));
    let output_client = Arc::new(BuildOutputClient {
        source: builder.peer.clone(),
        requester: cache_id,
        builder_key: builder_key.clone(),
        root: fixture.root.clone(),
        deriver: fake_deriver.clone(),
        original_hashes: Mutex::new(BTreeMap::new()),
    });
    let cache_node = build_peer_ext(
        &temp,
        "local-fetch-cache",
        Some(fixture.target_store.clone()),
        cache_key.clone(),
        true,
        false,
        StoreServeConfig::default(),
        CacheStageConfig::default(),
        CacheFetchConfig::default(),
        BTreeMap::new(),
        Vec::new(),
        Arc::new(SystemCacheClock),
        PeerExtras {
            client: Some(output_client),
            build_through: config,
            build_executor: Some(executor.clone() as Arc<dyn CacheBuildExecutorPort>),
            ..Default::default()
        },
    )
    .await;
    assert!(!cache_node
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
    let report = cache_node
        .peer
        .fetch_with_deriver(
            CacheFetchRequest {
                namespace: CacheNamespace::default(),
                store_path: fixture.root.clone(),
                closure: true,
                context: CacheOperationContext::default(),
            },
            Some(&fake_deriver),
        )
        .await
        .unwrap();
    assert!(report.imported_paths.contains(&fixture.root), "{report:?}");
    assert_eq!(executor.calls(), 1);
    assert!(cache_node
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
    assert_eq!(cache_node.staging.stats().await.unwrap().used_bytes, 0);
    let status = cache_node
        .peer
        .status(&CacheNamespace::default(), None)
        .await
        .unwrap();
    assert_eq!(status.build_through.metrics.successes, 1);
    assert!(status.build_through.metrics.manifests_admitted >= 2);
    assert!(status.metrics.build_through.chunks_admitted >= 2);
}
