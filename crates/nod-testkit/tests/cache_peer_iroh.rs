//! Real Iroh cache-peer integration tests: Tier 0 serving/fetch over direct
//! loopback, local self-hosted relay, default-deny authorization, corrupt
//! peer rejection with fallback and offline-peer fallback. Uses real Nix CLI
//! custom stores and the `nod-node/1` protocol server/client.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use iroh_relay::server::{
    CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig, TlsConfig,
};
use tempfile::TempDir;

use nod_application::cache::{CacheOperationContext, CacheService, CacheServiceOptions};
use nod_application::cache_peer::{
    CacheFetchRequest, CachePeerService, CachePeerServiceOptions, CachePeersRequest,
};
use nod_application::remote_security::RemoteSecurityService;
use nod_domain::cache::config::{CacheFetchConfig, CacheStageConfig, StoreServeConfig};
use nod_domain::cache::model::*;
use nod_domain::cache::peer::*;
use nod_domain::capability::{NodeCapabilityId, NodeDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::{IdentityState, NodeId, NodeKeypair, TrustState};
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, NodeConfig, NodePeerConfig};
use nod_domain::ports::cache::{
    CacheClockPort, CacheNixSignerPort, CachePorts, CacheStoragePort, CacheUsageSinkPort,
    SystemCacheClock,
};
use nod_domain::ports::cache_peer::{
    CachePeerChunkStream, CachePeerClientPort, CachePeerServePort, CacheStagingPort,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::transport::TransportPort;
use nod_domain::time::from_unix_secs;
use nod_infrastructure::cache::{
    ConfiguredCachePeerDiscovery, IrohCachePeerClient, LocalCacheNixExport, LocalCacheStaging,
    LocalCacheStorage, RedbCacheIndex,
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
}

async fn build_node(
    root: &Path,
    name: &str,
    store_root: PathBuf,
    keypair: NodeKeypair,
    config: NodeConfig,
    client: Option<Arc<dyn CachePeerClientPort>>,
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
    let peer = Arc::new(
        CachePeerService::new(
            service.clone(),
            staging.clone() as Arc<dyn CacheStagingPort>,
            client,
            None,
            options,
        )
        .unwrap(),
    );
    TestNode {
        config,
        keypair,
        service,
        peer,
        staging,
        storage,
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

async fn start_peer_server(
    node: &TestNode,
    bind_options: IrohBindOptions,
    handler: Arc<dyn CachePeerServePort>,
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
        RemoteSecurityService::protocol_context(service, Arc::new(RwLock::new(None)), None, None);
    let descriptor = NodeDescriptor {
        node_id: node.keypair.node_id().to_hex(),
        ..Default::default()
    };
    let executor = Arc::new(NoopExecutor {
        descriptor: descriptor.clone(),
    });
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
    let client = Arc::new(IrohCachePeerClient::new(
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
    let outsider_client = IrohCachePeerClient::new(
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
        let client = Arc::new(IrohCachePeerClient::new(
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
        let corrupt_handler: Arc<dyn CachePeerServePort> = Arc::new(CorruptServe {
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
        let client = Arc::new(IrohCachePeerClient::new(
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
    let client = Arc::new(IrohCachePeerClient::new(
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
impl CachePeerServePort for CorruptServe {
    async fn peer_manifest(
        &self,
        peer: NodeId,
        query: CachePeerManifestQuery,
    ) -> Result<CachePeerManifestData, NodError> {
        self.inner.peer_manifest(peer, query).await
    }

    async fn peer_chunks(
        &self,
        peer: NodeId,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let inner = self.inner.peer_chunks(peer, query).await?;
        Ok(Box::new(CorruptChunkStream {
            inner,
            corrupted: false,
        }))
    }
}

struct CorruptChunkStream {
    inner: Box<dyn CachePeerChunkStream>,
    corrupted: bool,
}

#[async_trait]
impl CachePeerChunkStream for CorruptChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        let mut chunk = self.inner.next_chunk().await?;
        if let Some(chunk) = chunk.as_mut() {
            if !self.corrupted && !chunk.data.is_empty() {
                chunk.data[0] ^= 0xff;
                self.corrupted = true;
            }
        }
        Ok(chunk)
    }

    async fn close(&mut self) -> Result<(), NodError> {
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}
