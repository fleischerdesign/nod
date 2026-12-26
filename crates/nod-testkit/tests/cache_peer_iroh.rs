//! Real Iroh cache-peer integration tests: Tier 0 serving/fetch over direct
//! loopback, local self-hosted relay, default-deny authorization, corrupt
//! peer rejection with fallback and offline-peer fallback. Uses real Nix CLI
//! custom stores and the `nod-node/1` protocol server/client.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use iroh_relay::server::{
    CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig, TlsConfig,
};
use tempfile::TempDir;

use nod_application::cache::{CacheOperationContext, CacheService, CacheServiceOptions};
use nod_application::cache_peer::{
    CacheFetchRequest, CachePeerService, CachePeerServiceOptions, CachePeersRequest,
    CachePrefetchRequest,
};
use nod_application::remote_security::RemoteSecurityService;
use nod_domain::artifact::ArtifactHash;
use nod_domain::cache::config::{
    CacheBuildBuilderConfig, CacheBuildThroughConfig, CacheFetchConfig, CachePeerCacheConfig,
    CachePrefetchConfig, CacheSeedingConfig, CacheStageConfig, StoreServeConfig,
};
use nod_domain::cache::model::*;
use nod_domain::cache::peer::*;
use nod_domain::capability::{
    CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet, NodeDescriptor,
};
use nod_domain::errors::NodError;
use nod_domain::governance::{PolicyDocument, PolicySet};
use nod_domain::identity::{IdentityState, NodeId, NodeKeypair, TrustState};
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, NodeConfig, NodePeerConfig};
use nod_domain::ports::cache::{
    CacheClockPort, CacheNixExportPort, CacheNixSignerPort, CachePorts, CacheStoragePort,
    CacheUsageSinkPort, SystemCacheClock,
};
use nod_domain::ports::cache_peer::{
    CacheAvailabilityHintPort, CacheBuildExecutorPort, CachePeerCachePort, CachePeerChunkStream,
    CachePeerClientPort, CachePeerServePort, CacheStagingPort,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::{
    StorePathChunkStream as SharedChunkStream, StorePathManifestStream as SharedManifestStream,
    StorePathServePort,
};
use nod_domain::ports::transport::TransportPort;
use nod_domain::store_path::{
    StoreClosurePage, StoreClosurePageRequest, StorePathChunkData as SharedChunkData,
    StorePathChunkRequest, StorePathManifestChunkPage, StorePathManifestHeader,
    StorePathManifestRequest, StorePathScope,
};
use nod_domain::time::{from_unix_secs, now, Timestamp};
use nod_infrastructure::cache::{
    ConfiguredCachePeerDiscovery, IrohCacheBuildExecutor, IrohStorePathCacheClient,
    LocalCacheNixExport, LocalCacheStaging, LocalCacheStorage, LocalPeerCache, RedbCacheIndex,
};
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::NodeProtocolServer;
use nod_infrastructure::state::{
    PrivateApprovalStore, PrivateAuthorityStore, PrivatePlatformPolicyStore,
};
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};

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
    std::fs::write(&base_file, b"base content for iroh peer fetch\n").unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let dep_file = temp.path().join("dep.txt");
    std::fs::write(&dep_file, b"dependent content for iroh peer fetch\n").unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-iroh-peer-fixture")
        .arg(&dep_file));
    NixFixture {
        _temp: temp,
        source_store,
        target_store,
        root,
    }
}

#[derive(Default)]
struct NoUsage;
impl CacheUsageSinkPort for NoUsage {
    fn record(&self, _event: CacheUsageEvent) {}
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
    capability: &str,
    namespace: Option<&str>,
) -> NodePeerConfig {
    NodePeerConfig {
        node_id: node_id.to_hex(),
        endpoint: endpoint.map(ToOwned::to_owned),
        expected_capabilities: vec![NodeCapabilityId::parse(capability).unwrap()],
        namespaces: namespace
            .map(|value| vec![value.to_string()])
            .unwrap_or_default(),
        max_concurrent_requests: Some(8),
        max_bytes_per_sec: None,
    }
}

fn direct_transport() -> IrohTransportConfig {
    IrohTransportConfig {
        enabled: true,
        relay_mode: IrohRelayMode::DirectOnly,
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    }
}

fn relay_transport(url: &str) -> IrohTransportConfig {
    IrohTransportConfig {
        enabled: true,
        relay_mode: IrohRelayMode::Configured,
        relay_urls: vec![url.to_string()],
        bind_addr: Some("127.0.0.1".into()),
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    }
}

fn base_config(
    node_id: NodeId,
    transport: IrohTransportConfig,
    capabilities: &[&str],
    peers: BTreeMap<String, NodePeerConfig>,
    store_serve: StoreServeConfig,
    fetch: CacheFetchConfig,
) -> NodeConfig {
    let mut config = NodeConfig::default();
    config.identity.node_id = Some(node_id.to_hex());
    config.trust.tenant = Some("acme".into());
    config.trust.trust_domain = Some("default".into());
    config.capabilities.enabled = capabilities
        .iter()
        .map(|id| NodeCapabilityId::parse(id).unwrap())
        .collect();
    config.peers = peers;
    config.transport.iroh = transport;
    config.cache.enabled = true;
    config.cache.namespace = "default".into();
    config.cache.fetch = fetch;
    config.store.serve = store_serve;
    config
}

struct TestNode {
    config: NodeConfig,
    keypair: Arc<NodeKeypair>,
    service: Arc<CacheService>,
    peer: Arc<CachePeerService>,
    staging: Arc<LocalCacheStaging>,
    storage: Arc<LocalCacheStorage>,
    nix_export: Arc<LocalCacheNixExport>,
}

async fn build_node(
    root: &Path,
    name: &str,
    store_root: PathBuf,
    keypair: NodeKeypair,
    config: NodeConfig,
    client: Option<Arc<dyn CachePeerClientPort>>,
) -> TestNode {
    build_node_ext(root, name, store_root, keypair, config, client, None, None).await
}

#[allow(clippy::too_many_arguments)]
async fn build_node_ext(
    root: &Path,
    name: &str,
    store_root: PathBuf,
    keypair: NodeKeypair,
    config: NodeConfig,
    client: Option<Arc<dyn CachePeerClientPort>>,
    hints: Option<Arc<dyn CacheAvailabilityHintPort>>,
    build_executor: Option<Arc<dyn CacheBuildExecutorPort>>,
) -> TestNode {
    let keypair = Arc::new(keypair);
    let node_dir = root.join(name);
    let cache_dir = node_dir.join("cache");
    std::fs::create_dir_all(&cache_dir).unwrap();
    let storage = Arc::new(LocalCacheStorage::open(&cache_dir).unwrap());
    let index = Arc::new(RedbCacheIndex::open(node_dir.join("metadata.redb")).unwrap());
    let clock: Arc<dyn CacheClockPort> = Arc::new(SystemCacheClock);
    let staging = Arc::new(
        LocalCacheStaging::open(
            cache_dir.join("stage"),
            CacheStageConfig::default(),
            clock.clone(),
        )
        .unwrap(),
    );
    let nix_export = Arc::new(LocalCacheNixExport::new(
        Some(store_root),
        node_dir.join("gc-roots"),
        node_dir.join("tier0-gc-root-leases"),
    ));
    let discovery = ConfiguredCachePeerDiscovery::from_config(&config).unwrap();
    let ports = CachePorts {
        index: index.clone(),
        storage: storage.clone(),
        data: storage.clone(),
        nix_export: Some(nix_export.clone()),
        signer: None::<Arc<dyn CacheNixSignerPort>>,
        key_state: None,
        clock,
        usage: Arc::new(NoUsage),
        trust_source: None,
        peer_discovery: Some(discovery),
    };
    let service = CacheService::new(ports, service_options()).with_node_signer(keypair.clone());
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
        trust: trust(true),
        default_compression: CacheCompression::Zstd,
        compression_level: Some(3),
        created_at: from_unix_secs(1_700_000_000),
    };
    service
        .configure_namespace(record, &CacheOperationContext::default())
        .await
        .unwrap();
    let service = Arc::new(service);
    let options = CachePeerServiceOptions::from_node_config(&config).unwrap();
    let mut peer_service = CachePeerService::new(
        service.clone(),
        staging.clone() as Arc<dyn CacheStagingPort>,
        client,
        None,
        options,
    )
    .unwrap();
    if config.cache.peer.enabled {
        let peer_cache = Arc::new(
            LocalPeerCache::open(
                cache_dir.join("peer-cache"),
                config.cache.peer.clone(),
                Arc::new(SystemCacheClock),
            )
            .unwrap(),
        );
        peer_service = peer_service.with_peer_cache(peer_cache as Arc<dyn CachePeerCachePort>);
    }
    if let Some(hints) = hints {
        peer_service = peer_service.with_availability_hints(hints);
    }
    if let Some(executor) = build_executor {
        peer_service = peer_service.with_build_through_executor(executor);
    }
    let peer = Arc::new(peer_service);
    TestNode {
        config,
        keypair,
        service,
        peer,
        staging,
        storage,
        nix_export,
    }
}

struct NoopExecutor {
    descriptor: NodeDescriptor,
}

#[async_trait]
impl CapabilityExecutorPort for NoopExecutor {
    async fn execute_capability(
        &self,
        _request: CapabilityRequest,
        _progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        Err(NodError::capability(
            "capability.unavailable",
            "test server does not execute capabilities",
        ))
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

struct RunningServer {
    transport: Arc<IrohTransport>,
    server: NodeProtocolServer,
    ticket: String,
    _state: TempDir,
}

fn advertised_descriptor(node: &TestNode) -> NodeDescriptor {
    let mut env = CapabilityEnvironment {
        nix: true,
        network: true,
        arch: "x86_64".into(),
        ..Default::default()
    };
    env.transports.insert("iroh".into());
    env.features.insert("cache".into());
    let mut descriptor = node.config.descriptor(
        env!("CARGO_PKG_VERSION"),
        vec!["nod-node/1".into()],
        &NodeCapabilitySet::builtin(),
        &env,
    );
    descriptor.node_id = node.keypair.node_id().to_hex();
    descriptor
}

async fn start_peer_server(
    node: &TestNode,
    bind_options: IrohBindOptions,
    handler: Arc<dyn StorePathServePort>,
) -> RunningServer {
    let descriptor = NodeDescriptor {
        node_id: node.keypair.node_id().to_hex(),
        ..Default::default()
    };
    let executor = Arc::new(NoopExecutor {
        descriptor: descriptor.clone(),
    });
    start_peer_server_with(node, bind_options, handler, executor, descriptor, None).await
}

async fn start_peer_server_with(
    node: &TestNode,
    bind_options: IrohBindOptions,
    handler: Arc<dyn StorePathServePort>,
    executor: Arc<dyn CapabilityExecutorPort>,
    descriptor: NodeDescriptor,
    policy: Option<Arc<PolicySet>>,
) -> RunningServer {
    let transport =
        IrohTransport::bind_with_options(&node.config.transport.iroh, &node.keypair, bind_options)
            .await
            .unwrap();
    if node.config.transport.iroh.relay_mode == IrohRelayMode::Configured {
        transport.wait_online(Duration::from_secs(5)).await.unwrap();
    }
    let ticket = transport.ticket().unwrap().encode().unwrap();
    let state = tempfile::tempdir().unwrap();
    let identity_store = Arc::new(FileIdentityStateStore::for_state(state.path()));
    let anchors = node.config.peer_trust_anchors().unwrap();
    identity_store
        .save(&IdentityState {
            trust: TrustState::new(Some("acme".into()), Some("default".into()), &anchors),
            ..Default::default()
        })
        .unwrap();
    let assertions = Arc::new(PrivateApprovalStore::new(state.path()));
    let authority = Arc::new(PrivateAuthorityStore::new(state.path()));
    let platform = Arc::new(PrivatePlatformPolicyStore::new(state.path()));
    let service = Arc::new(
        RemoteSecurityService::new(
            identity_store,
            authority,
            assertions,
            platform,
            None,
            &node.config,
        )
        .unwrap(),
    );
    let security =
        RemoteSecurityService::protocol_context(service, Arc::new(RwLock::new(policy)), None, None);
    let server = NodeProtocolServer::start(
        transport.clone(),
        node.config.clone(),
        node.keypair.clone(),
        descriptor,
        executor,
        security,
        Some(handler),
    )
    .await
    .unwrap();
    RunningServer {
        transport,
        server,
        ticket,
        _state: state,
    }
}

async fn bind_client_transport(
    config: &NodeConfig,
    keypair: &NodeKeypair,
    options: IrohBindOptions,
) -> Arc<IrohTransport> {
    IrohTransport::bind_with_options(&config.transport.iroh, keypair, options)
        .await
        .unwrap()
}

fn ordered_keys(seed_a: u8, seed_b: u8) -> (NodeKeypair, NodeKeypair) {
    let a = NodeKeypair::from_secret_bytes([seed_a; 32]);
    let b = NodeKeypair::from_secret_bytes([seed_b; 32]);
    if a.node_id().to_hex() < b.node_id().to_hex() {
        (a, b)
    } else {
        (b, a)
    }
}

async fn shutdown(
    servers: Vec<RunningServer>,
    transports: Vec<Arc<IrohTransport>>,
    nodes: Vec<&TestNode>,
) {
    for server in servers {
        server.server.shutdown().await;
        let _ = server.transport.close().await;
    }
    for transport in transports {
        let _ = transport.close().await;
    }
    for node in nodes {
        let _ = node.service.ports().storage.cleanup_tmp().await;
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

fn availability_hint(
    node_id: NodeId,
    store_path: Option<&str>,
    tier: CacheTier,
    wave: Option<u32>,
    expires_in_secs: i64,
) -> CacheAvailabilityRecord {
    CacheAvailabilityRecord {
        node_id,
        namespace: CacheNamespace::default(),
        store_path: store_path.map(ToOwned::to_owned),
        manifest_hash: ArtifactHash::of_bytes(b"hint"),
        tier,
        expires_at: from_unix_secs((now().timestamp() + expires_in_secs).max(0) as u64),
        capacity_hint: Some(1024),
        authoritative: false,
        rollout_wave: wave,
        previous_generation: false,
    }
}

#[tokio::test]
async fn iroh_direct_tier0_fetch_authorization_and_zero_duplication() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([101; 32]);
    let target_key = NodeKeypair::from_secret_bytes([102; 32]);
    let outsider_key = NodeKeypair::from_secret_bytes([103; 32]);
    let source_id = source_key.node_id();
    let target_id = target_key.node_id();
    let outsider_id = outsider_key.node_id();

    let mut source_peers = BTreeMap::new();
    // Explicit namespace grant for the target peer only.
    source_peers.insert(
        "target".into(),
        peer_config(target_id, None, "cache.fetch", Some("default")),
    );
    // Trusted handshake peer without any cache namespace grant (default deny).
    source_peers.insert(
        "outsider".into(),
        peer_config(outsider_id, None, "cache.fetch", Some("other")),
    );
    let source_config = base_config(
        source_id,
        direct_transport(),
        &[
            "transport.iroh",
            "store.serve",
            "cache.fetch",
            "cache.peers",
        ],
        source_peers,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 2,
            ..Default::default()
        },
        CacheFetchConfig::default(),
    );
    let source = build_node(
        temp.path(),
        "direct-source",
        fixture.source_store.clone(),
        source_key,
        source_config,
        None,
    )
    .await;
    let source_server =
        start_peer_server(&source, IrohBindOptions::default(), source.peer.clone()).await;

    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "source".into(),
        peer_config(
            source_id,
            Some(&source_server.ticket),
            "store.serve",
            Some("default"),
        ),
    );
    let fetch = CacheFetchConfig {
        request_timeout_secs: 5,
        ..Default::default()
    };
    let target_config = base_config(
        target_id,
        direct_transport(),
        &["transport.iroh", "cache.fetch", "cache.peers"],
        target_peers,
        StoreServeConfig::default(),
        fetch,
    );
    let target_transport = bind_client_transport(
        &target_config,
        &target_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    let client = Arc::new(IrohStorePathCacheClient::new(
        target_config.clone(),
        Arc::new(target_key.clone()),
        target_transport.clone(),
        Duration::from_secs(5),
    ));
    let target = build_node(
        temp.path(),
        "direct-target",
        fixture.target_store.clone(),
        target_key.clone(),
        target_config,
        Some(client.clone()),
    )
    .await;

    let report = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert!(!report.already_present);
    assert_eq!(report.imported_paths.len(), 2);
    assert!(report.chunks_fetched >= 2, "{report:?}");
    assert_eq!(report.sources.len(), 1);
    assert_eq!(report.sources[0].tier, CacheTier::Tier0);
    assert_eq!(report.sources[0].node_id, Some(source_id));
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
        "Tier 0 fetch must not duplicate chunks into Tier 2 storage"
    );
    let target_path = fixture
        .target_store
        .join("nix")
        .join("store")
        .join(Path::new(&fixture.root).file_name().unwrap());
    assert!(target_path.is_file());
    let source_status = source
        .peer
        .peers(CachePeersRequest {
            namespace: CacheNamespace::default(),
        })
        .await
        .unwrap();
    assert!(source_status.metrics.peer.tier0_served_chunks >= 2);
    assert!(source_status.metrics.peer.tier0_served_bytes > 0);
    assert_eq!(source_status.tier0.gc_root_leases_active, 0);
    let target_metrics = target
        .service
        .ports()
        .index
        .metrics(&CacheNamespace::default())
        .await
        .unwrap();
    assert!(target_metrics.peer.fetches >= 1);
    assert!(target_metrics.peer.source_tier0_chunks >= 2);

    // Repeat fetch skips the local store entirely (no peer transfer).
    let second = target
        .peer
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
    assert!(second.local_store_skips >= 2);
    assert!(second.bytes_skipped_local > 0);

    // Unauthorized (trusted handshake but no namespace grant) peer is denied.
    let outsider_config = base_config(
        outsider_id,
        direct_transport(),
        &["transport.iroh", "cache.fetch"],
        BTreeMap::new(),
        StoreServeConfig::default(),
        CacheFetchConfig::default(),
    );
    let outsider_transport =
        bind_client_transport(&outsider_config, &outsider_key, IrohBindOptions::default()).await;
    let outsider_client = IrohStorePathCacheClient::new(
        outsider_config,
        Arc::new(outsider_key),
        outsider_transport.clone(),
        Duration::from_secs(5),
    );
    let candidate = nod_domain::ports::cache::CachePeerCandidate {
        name: "source".into(),
        node_id: source_id,
        endpoint: source_server.ticket.clone(),
        tier: CacheTier::Tier0,
        expires_at: None,
        max_concurrent_requests: 8,
        max_bytes_per_sec: 0,
        rollout_wave: None,
        previous_generation: false,
    };
    let denied = outsider_client
        .fetch_manifest(&candidate, &CacheNamespace::default(), &fixture.root)
        .await
        .unwrap_err();
    assert!(
        matches!(denied, NodError::Unauthorized { .. }),
        "got: {denied:?}"
    );
    let source_status = source
        .peer
        .peers(CachePeersRequest {
            namespace: CacheNamespace::default(),
        })
        .await
        .unwrap();
    assert!(source_status.metrics.peer.peer_denied >= 1);

    shutdown(
        vec![source_server],
        vec![target_transport, outsider_transport],
        vec![&source, &target],
    )
    .await;
}

#[tokio::test]
async fn iroh_offline_and_corrupt_peers_fall_back_to_good_tier0_source() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    // Scenario 1: the first-selected peer is offline; fallback succeeds.
    {
        let fixture = create_nix_fixture();
        let temp = tempfile::tempdir().unwrap();
        let target_key = NodeKeypair::from_secret_bytes([202; 32]);
        let (offline_key, good_key) = ordered_keys(203, 204);
        let target_id = target_key.node_id();
        let offline_id = offline_key.node_id();
        let good_id = good_key.node_id();

        let good_config = base_config(
            good_id,
            direct_transport(),
            &["transport.iroh", "store.serve", "cache.fetch"],
            BTreeMap::from([(
                "target".to_string(),
                peer_config(target_id, None, "cache.fetch", Some("default")),
            )]),
            StoreServeConfig {
                enabled: true,
                namespaces: vec!["default".into()],
                ..Default::default()
            },
            CacheFetchConfig::default(),
        );
        let good = build_node(
            temp.path(),
            "offline-good",
            fixture.source_store.clone(),
            good_key,
            good_config,
            None,
        )
        .await;
        let good_server =
            start_peer_server(&good, IrohBindOptions::default(), good.peer.clone()).await;

        // Bind then close the offline peer endpoint so its ticket is real but
        // unreachable.
        let offline_config = base_config(
            offline_id,
            direct_transport(),
            &["transport.iroh", "store.serve"],
            BTreeMap::new(),
            StoreServeConfig::default(),
            CacheFetchConfig::default(),
        );
        let offline_transport =
            bind_client_transport(&offline_config, &offline_key, IrohBindOptions::default()).await;
        let offline_ticket = offline_transport.ticket().unwrap().encode().unwrap();
        let _ = offline_transport.close().await;

        let mut target_peers = BTreeMap::new();
        target_peers.insert(
            "offline".into(),
            peer_config(
                offline_id,
                Some(&offline_ticket),
                "store.serve",
                Some("default"),
            ),
        );
        target_peers.insert(
            "good".into(),
            peer_config(
                good_id,
                Some(&good_server.ticket),
                "store.serve",
                Some("default"),
            ),
        );
        let fetch = CacheFetchConfig {
            request_timeout_secs: 2,
            ..Default::default()
        };
        let target_config = base_config(
            target_id,
            direct_transport(),
            &["transport.iroh", "cache.fetch"],
            target_peers,
            StoreServeConfig::default(),
            fetch,
        );
        let target_transport = bind_client_transport(
            &target_config,
            &target_key,
            IrohBindOptions {
                connect_timeout: Some(Duration::from_millis(400)),
                ..Default::default()
            },
        )
        .await;
        let client = Arc::new(IrohStorePathCacheClient::new(
            target_config.clone(),
            Arc::new(target_key.clone()),
            target_transport.clone(),
            Duration::from_secs(2),
        ));
        let target = build_node(
            temp.path(),
            "offline-target",
            fixture.target_store.clone(),
            target_key,
            target_config,
            Some(client),
        )
        .await;
        let report = target
            .peer
            .fetch(CacheFetchRequest {
                namespace: CacheNamespace::default(),
                store_path: fixture.root.clone(),
                closure: true,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap();
        assert_eq!(report.imported_paths.len(), 2, "{report:?}");
        assert_eq!(report.sources.len(), 1);
        assert_eq!(report.sources[0].tier, CacheTier::Tier0);
        assert_eq!(report.sources[0].node_id, Some(good_id));
        let metrics = target
            .service
            .ports()
            .index
            .metrics(&CacheNamespace::default())
            .await
            .unwrap();
        assert!(metrics.peer.peer_failures >= 1, "{:?}", metrics.peer);
        assert!(metrics.peer.peer_fallbacks >= 1, "{:?}", metrics.peer);
        shutdown(
            vec![good_server],
            vec![target_transport],
            vec![&good, &target],
        )
        .await;
    }

    // Scenario 2: the first-selected peer returns corrupt chunk bytes; the
    // client rejects it, quarantines the source and falls back to the good peer.
    {
        let fixture = create_nix_fixture();
        let temp = tempfile::tempdir().unwrap();
        let target_key = NodeKeypair::from_secret_bytes([212; 32]);
        let (corrupt_key, good_key) = ordered_keys(213, 214);
        let target_id = target_key.node_id();
        let corrupt_id = corrupt_key.node_id();
        let good_id = good_key.node_id();
        let good_config = base_config(
            good_id,
            direct_transport(),
            &["transport.iroh", "store.serve", "cache.fetch"],
            BTreeMap::from([(
                "target".to_string(),
                peer_config(target_id, None, "cache.fetch", Some("default")),
            )]),
            StoreServeConfig {
                enabled: true,
                namespaces: vec!["default".into()],
                ..Default::default()
            },
            CacheFetchConfig::default(),
        );
        let good = build_node(
            temp.path(),
            "corrupt-good",
            fixture.source_store.clone(),
            good_key,
            good_config,
            None,
        )
        .await;
        let good_server =
            start_peer_server(&good, IrohBindOptions::default(), good.peer.clone()).await;
        let corrupt_config = base_config(
            corrupt_id,
            direct_transport(),
            &["transport.iroh", "store.serve", "cache.fetch"],
            BTreeMap::from([(
                "target".to_string(),
                peer_config(target_id, None, "cache.fetch", Some("default")),
            )]),
            StoreServeConfig {
                enabled: true,
                namespaces: vec!["default".into()],
                ..Default::default()
            },
            CacheFetchConfig::default(),
        );
        let corrupt = build_node(
            temp.path(),
            "corrupt-source",
            fixture.source_store.clone(),
            corrupt_key,
            corrupt_config,
            None,
        )
        .await;
        let corrupt_handler: Arc<dyn StorePathServePort> = Arc::new(CorruptServe {
            inner: corrupt.peer.clone(),
        });
        let corrupt_server =
            start_peer_server(&corrupt, IrohBindOptions::default(), corrupt_handler).await;
        let mut target_peers = BTreeMap::new();
        target_peers.insert(
            "corrupt".into(),
            peer_config(
                corrupt_id,
                Some(&corrupt_server.ticket),
                "store.serve",
                Some("default"),
            ),
        );
        target_peers.insert(
            "good".into(),
            peer_config(
                good_id,
                Some(&good_server.ticket),
                "store.serve",
                Some("default"),
            ),
        );
        let fetch = CacheFetchConfig {
            request_timeout_secs: 5,
            ..Default::default()
        };
        let target_config = base_config(
            target_id,
            direct_transport(),
            &["transport.iroh", "cache.fetch"],
            target_peers,
            StoreServeConfig::default(),
            fetch,
        );
        let target_transport = bind_client_transport(
            &target_config,
            &target_key,
            IrohBindOptions {
                connect_timeout: Some(Duration::from_secs(2)),
                ..Default::default()
            },
        )
        .await;
        let client = Arc::new(IrohStorePathCacheClient::new(
            target_config.clone(),
            Arc::new(target_key.clone()),
            target_transport.clone(),
            Duration::from_secs(5),
        ));
        let target = build_node(
            temp.path(),
            "corrupt-target",
            fixture.target_store.clone(),
            target_key,
            target_config,
            Some(client),
        )
        .await;
        let report = target
            .peer
            .fetch(CacheFetchRequest {
                namespace: CacheNamespace::default(),
                store_path: fixture.root.clone(),
                closure: true,
                context: CacheOperationContext::default(),
            })
            .await
            .unwrap();
        assert_eq!(report.imported_paths.len(), 2, "{report:?}");
        assert_eq!(report.sources.len(), 1);
        assert_eq!(report.sources[0].node_id, Some(good_id));
        let metrics = target
            .service
            .ports()
            .index
            .metrics(&CacheNamespace::default())
            .await
            .unwrap();
        assert!(metrics.peer.corrupt_chunks >= 1, "{:?}", metrics.peer);
        assert!(metrics.peer.peer_fallbacks >= 1, "{:?}", metrics.peer);
        assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
        shutdown(
            vec![good_server, corrupt_server],
            vec![target_transport],
            vec![&good, &corrupt, &target],
        )
        .await;
    }
}

struct LocalRelay {
    server: Option<RelayServer>,
    url: String,
    cert_der: Vec<u8>,
}

impl LocalRelay {
    async fn spawn() -> Self {
        let (certs, server_config) =
            iroh_relay::server::testing::self_signed_tls_certs_and_config();
        let cert_der = certs.first().expect("relay certificate").to_vec();
        let tls = TlsConfig::new(
            (Ipv4Addr::LOCALHOST, 0),
            CertConfig::Manual { server_config },
        );
        let mut relay = RelayServerConfig::new((Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(tls);
        relay.key_cache_capacity = Some(1024);
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        config.quic = None;
        let server = RelayServer::spawn(config).await.expect("spawn local relay");
        let url = server.https_url().expect("local relay url").to_string();
        Self {
            server: Some(server),
            url,
            cert_der,
        }
    }

    async fn shutdown(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = server.shutdown().await;
        }
    }
}

#[tokio::test]
async fn iroh_local_relay_tier0_fetch_works_without_direct_path() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let mut relay = LocalRelay::spawn().await;
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([221; 32]);
    let target_key = NodeKeypair::from_secret_bytes([222; 32]);
    let source_id = source_key.node_id();
    let target_id = target_key.node_id();
    let source_config = base_config(
        source_id,
        relay_transport(&relay.url),
        &["transport.iroh", "store.serve", "cache.fetch"],
        BTreeMap::from([(
            "target".to_string(),
            peer_config(target_id, None, "cache.fetch", Some("default")),
        )]),
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheFetchConfig::default(),
    );
    let source = build_node(
        temp.path(),
        "relay-source",
        fixture.source_store.clone(),
        source_key,
        source_config,
        None,
    )
    .await;
    let source_bind = IrohBindOptions {
        extra_tls_roots: vec![relay.cert_der.clone()],
        relay_only: true,
        connect_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let source_server = start_peer_server(&source, source_bind, source.peer.clone()).await;

    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "source".into(),
        peer_config(
            source_id,
            Some(&source_server.ticket),
            "store.serve",
            Some("default"),
        ),
    );
    let fetch = CacheFetchConfig {
        request_timeout_secs: 8,
        ..Default::default()
    };
    let target_config = base_config(
        target_id,
        relay_transport(&relay.url),
        &["transport.iroh", "cache.fetch"],
        target_peers,
        StoreServeConfig::default(),
        fetch,
    );
    let target_transport = bind_client_transport(
        &target_config,
        &target_key,
        IrohBindOptions {
            extra_tls_roots: vec![relay.cert_der.clone()],
            relay_only: true,
            connect_timeout: Some(Duration::from_secs(5)),
            ..Default::default()
        },
    )
    .await;
    target_transport
        .wait_online(Duration::from_secs(5))
        .await
        .unwrap();
    let client = Arc::new(IrohStorePathCacheClient::new(
        target_config.clone(),
        Arc::new(target_key.clone()),
        target_transport.clone(),
        Duration::from_secs(8),
    ));
    let target = build_node(
        temp.path(),
        "relay-target",
        fixture.target_store.clone(),
        target_key,
        target_config,
        Some(client),
    )
    .await;
    let report = target
        .peer
        .fetch(CacheFetchRequest {
            namespace: CacheNamespace::default(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(report.imported_paths.len(), 2, "{report:?}");
    assert_eq!(report.sources[0].tier, CacheTier::Tier0);
    assert_eq!(report.sources[0].node_id, Some(source_id));
    assert_eq!(target.staging.stats().await.unwrap().used_bytes, 0);
    shutdown(
        vec![source_server],
        vec![target_transport],
        vec![&source, &target],
    )
    .await;
    relay.shutdown().await;
}

struct CorruptServe {
    inner: Arc<CachePeerService>,
}

#[async_trait]
impl StorePathServePort for CorruptServe {
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, nod_domain::store_path::StorePathError> {
        self.inner.closure_page(peer, request).await
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn SharedManifestStream>, nod_domain::store_path::StorePathError> {
        self.inner.manifest_stream(peer, request).await
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn SharedChunkStream>, nod_domain::store_path::StorePathError> {
        let inner = self.inner.chunks(peer, request).await?;
        Ok(Box::new(CorruptChunkStream {
            inner,
            corrupted: false,
        }))
    }
}

struct CorruptChunkStream {
    inner: Box<dyn SharedChunkStream>,
    corrupted: bool,
}

#[async_trait]
impl SharedChunkStream for CorruptChunkStream {
    async fn next_chunk(
        &mut self,
    ) -> Result<Option<SharedChunkData>, nod_domain::store_path::StorePathError> {
        let mut chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = chunk.as_mut() {
            if !self.corrupted && !chunk.data.is_empty() {
                chunk.data[0] ^= 0xff;
                self.corrupted = true;
            }
        }
        Ok(chunk)
    }

    async fn close(&mut self) -> Result<(), nod_domain::store_path::StorePathError> {
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

#[tokio::test]
async fn iroh_tier1b_prefetch_serves_without_import_and_wave_hints_prefer_earlier_peer() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let source_key = NodeKeypair::from_secret_bytes([201; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([202; 32]);
    let target_key = NodeKeypair::from_secret_bytes([203; 32]);
    let wave_target_key = NodeKeypair::from_secret_bytes([204; 32]);
    let outsider_key = NodeKeypair::from_secret_bytes([205; 32]);
    let source_id = source_key.node_id();
    let cache_id = cache_key.node_id();
    let target_id = target_key.node_id();
    let wave_target_id = wave_target_key.node_id();
    let namespace = CacheNamespace::default();

    let mut source_peers = BTreeMap::new();
    source_peers.insert(
        "cache".into(),
        peer_config(cache_id, None, "store.serve", Some("default")),
    );
    source_peers.insert(
        "wave-target".into(),
        peer_config(wave_target_id, None, "cache.fetch", Some("default")),
    );
    let source_config = base_config(
        source_id,
        direct_transport(),
        &[
            "transport.iroh",
            "store.serve",
            "cache.fetch",
            "cache.peers",
        ],
        source_peers,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            max_concurrent_exports: 2,
            ..Default::default()
        },
        CacheFetchConfig::default(),
    );
    let source_store = fixture.source_store.clone();
    let source = build_node(
        temp.path(),
        "tier1b-source",
        source_store,
        source_key,
        source_config,
        None,
    )
    .await;
    let source_server =
        start_peer_server(&source, IrohBindOptions::default(), source.peer.clone()).await;

    let mut cache_config = base_config(
        cache_id,
        direct_transport(),
        &[
            "transport.iroh",
            "cache.fetch",
            "cache.peers",
            "cache.peer",
            "cache.prefetch",
        ],
        BTreeMap::from([
            (
                "source".to_string(),
                peer_config(
                    source_id,
                    Some(&source_server.ticket),
                    "store.serve",
                    Some("default"),
                ),
            ),
            (
                "target".to_string(),
                peer_config(target_id, None, "cache.fetch", Some("default")),
            ),
            // Handshake-trusted peer with no cache namespace grant (default deny).
            (
                "outsider".to_string(),
                peer_config(outsider_key.node_id(), None, "cache.fetch", None),
            ),
        ]),
        StoreServeConfig::default(),
        CacheFetchConfig {
            request_timeout_secs: 5,
            availability_ttl_secs: 60,
            ..Default::default()
        },
    );
    cache_config.cache.peer = CachePeerCacheConfig {
        enabled: true,
        max_bytes: 65536,
        namespaces: vec!["default".into()],
        ttl_secs: 3600,
        ..Default::default()
    };
    cache_config.cache.prefetch = CachePrefetchConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        allow_store: false,
        allow_tier1b: true,
        max_paths: 8,
    };
    let cache_client_transport = bind_client_transport(
        &cache_config,
        &cache_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    let cache_client = Arc::new(IrohStorePathCacheClient::new(
        cache_config.clone(),
        Arc::new(cache_key.clone()),
        cache_client_transport.clone(),
        Duration::from_secs(5),
    ));
    let empty_cache_store = temp.path().join("cache-node-store");
    std::fs::create_dir_all(&empty_cache_store).unwrap();
    let cache_node = build_node(
        temp.path(),
        "tier1b-cache",
        empty_cache_store.clone(),
        cache_key,
        cache_config,
        Some(cache_client.clone()),
    )
    .await;
    let cache_server = start_peer_server(
        &cache_node,
        IrohBindOptions::default(),
        cache_node.peer.clone(),
    )
    .await;

    let prefetched = cache_node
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
    assert!(prefetched.manifests >= 2, "{prefetched:?}");
    assert!(prefetched.chunks_admitted > 0, "{prefetched:?}");
    assert!(prefetched.imported_paths.is_empty());
    assert!(!cache_node
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
    let cache_status = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(cache_status.tier1b.enabled);
    assert!(cache_status.tier1b.manifests >= 2);
    assert!(cache_status.tier1b.used_bytes > 0);
    assert_eq!(cache_node.staging.stats().await.unwrap().used_bytes, 0);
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
        0
    );

    let mut target_peers = BTreeMap::new();
    target_peers.insert(
        "cache".into(),
        peer_config(
            cache_id,
            Some(&cache_server.ticket),
            "cache.peer",
            Some("default"),
        ),
    );
    let target_config = base_config(
        target_id,
        direct_transport(),
        &["transport.iroh", "cache.fetch", "cache.peers"],
        target_peers,
        StoreServeConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            request_timeout_secs: 5,
            ..Default::default()
        },
    );
    let target_client_transport = bind_client_transport(
        &target_config,
        &target_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    let target_client = Arc::new(IrohStorePathCacheClient::new(
        target_config.clone(),
        Arc::new(target_key.clone()),
        target_client_transport.clone(),
        Duration::from_secs(5),
    ));
    let target = build_node(
        temp.path(),
        "tier1b-target",
        fixture.target_store.clone(),
        target_key,
        target_config,
        Some(target_client.clone()),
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
    assert_eq!(fetched.sources.len(), 1, "{:?}", fetched.sources);
    assert_eq!(fetched.sources[0].tier, CacheTier::Tier1b);
    assert_eq!(fetched.sources[0].node_id, Some(cache_id));
    let served = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(served.metrics.peer.tier1b_served_chunks > 0);
    assert!(served.metrics.peer.tier1b_served_bytes > 0);
    assert!(!cache_node
        .nix_export
        .has_store_path(&fixture.root)
        .await
        .unwrap());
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

    // Earlier-wave Tier 0 preference over real Iroh using TTL-bound hints.
    let wave_hints = StaticHints::new(vec![availability_hint(
        source_id,
        Some(&fixture.root),
        CacheTier::Tier0,
        Some(1),
        300,
    )]);
    let mut wave_peers = BTreeMap::new();
    wave_peers.insert(
        "source".into(),
        peer_config(
            source_id,
            Some(&source_server.ticket),
            "store.serve",
            Some("default"),
        ),
    );
    let mut wave_config = base_config(
        wave_target_id,
        direct_transport(),
        &["transport.iroh", "cache.fetch", "cache.peers"],
        wave_peers,
        StoreServeConfig::default(),
        CacheFetchConfig {
            max_parallel_sources: 1,
            request_timeout_secs: 5,
            availability_ttl_secs: 60,
            ..Default::default()
        },
    );
    wave_config.cache.seeding = CacheSeedingConfig {
        wave_preference: true,
        rollout_wave: Some(2),
        rollback: false,
        ..Default::default()
    };
    let wave_client_transport = bind_client_transport(
        &wave_config,
        &wave_target_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    let wave_client = Arc::new(IrohStorePathCacheClient::new(
        wave_config.clone(),
        Arc::new(wave_target_key.clone()),
        wave_client_transport.clone(),
        Duration::from_secs(5),
    ));
    let wave_store = temp.path().join("wave-target-store");
    std::fs::create_dir_all(&wave_store).unwrap();
    let wave_target = build_node_ext(
        temp.path(),
        "wave-target",
        wave_store,
        wave_target_key,
        wave_config,
        Some(wave_client.clone()),
        Some(wave_hints.clone()),
        None,
    )
    .await;
    let wave_fetch = wave_target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    assert_eq!(wave_fetch.sources.len(), 1);
    assert_eq!(wave_fetch.sources[0].tier, CacheTier::Tier0);
    assert_eq!(wave_fetch.sources[0].node_id, Some(source_id));
    let wave_status = wave_target.peer.status(&namespace, None).await.unwrap();
    assert!(wave_status.seeding.wave_seeding_hits > 0);
    assert_eq!(wave_status.seeding.wave_seeding_misses, 0);
    assert!(wave_hints.published().iter().any(|record| {
        record.node_id == wave_target_id
            && record.tier == CacheTier::Tier0
            && record.rollout_wave == Some(2)
    }));

    // Outsider is default-denied for the Tier 1b manifest stream.
    let outsider_config = base_config(
        outsider_key.node_id(),
        direct_transport(),
        &["transport.iroh", "cache.fetch"],
        BTreeMap::new(),
        StoreServeConfig::default(),
        CacheFetchConfig::default(),
    );
    let outsider_transport =
        bind_client_transport(&outsider_config, &outsider_key, IrohBindOptions::default()).await;
    let outsider_client = IrohStorePathCacheClient::new(
        outsider_config,
        Arc::new(outsider_key.clone()),
        outsider_transport.clone(),
        Duration::from_secs(5),
    );
    let candidate = nod_domain::ports::cache::CachePeerCandidate {
        name: "cache".into(),
        node_id: cache_id,
        endpoint: cache_server.ticket.clone(),
        tier: CacheTier::Tier1b,
        expires_at: None,
        max_concurrent_requests: 8,
        max_bytes_per_sec: 0,
        rollout_wave: Some(1),
        previous_generation: false,
    };
    let denied = outsider_client
        .fetch_manifest(&candidate, &namespace, &fixture.root)
        .await
        .unwrap_err();
    assert!(
        matches!(denied, NodError::Unauthorized { .. }),
        "got: {denied:?}"
    );
    let cache_after = cache_node.peer.status(&namespace, None).await.unwrap();
    assert!(cache_after.metrics.peer.peer_denied >= 1);

    shutdown(
        vec![source_server, cache_server],
        vec![
            cache_client_transport,
            target_client_transport,
            wave_client_transport,
            outsider_transport,
        ],
        vec![&source, &cache_node, &target, &wave_target],
    )
    .await;
}

#[tokio::test]
#[ignore]
async fn benchmark_direct_vs_local_relay_tier0_fetch() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let mut relay = LocalRelay::spawn().await;
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let namespace = CacheNamespace::default();

    let direct_source_key = NodeKeypair::from_secret_bytes([231; 32]);
    let direct_target_key = NodeKeypair::from_secret_bytes([232; 32]);
    let relay_source_key = NodeKeypair::from_secret_bytes([233; 32]);
    let relay_target_key = NodeKeypair::from_secret_bytes([234; 32]);

    let direct_source = build_node(
        temp.path(),
        "bench-direct-source",
        fixture.source_store.clone(),
        direct_source_key.clone(),
        base_config(
            direct_source_key.node_id(),
            direct_transport(),
            &["transport.iroh", "store.serve", "cache.fetch"],
            BTreeMap::from([(
                "target".to_string(),
                peer_config(
                    direct_target_key.node_id(),
                    None,
                    "cache.fetch",
                    Some("default"),
                ),
            )]),
            StoreServeConfig {
                enabled: true,
                namespaces: vec!["default".into()],
                ..Default::default()
            },
            CacheFetchConfig::default(),
        ),
        None,
    )
    .await;
    let direct_server = start_peer_server(
        &direct_source,
        IrohBindOptions::default(),
        direct_source.peer.clone(),
    )
    .await;
    let direct_target_config = base_config(
        direct_target_key.node_id(),
        direct_transport(),
        &["transport.iroh", "cache.fetch"],
        BTreeMap::from([(
            "source".to_string(),
            peer_config(
                direct_source_key.node_id(),
                Some(&direct_server.ticket),
                "store.serve",
                Some("default"),
            ),
        )]),
        StoreServeConfig::default(),
        CacheFetchConfig {
            request_timeout_secs: 8,
            ..Default::default()
        },
    );
    let direct_target_transport = bind_client_transport(
        &direct_target_config,
        &direct_target_key,
        IrohBindOptions::default(),
    )
    .await;
    let direct_client = Arc::new(IrohStorePathCacheClient::new(
        direct_target_config.clone(),
        Arc::new(direct_target_key.clone()),
        direct_target_transport.clone(),
        Duration::from_secs(8),
    ));
    let direct_target = build_node(
        temp.path(),
        "bench-direct-target",
        fixture.target_store.clone(),
        direct_target_key,
        direct_target_config,
        Some(direct_client),
    )
    .await;

    let relay_source = build_node(
        temp.path(),
        "bench-relay-source",
        fixture.source_store.clone(),
        relay_source_key.clone(),
        base_config(
            relay_source_key.node_id(),
            relay_transport(&relay.url),
            &["transport.iroh", "store.serve", "cache.fetch"],
            BTreeMap::from([(
                "target".to_string(),
                peer_config(
                    relay_target_key.node_id(),
                    None,
                    "cache.fetch",
                    Some("default"),
                ),
            )]),
            StoreServeConfig {
                enabled: true,
                namespaces: vec!["default".into()],
                ..Default::default()
            },
            CacheFetchConfig::default(),
        ),
        None,
    )
    .await;
    let relay_source_bind = IrohBindOptions {
        extra_tls_roots: vec![relay.cert_der.clone()],
        relay_only: true,
        connect_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let relay_server =
        start_peer_server(&relay_source, relay_source_bind, relay_source.peer.clone()).await;
    let relay_target_config = base_config(
        relay_target_key.node_id(),
        relay_transport(&relay.url),
        &["transport.iroh", "cache.fetch"],
        BTreeMap::from([(
            "source".to_string(),
            peer_config(
                relay_source_key.node_id(),
                Some(&relay_server.ticket),
                "store.serve",
                Some("default"),
            ),
        )]),
        StoreServeConfig::default(),
        CacheFetchConfig {
            request_timeout_secs: 8,
            ..Default::default()
        },
    );
    let relay_target_bind = IrohBindOptions {
        extra_tls_roots: vec![relay.cert_der.clone()],
        relay_only: true,
        connect_timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let relay_target_transport =
        bind_client_transport(&relay_target_config, &relay_target_key, relay_target_bind).await;
    relay_target_transport
        .wait_online(Duration::from_secs(5))
        .await
        .unwrap();
    let relay_client = Arc::new(IrohStorePathCacheClient::new(
        relay_target_config.clone(),
        Arc::new(relay_target_key.clone()),
        relay_target_transport.clone(),
        Duration::from_secs(8),
    ));
    let relay_target_store = temp.path().join("bench-relay-target-store");
    std::fs::create_dir_all(&relay_target_store).unwrap();
    let relay_target = build_node(
        temp.path(),
        "bench-relay-target",
        relay_target_store,
        relay_target_key,
        relay_target_config,
        Some(relay_client),
    )
    .await;

    let direct_started = std::time::Instant::now();
    let direct_report = direct_target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let direct_ms = direct_started.elapsed().as_secs_f64() * 1000.0;
    let relay_started = std::time::Instant::now();
    let relay_report = relay_target
        .peer
        .fetch(CacheFetchRequest {
            namespace: namespace.clone(),
            store_path: fixture.root.clone(),
            closure: true,
            context: CacheOperationContext::default(),
        })
        .await
        .unwrap();
    let relay_ms = relay_started.elapsed().as_secs_f64() * 1000.0;
    println!(
        "BENCH direct_iroh_tier0_fetch_ms={direct_ms:.2} relay_iroh_tier0_fetch_ms={relay_ms:.2} direct_chunks={} relay_chunks={} direct_source={:?} relay_source={:?}",
        direct_report.chunks_fetched,
        relay_report.chunks_fetched,
        direct_report.sources[0].tier,
        relay_report.sources[0].tier,
    );
    assert_eq!(direct_report.sources[0].tier, CacheTier::Tier0);
    assert_eq!(relay_report.sources[0].tier, CacheTier::Tier0);

    shutdown(
        vec![direct_server, relay_server],
        vec![direct_target_transport, relay_target_transport],
        vec![&direct_source, &direct_target, &relay_source, &relay_target],
    )
    .await;
    relay.shutdown().await;
}

struct TestBuildExecutor {
    root: String,
    calls: Arc<AtomicUsize>,
    descriptor: NodeDescriptor,
}

#[async_trait]
impl CapabilityExecutorPort for TestBuildExecutor {
    async fn execute_capability(
        &self,
        request: CapabilityRequest,
        _progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if request.capability.as_str() != "exec.build" {
            return Err(NodError::capability(
                "capability.unavailable",
                "test builder only handles exec.build",
            ));
        }
        let target = request
            .arguments
            .get("requests")
            .and_then(|value| value.as_array())
            .and_then(|requests| requests.first())
            .and_then(|entry| entry.get("target"))
            .and_then(|value| value.as_str())
            .unwrap_or("cache-build-through");
        Ok(CapabilityResult {
            result: serde_json::json!({
                "results": [{
                    "target": target,
                    "ok": true,
                    "closure": self.root,
                }]
            }),
            duration_ms: Some(0),
        })
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

struct DeriverOverrideServe {
    inner: Arc<CachePeerService>,
    keypair: NodeKeypair,
    root: String,
    deriver: String,
    original_hashes: Mutex<BTreeMap<String, ArtifactHash>>,
}

fn manifest_header_for(
    request_id: &str,
    scope: StorePathScope,
    manifest: &StorePathManifest,
    tier: Option<CacheTier>,
) -> Result<StorePathManifestHeader, NodError> {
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
        manifest_hash: manifest.manifest_hash().map_err(NodError::from)?,
        signature: manifest.signature,
        chunk_count: manifest.chunks.len() as u64,
        tier,
    })
}

struct TestManifestStream {
    header: StorePathManifestHeader,
    manifest: StorePathManifest,
    next_index: usize,
    completed: bool,
    closed: bool,
}

#[async_trait]
impl SharedManifestStream for TestManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(
        &mut self,
    ) -> Result<Option<StorePathManifestChunkPage>, nod_domain::store_path::StorePathError> {
        if self.closed || self.completed {
            return Ok(None);
        }
        let total = self.manifest.chunks.len();
        if self.next_index >= total {
            self.completed = true;
            return Ok(None);
        }
        let end = (self.next_index + 1024).min(total);
        let page = StorePathManifestChunkPage {
            request_id: self.header.request_id.clone(),
            scope: self.header.scope.clone(),
            store_path: self.header.store_path.clone(),
            manifest_hash: self.header.manifest_hash,
            page_index: (self.next_index / 1024) as u64,
            chunks: self.manifest.chunks[self.next_index..end].to_vec(),
            complete: end == total,
        };
        self.next_index = end;
        if page.complete {
            self.completed = true;
        }
        Ok(Some(page))
    }

    async fn close(&mut self) -> Result<(), nod_domain::store_path::StorePathError> {
        self.closed = true;
        Ok(())
    }
}

struct CacheToSharedStream {
    inner: Box<dyn CachePeerChunkStream>,
    scope: StorePathScope,
    request_id: String,
    store_path: String,
    manifest_hash: ArtifactHash,
    closed: bool,
}

#[async_trait]
impl SharedChunkStream for CacheToSharedStream {
    async fn next_chunk(
        &mut self,
    ) -> Result<Option<SharedChunkData>, nod_domain::store_path::StorePathError> {
        if self.closed {
            return Ok(None);
        }
        let Some(chunk) = self.inner.next_chunk().await.map_err(|error| {
            nod_domain::store_path::StorePathError::Unavailable(error.to_string())
        })?
        else {
            return Ok(None);
        };
        Ok(Some(SharedChunkData {
            request_id: self.request_id.clone(),
            scope: self.scope.clone(),
            store_path: self.store_path.clone(),
            manifest_hash: self.manifest_hash,
            chunk_index: chunk.chunk_index,
            content_hash: chunk.content_hash,
            raw_len: chunk.raw_len,
            data: chunk.data,
        }))
    }

    async fn close(&mut self) -> Result<(), nod_domain::store_path::StorePathError> {
        self.closed = true;
        self.inner
            .close()
            .await
            .map_err(|error| nod_domain::store_path::StorePathError::Unavailable(error.to_string()))
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

#[async_trait]
impl StorePathServePort for DeriverOverrideServe {
    async fn closure_page(
        &self,
        peer: NodeId,
        request: StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, nod_domain::store_path::StorePathError> {
        self.inner.closure_page(peer, request).await
    }

    async fn manifest_stream(
        &self,
        peer: NodeId,
        request: StorePathManifestRequest,
    ) -> Result<Box<dyn SharedManifestStream>, nod_domain::store_path::StorePathError> {
        let StorePathScope::Cache { namespace } = &request.scope else {
            return Err(nod_domain::store_path::StorePathError::Denied(
                "test cache wrapper only serves cache scope".into(),
            ));
        };
        let mut data = self
            .inner
            .peer_manifest(
                peer,
                CachePeerManifestQuery {
                    request_id: request.request_id.clone(),
                    namespace: namespace.clone(),
                    store_path: request.store_path.clone(),
                    deriver: request.deriver_hint.clone(),
                },
            )
            .await
            .map_err(|error| {
                nod_domain::store_path::StorePathError::Unavailable(error.to_string())
            })?;
        if data.store_path == self.root && data.manifest.deriver.is_none() {
            let original = data.manifest_hash;
            data.manifest.deriver = Some(self.deriver.clone());
            data.manifest.signature = None;
            data.manifest.sign(&self.keypair).map_err(|error| {
                nod_domain::store_path::StorePathError::TrustSignature(error.to_string())
            })?;
            data.manifest_hash = data.manifest.manifest_hash().map_err(|error| {
                nod_domain::store_path::StorePathError::Invalid(error.to_string())
            })?;
            self.original_hashes
                .lock()
                .unwrap()
                .insert(data.store_path.clone(), original);
        }
        let header = manifest_header_for(
            &request.request_id,
            request.scope.clone(),
            &data.manifest,
            Some(data.tier),
        )
        .map_err(|error| nod_domain::store_path::StorePathError::Invalid(error.to_string()))?;
        Ok(Box::new(TestManifestStream {
            header,
            manifest: data.manifest,
            next_index: 0,
            completed: false,
            closed: false,
        }))
    }

    async fn chunks(
        &self,
        peer: NodeId,
        request: StorePathChunkRequest,
    ) -> Result<Box<dyn SharedChunkStream>, nod_domain::store_path::StorePathError> {
        let namespace = match &request.scope {
            StorePathScope::Cache { namespace } => namespace.clone(),
            StorePathScope::Core => {
                return Err(nod_domain::store_path::StorePathError::Denied(
                    "test cache wrapper only serves cache scope".into(),
                ))
            }
        };
        let requested_hash = request.manifest_hash;
        let original = self
            .original_hashes
            .lock()
            .unwrap()
            .get(&request.store_path)
            .copied();
        let manifest_hash = original.unwrap_or(requested_hash);
        let inner = self
            .inner
            .peer_chunks(
                peer,
                CachePeerChunkQuery {
                    request_id: request.request_id.clone(),
                    namespace: namespace.clone(),
                    store_path: request.store_path.clone(),
                    manifest_hash,
                    chunks: request.chunks.clone(),
                },
            )
            .await
            .map_err(|error| {
                nod_domain::store_path::StorePathError::Unavailable(error.to_string())
            })?;
        Ok(Box::new(CacheToSharedStream {
            inner,
            scope: request.scope,
            request_id: request.request_id,
            store_path: request.store_path,
            manifest_hash: requested_hash,
            closed: false,
        }))
    }
}

#[tokio::test]
async fn iroh_build_through_executes_capability_fetches_output_and_rejects_untrusted_builder() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_nix_fixture();
    let temp = tempfile::tempdir().unwrap();
    let namespace = CacheNamespace::default();
    let builder_key = NodeKeypair::from_secret_bytes([241; 32]);
    let cache_key = NodeKeypair::from_secret_bytes([242; 32]);
    let target_key = NodeKeypair::from_secret_bytes([243; 32]);
    let builder_id = builder_key.node_id();
    let cache_id = cache_key.node_id();
    let target_id = target_key.node_id();
    let fake_deriver = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-iroh-built.drv".to_string();

    let mut builder_peers = BTreeMap::new();
    builder_peers.insert(
        "cache".into(),
        peer_config(cache_id, None, "cache.fetch", Some("default")),
    );
    let builder_config = base_config(
        builder_id,
        direct_transport(),
        &[
            "transport.iroh",
            "exec.build",
            "store.serve",
            "cache.fetch",
            "cache.peers",
        ],
        builder_peers,
        StoreServeConfig {
            enabled: true,
            namespaces: vec!["default".into()],
            ..Default::default()
        },
        CacheFetchConfig::default(),
    );
    let builder = build_node(
        temp.path(),
        "iroh-build-builder",
        fixture.source_store.clone(),
        builder_key.clone(),
        builder_config,
        None,
    )
    .await;
    let calls = Arc::new(AtomicUsize::new(0));
    let builder_descriptor = advertised_descriptor(&builder);
    let builder_executor = Arc::new(TestBuildExecutor {
        root: fixture.root.clone(),
        calls: calls.clone(),
        descriptor: builder_descriptor.clone(),
    });
    let builder_handler: Arc<dyn StorePathServePort> = Arc::new(DeriverOverrideServe {
        inner: builder.peer.clone(),
        keypair: builder_key.clone(),
        root: fixture.root.clone(),
        deriver: fake_deriver.clone(),
        original_hashes: Mutex::new(BTreeMap::new()),
    });
    let policy = Arc::new(PolicySet::from_document(
        PolicyDocument::from_toml_str(&format!(
            "version = 1\ndefault = \"deny\"\n[[rules]]\nid = \"build\"\nactors = [\"node:{}\" ]\ncapabilities = [\"exec.build\"]\neffect = \"allow\"\n",
            cache_id.to_hex()
        ))
        .unwrap(),
    ));
    let builder_server = start_peer_server_with(
        &builder,
        IrohBindOptions::default(),
        builder_handler,
        builder_executor,
        builder_descriptor,
        Some(policy),
    )
    .await;

    let mut cache_peers = BTreeMap::new();
    cache_peers.insert(
        "target".into(),
        peer_config(target_id, None, "cache.fetch", Some("default")),
    );
    let mut cache_config = base_config(
        cache_id,
        direct_transport(),
        &[
            "transport.iroh",
            "cache.serve",
            "cache.fetch",
            "cache.peers",
        ],
        cache_peers,
        StoreServeConfig::default(),
        CacheFetchConfig {
            request_timeout_secs: 8,
            ..Default::default()
        },
    );
    cache_config.cache.build_through = CacheBuildThroughConfig {
        enabled: true,
        namespaces: vec!["default".into()],
        builders: vec![CacheBuildBuilderConfig {
            node_id: builder_id.to_hex(),
            endpoint: builder_server.ticket.clone(),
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
    let cache_transport = bind_client_transport(
        &cache_config,
        &cache_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(3)),
            ..Default::default()
        },
    )
    .await;
    let cache_client = Arc::new(IrohStorePathCacheClient::new(
        cache_config.clone(),
        Arc::new(cache_key.clone()),
        cache_transport.clone(),
        Duration::from_secs(8),
    ));
    let build_executor = Arc::new(IrohCacheBuildExecutor::new(
        cache_config.clone(),
        Arc::new(cache_key.clone()),
        cache_transport.clone(),
    ));
    let cache_store = temp.path().join("iroh-build-cache-store");
    std::fs::create_dir_all(&cache_store).unwrap();
    let cache = build_node_ext(
        temp.path(),
        "iroh-build-cache",
        cache_store,
        cache_key.clone(),
        cache_config.clone(),
        Some(cache_client),
        None,
        Some(build_executor as Arc<dyn CacheBuildExecutorPort>),
    )
    .await;
    let query = CachePeerManifestQuery {
        request_id: "iroh-build-1".into(),
        namespace: namespace.clone(),
        store_path: fixture.root.clone(),
        deriver: Some(fake_deriver.clone()),
    };
    let served = cache
        .peer
        .peer_manifest(target_id, query.clone())
        .await
        .unwrap();
    assert_eq!(served.tier, CacheTier::Tier2);
    assert_eq!(
        served.manifest.deriver.as_deref(),
        Some(fake_deriver.as_str())
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let status = cache.peer.status(&namespace, None).await.unwrap();
    assert_eq!(
        status.build_through.metrics.successes, 1,
        "{:?}",
        status.build_through
    );
    assert!(status.build_through.metrics.manifests_admitted >= 2);
    assert!(status.build_through.metrics.chunks_admitted >= 2);
    assert_eq!(status.metrics.build_through.builds, 1);
    let second = cache
        .peer
        .peer_manifest(target_id, query.clone())
        .await
        .unwrap();
    assert_eq!(second.manifest_hash, served.manifest_hash);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Untrusted builder identity is rejected before output ingestion.
    let mut untrusted_config = cache_config.clone();
    untrusted_config.cache.build_through.builders[0].node_id = target_id.to_hex();
    let untrusted_transport = bind_client_transport(
        &untrusted_config,
        &NodeKeypair::from_secret_bytes([244; 32]),
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await;
    let untrusted_key = NodeKeypair::from_secret_bytes([244; 32]);
    let untrusted_client = Arc::new(IrohStorePathCacheClient::new(
        untrusted_config.clone(),
        Arc::new(untrusted_key.clone()),
        untrusted_transport.clone(),
        Duration::from_secs(4),
    ));
    let untrusted_executor = Arc::new(IrohCacheBuildExecutor::new(
        untrusted_config.clone(),
        Arc::new(untrusted_key.clone()),
        untrusted_transport.clone(),
    ));
    let untrusted_node = build_node_ext(
        temp.path(),
        "iroh-build-untrusted-cache",
        temp.path().join("untrusted-cache-store"),
        untrusted_key,
        untrusted_config,
        Some(untrusted_client),
        None,
        Some(untrusted_executor as Arc<dyn CacheBuildExecutorPort>),
    )
    .await;
    let error = untrusted_node
        .peer
        .peer_manifest(target_id, query)
        .await
        .unwrap_err();
    assert!(
        matches!(error, NodError::Unauthorized { .. }),
        "unexpected error: {error:?}"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let status = untrusted_node.peer.status(&namespace, None).await.unwrap();
    assert_eq!(status.build_through.metrics.rejected_untrusted, 1);
    assert_eq!(
        untrusted_node
            .service
            .lookup_manifest(&namespace, &fixture.root)
            .await
            .unwrap(),
        None
    );
    shutdown(
        vec![builder_server],
        vec![cache_transport, untrusted_transport],
        vec![&builder, &cache, &untrusted_node],
    )
    .await;
}
