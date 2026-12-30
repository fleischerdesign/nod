//! Real Iroh `store-path-v1` integration tests: cold/delta pull over direct
//! loopback using real Nix CLI stores, the existing `nod-node/1` node protocol
//! endpoint (no new ALPN/listener), source restart/published reload and
//! feature-negotiation rejection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use nod_application::remote_security::RemoteSecurityService;
use nod_application::store_path::{
    StoreDistributionOptions, StoreDistributionService, StorePeerGrant,
};
use nod_domain::capability::{NodeCapabilityId, NodeDescriptor};
use nod_domain::errors::NodError;
use nod_domain::identity::{IdentityState, NodeId, NodeKeypair, TrustAnchors, TrustState};
use nod_domain::node_config::{
    IrohRelayMode, IrohTransportConfig, NodeConfig, NodePeerConfig, PortRange,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathManifestStream, StorePathNixPort, StorePathSourcePort,
};
use nod_domain::ports::transport::{StreamPort, TransportPort};
use nod_domain::store_path::{
    StoreClosurePage, StoreClosurePageRequest, StoreClosurePullRequest, StorePathChunkData,
    StorePathChunkRequest, StorePathManifestRequest, StorePathSource, StorePathValidity,
    StoreStagingLimits,
};
use nod_domain::time::now;
use nod_infrastructure::crypto::random_nonce;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::NodeProtocolServer;
use nod_infrastructure::state::{
    PrivateApprovalStore, PrivateAuthorityStore, PrivatePlatformPolicyStore,
};
use nod_infrastructure::store_path::iroh_client::StorePathIrohClient;
use nod_infrastructure::store_path::runtime::{RuntimeStorePath, StorePathInfrastructure};
use nod_infrastructure::store_path::server::StorePathServeRouter;
use nod_infrastructure::store_path::staging::StagingClock;
use nod_infrastructure::transport::{
    bind_standalone_serving_transport, IrohBindOptions, IrohEndpointTicket, IrohTransport,
};
use nod_protocol::codec::{decode_payload, encode_payload};
use nod_protocol::handshake::{create_finish, create_hello, HandshakeExpectation};
use nod_protocol::messages::{Message, StoreClosurePageRequest as ProtocolClosurePageRequest};
use nod_protocol::{Envelope, STORE_PATH_FEATURE};

fn nix_available() -> bool {
    Command::new("nix")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn run(command: &mut Command) -> String {
    let output = command.output().expect("nix command runs");
    assert!(
        output.status.success(),
        "command failed: {command:?}\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct NixFixture {
    _temp: tempfile::TempDir,
    source_store: PathBuf,
    target_store: PathBuf,
    target_delta_store: PathBuf,
    base: String,
    root: String,
}

fn create_fixture() -> NixFixture {
    create_fixture_with_root_content(b"root content for iroh store-path fixture with more bytes\n")
}

fn create_fixture_with_root_content(root_content: &[u8]) -> NixFixture {
    let temp = tempfile::tempdir().unwrap();
    let source_store = temp.path().join("source-store");
    let target_store = temp.path().join("target-store");
    let target_delta_store = temp.path().join("target-delta-store");
    for path in [&source_store, &target_store, &target_delta_store] {
        std::fs::create_dir_all(path).unwrap();
    }
    let base_file = temp.path().join("base.txt");
    std::fs::write(&base_file, b"base content for iroh store-path fixture\n").unwrap();
    let base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&source_store)
        .arg("--add")
        .arg(&base_file));
    let refs_file = temp.path().join("refs.json");
    std::fs::write(&refs_file, serde_json::to_vec(&vec![base.clone()]).unwrap()).unwrap();
    let root_file = temp.path().join("root.txt");
    std::fs::write(&root_file, root_content).unwrap();
    let root = run(Command::new("nix")
        .arg("store")
        .arg("add-path")
        .arg("--store")
        .arg(&source_store)
        .arg("--references-list-json")
        .arg(&refs_file)
        .arg("--name")
        .arg("nod-iroh-store-path-fixture")
        .arg(&root_file));
    let delta_base = run(Command::new("nix-store")
        .arg("--store")
        .arg(&target_delta_store)
        .arg("--add")
        .arg(&base_file));
    assert_eq!(delta_base, base, "same file should produce same base path");
    NixFixture {
        _temp: temp,
        source_store,
        target_store,
        target_delta_store,
        base,
        root,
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

fn peer(node_id: NodeId) -> NodePeerConfig {
    NodePeerConfig {
        node_id: node_id.to_hex(),
        endpoint: None,
        expected_capabilities: vec![NodeCapabilityId::parse("store.serve").unwrap()],
        namespaces: Vec::new(),
        store_serve: false,
        max_concurrent_requests: Some(8),
        max_bytes_per_sec: None,
    }
}

fn node_config(node_id: NodeId, peers: BTreeMap<String, NodePeerConfig>) -> NodeConfig {
    let mut config = NodeConfig::default();
    config.identity.node_id = Some(node_id.to_hex());
    config.trust.tenant = Some("acme".into());
    config.trust.trust_domain = Some("default".into());
    config.capabilities.enabled = vec![NodeCapabilityId::parse("store.serve").unwrap()];
    config.peers = peers;
    config.transport.iroh = direct_transport();
    config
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
    _state: tempfile::TempDir,
}

async fn start_server(
    config: &NodeConfig,
    keypair: Arc<NodeKeypair>,
    service: Arc<StoreDistributionService>,
) -> RunningServer {
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &keypair,
        IrohBindOptions::default(),
    )
    .await
    .unwrap();
    start_server_with_transport(config, keypair, service, transport).await
}

async fn start_server_with_transport(
    config: &NodeConfig,
    keypair: Arc<NodeKeypair>,
    service: Arc<StoreDistributionService>,
    transport: Arc<IrohTransport>,
) -> RunningServer {
    let ticket = transport.ticket().unwrap().encode().unwrap();
    let state = tempfile::tempdir().unwrap();
    let identity_store = Arc::new(FileIdentityStateStore::for_state(state.path()));
    let anchors = config.peer_trust_anchors().unwrap();
    identity_store
        .save(&IdentityState {
            trust: TrustState::new(Some("acme".into()), Some("default".into()), &anchors),
            ..Default::default()
        })
        .unwrap();
    let assertions = Arc::new(PrivateApprovalStore::new(state.path()));
    let authority = Arc::new(PrivateAuthorityStore::new(state.path()));
    let platform = Arc::new(PrivatePlatformPolicyStore::new(state.path()));
    let remote = Arc::new(
        RemoteSecurityService::new(
            identity_store,
            authority,
            assertions,
            platform,
            None,
            config,
        )
        .unwrap(),
    );
    let security =
        RemoteSecurityService::protocol_context(remote, Arc::new(RwLock::new(None)), None, None);
    let descriptor = NodeDescriptor {
        node_id: keypair.node_id().to_hex(),
        ..Default::default()
    };
    let executor = Arc::new(NoopExecutor {
        descriptor: descriptor.clone(),
    });
    let router = Arc::new(StorePathServeRouter::new(Some(service), None));
    let server = NodeProtocolServer::start_with_store_path(
        transport.clone(),
        config.clone(),
        keypair,
        descriptor,
        executor,
        security,
        Some(router),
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

fn clock() -> StagingClock {
    Arc::new(now)
}

fn staging_limits() -> StoreStagingLimits {
    StoreStagingLimits {
        max_bytes: 64 * 1024 * 1024,
        max_disk_percent: 50,
        min_free_bytes: 0,
        ttl_secs: 3600,
        max_concurrent_transfers: 8,
        cleanup_interval_secs: 30,
    }
}

async fn open_infra(store_root: PathBuf, state_root: &Path) -> StorePathInfrastructure {
    StorePathInfrastructure::open(Some(store_root), state_root, &staging_limits(), clock(), 0)
        .unwrap()
}

async fn raw_send(stream: &mut Box<dyn StreamPort>, message: Message) {
    let envelope = Envelope {
        protocol_version: nod_protocol::NODE_PROTOCOL_VERSION,
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id: None,
        sent_at: now(),
        message,
    };
    envelope.validate().unwrap();
    let bytes = encode_payload(&envelope).unwrap();
    stream.send(&bytes).await.unwrap();
}

async fn raw_recv(stream: &mut Box<dyn StreamPort>) -> Message {
    let bytes = tokio::time::timeout(Duration::from_secs(5), stream.recv())
        .await
        .expect("recv timeout")
        .unwrap()
        .expect("stream closed");
    let envelope: Envelope = decode_payload(&bytes).unwrap();
    envelope.validate().unwrap();
    envelope.message
}

#[tokio::test]
async fn cold_and_delta_pull_over_real_iroh_restart_and_feature_negotiation() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let source_key = Arc::new(NodeKeypair::from_secret_bytes([11; 32]));
    let target_key = Arc::new(NodeKeypair::from_secret_bytes([12; 32]));
    let delta_key = Arc::new(NodeKeypair::from_secret_bytes([13; 32]));
    let raw_key = Arc::new(NodeKeypair::from_secret_bytes([14; 32]));
    let source_id = source_key.node_id();
    let target_id = target_key.node_id();
    let delta_id = delta_key.node_id();
    let raw_id = raw_key.node_id();

    let source_peers = BTreeMap::from([
        ("target".to_string(), peer(target_id)),
        ("delta".to_string(), peer(delta_id)),
        ("raw".to_string(), peer(raw_id)),
    ]);
    let source_config = node_config(source_id, source_peers);

    let temp_source = tempfile::tempdir().unwrap();
    let source_infra = open_infra(
        fixture.source_store.clone(),
        &temp_source.path().join("source-node"),
    )
    .await;
    let mut source_options = StoreDistributionOptions::new(source_id)
        .with_signing_key(source_key.clone())
        .with_serving(true, Vec::new())
        .with_peer_grant(target_id, StorePeerGrant::default());
    source_options.trust.require_nix_signatures = false;
    let source_service = Arc::new(StoreDistributionService::new(
        source_infra.ports(),
        source_options,
    ));
    source_service.initialize().await.unwrap();
    let reference = source_service
        .publish_closure(&fixture.root, "iroh-test", None)
        .await
        .unwrap();
    let source_server = start_server(&source_config, source_key.clone(), source_service).await;

    // Cold target pull over direct loopback Iroh.
    let target_config = node_config(
        target_id,
        BTreeMap::from([("source".into(), peer(source_id))]),
    );
    let target_transport = IrohTransport::bind_with_options(
        &target_config.transport.iroh,
        &target_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let client = Arc::new(StorePathIrohClient::new(
        target_config.clone(),
        target_key.clone(),
        target_transport.clone(),
        Duration::from_secs(15),
    ));
    let temp_target = tempfile::tempdir().unwrap();
    let target_infra = open_infra(
        fixture.target_store.clone(),
        &temp_target.path().join("target-node"),
    )
    .await;
    let mut target_options = StoreDistributionOptions::new(target_id)
        .with_signing_key(target_key.clone())
        .with_serving(false, Vec::new());
    target_options.trust.trusted_nodes = vec![source_id];
    target_options.trust.require_nix_signatures = false;
    let mut target_ports = target_infra.ports();
    target_ports.source = Some(client.clone() as Arc<dyn StorePathSourcePort>);
    let target_service = Arc::new(StoreDistributionService::new(target_ports, target_options));
    target_service.initialize().await.unwrap();
    let cold = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: source_server.ticket.clone(),
            }],
            root: fixture.root.clone(),
            closure_digest: Some(reference.closure_digest),
            idempotency_key: Some("iroh-cold".into()),
        })
        .await
        .unwrap();
    assert_eq!(cold.paths_total, 2);
    assert_eq!(cold.paths_imported, 2);
    assert_eq!(cold.paths_already_present, 0);
    assert_eq!(cold.closure_digest, reference.closure_digest);
    let source_base_meta = source_infra
        .nix
        .query_path_metadata(&fixture.base)
        .await
        .unwrap();
    let source_root_meta = source_infra
        .nix
        .query_path_metadata(&fixture.root)
        .await
        .unwrap();
    let imported_root = target_infra
        .nix
        .query_path_metadata(&fixture.root)
        .await
        .unwrap();
    assert_eq!(imported_root.nar_hash, source_root_meta.nar_hash);
    assert_eq!(imported_root.nar_size, source_root_meta.nar_size);
    assert_eq!(imported_root.ca, source_root_meta.ca);
    assert_eq!(imported_root.references, source_root_meta.references);
    let imported_base = target_infra
        .nix
        .query_path_metadata(&fixture.base)
        .await
        .unwrap();
    assert_eq!(imported_base.nar_hash, source_base_meta.nar_hash);
    assert_eq!(imported_base.ca, source_base_meta.ca);
    assert_eq!(
        target_infra
            .nix
            .path_validity(&fixture.root, &source_root_meta.to_closure_entry())
            .await
            .unwrap(),
        StorePathValidity::Valid
    );
    let roots_dir = temp_target.path().join("target-node/shared/store/roots");
    let root_links = std::fs::read_dir(&roots_dir)
        .map(|entries| entries.flatten().collect::<Vec<_>>())
        .unwrap_or_default();
    assert_eq!(root_links.len(), 1);
    let leases_dir = temp_target.path().join("target-node/shared/store/leases");
    let lease_links = std::fs::read_dir(&leases_dir)
        .map(|entries| entries.flatten().collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(lease_links.is_empty());

    // Source restart: shut down the first server and rebuild the service over
    // the persisted shared state; published roots reload from published.json.
    let old_ticket = source_server.ticket.clone();
    source_server.server.shutdown().await;
    let _ = source_server.transport.close().await;
    let mut broad_options = StoreDistributionOptions::new(source_id)
        .with_signing_key(source_key.clone())
        .with_serving(true, Vec::new())
        .with_peer_grant(target_id, StorePeerGrant::default())
        .with_peer_grant(delta_id, StorePeerGrant::default());
    broad_options.trust.require_nix_signatures = false;
    let source_service2 = Arc::new(StoreDistributionService::new(
        source_infra.ports(),
        broad_options,
    ));
    source_service2.initialize().await.unwrap();
    assert_eq!(source_service2.published_roots().len(), 1);
    let source_server2 = start_server(&source_config, source_key.clone(), source_service2).await;
    assert_ne!(old_ticket, source_server2.ticket);

    // Delta pull into a store already containing the base path.
    let delta_config = node_config(
        delta_id,
        BTreeMap::from([("source".into(), peer(source_id))]),
    );
    let delta_transport = IrohTransport::bind_with_options(
        &delta_config.transport.iroh,
        &delta_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let delta_client = Arc::new(StorePathIrohClient::new(
        delta_config.clone(),
        delta_key.clone(),
        delta_transport.clone(),
        Duration::from_secs(15),
    ));
    let temp_delta = tempfile::tempdir().unwrap();
    let delta_infra = open_infra(
        fixture.target_delta_store.clone(),
        &temp_delta.path().join("delta-node"),
    )
    .await;
    let mut delta_options = StoreDistributionOptions::new(delta_id)
        .with_signing_key(delta_key.clone())
        .with_serving(false, Vec::new());
    delta_options.trust.trusted_nodes = vec![source_id];
    delta_options.trust.require_nix_signatures = false;
    let mut delta_ports = delta_infra.ports();
    delta_ports.source = Some(delta_client as Arc<dyn StorePathSourcePort>);
    let delta_service = Arc::new(StoreDistributionService::new(delta_ports, delta_options));
    delta_service.initialize().await.unwrap();
    let delta = delta_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: source_server2.ticket.clone(),
            }],
            root: fixture.root.clone(),
            closure_digest: Some(reference.closure_digest),
            idempotency_key: Some("iroh-delta".into()),
        })
        .await
        .unwrap();
    assert_eq!(delta.paths_total, 2);
    assert_eq!(delta.paths_already_present, 1);
    assert_eq!(delta.paths_missing, 1);
    assert_eq!(delta.paths_imported, 1);
    assert!(delta.bytes_missing < cold.bytes_missing);
    assert!(delta_infra
        .nix
        .query_path_metadata(&fixture.root)
        .await
        .is_ok());

    // Feature negotiation rejection: a peer that does not offer store-path-v1
    // completes the base handshake but store-path messages are rejected.
    let raw_transport = IrohTransport::bind_with_options(
        &target_config.transport.iroh,
        &raw_key,
        IrohBindOptions::default(),
    )
    .await
    .unwrap();
    let endpoint = IrohEndpointTicket::parse(&source_server2.ticket)
        .unwrap()
        .encode()
        .unwrap();
    let connection = raw_transport
        .connect(&nod_domain::ports::transport::TransportEndpoint::new(
            endpoint,
        ))
        .await
        .unwrap();
    let mut stream = connection.open_stream().await.unwrap();
    let hello = create_hello(
        &raw_key,
        vec![nod_protocol::NODE_PROTOCOL_VERSION],
        Some("acme".into()),
        Some("default".into()),
        BTreeMap::new(),
        Vec::new(),
        vec!["capabilities-v1".into()],
        Default::default(),
        random_nonce().unwrap(),
        nod_domain::time::from_unix_secs(nod_domain::time::to_unix_secs(now()) + 30),
    )
    .unwrap();
    raw_send(&mut stream, Message::Hello(hello.clone())).await;
    let ack = match raw_recv(&mut stream).await {
        Message::HelloAck(ack) => ack,
        other => panic!("expected HelloAck, got {other:?}"),
    };
    let expectation = HandshakeExpectation {
        anchors: TrustAnchors::new([source_id]),
        tenant: Some("acme".into()),
        trust_domain: Some("default".into()),
        required_features: vec!["capabilities-v1".into()],
    };
    ack.verify(&hello, &expectation, now()).unwrap();
    assert!(!ack
        .features
        .iter()
        .any(|feature| feature == STORE_PATH_FEATURE));
    let finish = create_finish(&raw_key, &hello, &ack).unwrap();
    raw_send(&mut stream, Message::HandshakeFinish(finish)).await;
    raw_send(
        &mut stream,
        Message::StoreClosurePageRequest(ProtocolClosurePageRequest {
            request_id: "feature-mismatch".into(),
            root: fixture.root.clone(),
            closure_digest: None,
            offset: 0,
            limit: Some(1),
        }),
    )
    .await;
    let error = match raw_recv(&mut stream).await {
        Message::OperationError(error) => error,
        other => panic!("expected OperationError, got {other:?}"),
    };
    assert_eq!(error.error.code, "store.unavailable.feature");
    let _ = stream.close().await;
    let _ = raw_transport.close().await;
    let _ = delta_transport.close().await;
    let _ = target_transport.close().await;
    source_server2.server.shutdown().await;
    let _ = source_server2.transport.close().await;
}

async fn start_store_source(
    store_root: &Path,
    source_key: Arc<NodeKeypair>,
    state_root: &Path,
    peer_ids: &[NodeId],
    granted_ids: &[NodeId],
    root: &str,
) -> (RunningServer, Arc<StoreDistributionService>) {
    let source_id = source_key.node_id();
    let mut peers = BTreeMap::new();
    for (index, peer_id) in peer_ids.iter().enumerate() {
        peers.insert(format!("peer-{index}"), peer(*peer_id));
    }
    let config = node_config(source_id, peers);
    let infra = open_infra(store_root.to_path_buf(), state_root).await;
    let mut options = StoreDistributionOptions::new(source_id)
        .with_signing_key(source_key.clone())
        .with_serving(true, Vec::new());
    for peer_id in granted_ids {
        options = options.with_peer_grant(*peer_id, StorePeerGrant::default());
    }
    options.trust.require_nix_signatures = false;
    let service = Arc::new(StoreDistributionService::new(infra.ports(), options));
    service.initialize().await.unwrap();
    service
        .publish_closure(root, "iroh-test", None)
        .await
        .unwrap();
    let server = start_server(&config, source_key, service.clone()).await;
    (server, service)
}

async fn make_target_client(
    target_key: Arc<NodeKeypair>,
    peer_ids: &[NodeId],
    trusted: Vec<NodeId>,
    store_root: PathBuf,
    state_root: &Path,
    source_port: Option<Arc<dyn StorePathSourcePort>>,
) -> (
    Arc<IrohTransport>,
    Arc<StoreDistributionService>,
    Arc<StorePathIrohClient>,
) {
    let target_id = target_key.node_id();
    let mut peers = BTreeMap::new();
    for (index, peer_id) in peer_ids.iter().enumerate() {
        peers.insert(format!("source-{index}"), peer(*peer_id));
    }
    let mut config = node_config(target_id, peers);
    config.state.root = state_root.to_path_buf();
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &target_key,
        IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(2)),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let client = Arc::new(StorePathIrohClient::new(
        config.clone(),
        target_key.clone(),
        transport.clone(),
        Duration::from_secs(20),
    ));
    let infra = open_infra(store_root, state_root).await;
    let mut options = StoreDistributionOptions::new(target_id)
        .with_signing_key(target_key.clone())
        .with_serving(false, Vec::new());
    options.trust.trusted_nodes = trusted;
    options.trust.require_nix_signatures = false;
    let mut ports = infra.ports();
    ports.source =
        Some(source_port.unwrap_or_else(|| client.clone() as Arc<dyn StorePathSourcePort>));
    let service = Arc::new(StoreDistributionService::new(ports, options));
    service.initialize().await.unwrap();
    (transport, service, client)
}

struct FaultySourcePort {
    inner: Arc<dyn StorePathSourcePort>,
    drop_once: Option<NodeId>,
    corrupt_once: Option<NodeId>,
    drop_armed: Arc<AtomicBool>,
    corrupted: AtomicBool,
}

impl FaultySourcePort {
    fn dropping(inner: Arc<dyn StorePathSourcePort>, node: NodeId) -> Arc<Self> {
        Arc::new(Self {
            inner,
            drop_once: Some(node),
            corrupt_once: None,
            drop_armed: Arc::new(AtomicBool::new(true)),
            corrupted: AtomicBool::new(false),
        })
    }

    fn corrupting(inner: Arc<dyn StorePathSourcePort>, node: NodeId) -> Arc<Self> {
        Arc::new(Self {
            inner,
            drop_once: None,
            corrupt_once: Some(node),
            drop_armed: Arc::new(AtomicBool::new(false)),
            corrupted: AtomicBool::new(false),
        })
    }
}

struct DroppingChunkStream {
    inner: Box<dyn StorePathChunkStream>,
    yielded: bool,
    armed: Arc<AtomicBool>,
}

#[async_trait]
impl StorePathChunkStream for DroppingChunkStream {
    async fn next_chunk(
        &mut self,
    ) -> Result<Option<StorePathChunkData>, nod_domain::store_path::StorePathError> {
        if self.yielded {
            self.armed.store(false, Ordering::SeqCst);
            return Err(nod_domain::store_path::StorePathError::Unavailable(
                "simulated mid-chunk stream drop".into(),
            ));
        }
        self.yielded = true;
        self.inner.next_chunk().await
    }

    async fn close(&mut self) -> Result<(), nod_domain::store_path::StorePathError> {
        self.inner.close().await
    }

    fn bandwidth_limit_bytes_per_sec(&self) -> u64 {
        self.inner.bandwidth_limit_bytes_per_sec()
    }
}

struct CorruptingChunkStream {
    inner: Box<dyn StorePathChunkStream>,
    corrupted: bool,
}

#[async_trait]
impl StorePathChunkStream for CorruptingChunkStream {
    async fn next_chunk(
        &mut self,
    ) -> Result<Option<StorePathChunkData>, nod_domain::store_path::StorePathError> {
        let mut chunk = self.inner.next_chunk().await?;
        if !self.corrupted {
            if let Some(chunk) = chunk.as_mut() {
                if !chunk.data.is_empty() {
                    chunk.data[0] ^= 0xff;
                }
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

#[async_trait]
impl StorePathSourcePort for FaultySourcePort {
    async fn fetch_closure_page(
        &self,
        source: &StorePathSource,
        request: &StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, nod_domain::store_path::StorePathError> {
        self.inner.fetch_closure_page(source, request).await
    }

    async fn open_manifest_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathManifestRequest,
        limits: &nod_domain::store_path::StorePathLimits,
    ) -> Result<Box<dyn StorePathManifestStream>, nod_domain::store_path::StorePathError> {
        self.inner
            .open_manifest_stream(source, request, limits)
            .await
    }

    async fn open_chunk_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, nod_domain::store_path::StorePathError> {
        let stream = self.inner.open_chunk_stream(source, request).await?;
        if self.drop_once == Some(source.node_id) && self.drop_armed.load(Ordering::SeqCst) {
            return Ok(Box::new(DroppingChunkStream {
                inner: stream,
                yielded: false,
                armed: self.drop_armed.clone(),
            }));
        }
        if self.corrupt_once == Some(source.node_id) && !self.corrupted.swap(true, Ordering::SeqCst)
        {
            return Ok(Box::new(CorruptingChunkStream {
                inner: stream,
                corrupted: false,
            }));
        }
        Ok(stream)
    }
}

#[tokio::test]
async fn real_iroh_peer_grants_trust_denial_wrong_ticket_and_offline_fallback() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let source_key = Arc::new(NodeKeypair::from_secret_bytes([21; 32]));
    let source2_key = Arc::new(NodeKeypair::from_secret_bytes([22; 32]));
    let target_key = Arc::new(NodeKeypair::from_secret_bytes([23; 32]));
    let denied_key = Arc::new(NodeKeypair::from_secret_bytes([24; 32]));
    let untrusted_key = Arc::new(NodeKeypair::from_secret_bytes([25; 32]));
    let source_id = source_key.node_id();
    let source2_id = source2_key.node_id();
    let target_id = target_key.node_id();
    let denied_id = denied_key.node_id();
    let untrusted_id = untrusted_key.node_id();
    let fallback_key = Arc::new(NodeKeypair::from_secret_bytes([26; 32]));
    let fallback_id = fallback_key.node_id();

    // Direct-only transport: no public relay and no new TCP listener.
    let direct = direct_transport();
    assert_eq!(direct.relay_mode, IrohRelayMode::DirectOnly);
    let defaults = NodeConfig::default();
    assert!(!defaults.cache.enabled);
    assert!(!defaults.artifacts.enabled);

    let state_root = tempfile::tempdir().unwrap();
    let (source_server, _source_service) = start_store_source(
        &fixture.source_store,
        source_key.clone(),
        &state_root.path().join("source-state"),
        &[target_id, denied_id, untrusted_id, fallback_id],
        &[target_id],
        &fixture.root,
    )
    .await;
    let ticket = source_server.ticket.clone();

    // Server grant denial: client is trusted locally but has no store_serve
    // grant on the source.
    let denied_state = tempfile::tempdir().unwrap();
    let denied_store = fixture.target_store.clone();
    let (denied_transport, denied_service, _) = make_target_client(
        denied_key.clone(),
        &[source_id],
        vec![source_id],
        denied_store,
        &denied_state.path().join("denied-state"),
        None,
    )
    .await;
    let denied_error = denied_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: ticket.clone(),
            }],
            root: fixture.root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert!(
        matches!(
            denied_error.code(),
            "store.denied" | "store.trust.signature"
        ),
        "unexpected grant-denied code: {} ({denied_error})",
        denied_error.code()
    );
    let _ = denied_transport.close().await;

    // Client trust denial happens before network fetch.
    let untrusted_state = tempfile::tempdir().unwrap();
    let (untrusted_transport, untrusted_service, _) = make_target_client(
        untrusted_key.clone(),
        &[source_id],
        Vec::new(),
        fixture.target_delta_store.clone(),
        &untrusted_state.path().join("untrusted-state"),
        None,
    )
    .await;
    let trust_error = untrusted_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: ticket.clone(),
            }],
            root: fixture.root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert_eq!(trust_error.code(), "store.trust.node");
    let _ = untrusted_transport.close().await;

    // Wrong ticket node id (source2 ticket used with source1 node id) fails
    // closed at the pinned handshake, never succeeds against the wrong node.
    let state2_root = tempfile::tempdir().unwrap();
    let (source2_server, _source2_service) = start_store_source(
        &fixture.source_store,
        source2_key.clone(),
        &state2_root.path().join("source2-state"),
        &[target_id, untrusted_id, fallback_id],
        &[target_id, untrusted_id, fallback_id],
        &fixture.root,
    )
    .await;
    let target_state = tempfile::tempdir().unwrap();
    let (target_transport, target_service, _) = make_target_client(
        target_key.clone(),
        &[source_id, source2_id],
        vec![source_id, source2_id],
        fixture.target_store.clone(),
        &target_state.path().join("target-state"),
        None,
    )
    .await;
    let wrong_ticket_error = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: source2_server.ticket.clone(),
            }],
            root: fixture.root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .err()
        .unwrap();
    assert!(
        wrong_ticket_error.code().starts_with("store.trust")
            || wrong_ticket_error.code() == "store.unavailable",
        "unexpected wrong-ticket error: {} ({wrong_ticket_error})",
        wrong_ticket_error.code()
    );

    // Offline first source: stop source1, then fall back to source2 using its
    // real Iroh endpoint; the dead source is quarantined.
    source_server.server.shutdown().await;
    let _ = source_server.transport.close().await;
    let fallback_state = tempfile::tempdir().unwrap();
    let fallback_store = tempfile::tempdir().unwrap();
    let fallback_store_path = fallback_store.path().join("store");
    let (fallback_transport, fallback_service, _) = make_target_client(
        fallback_key,
        &[source_id, source2_id],
        vec![source_id, source2_id],
        fallback_store_path,
        &fallback_state.path().join("fallback-state"),
        None,
    )
    .await;
    let report = fallback_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                StorePathSource {
                    node_id: source_id,
                    ticket: ticket.clone(),
                },
                StorePathSource {
                    node_id: source2_id,
                    ticket: source2_server.ticket.clone(),
                },
            ],
            root: fixture.root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2_id));
    assert!(fallback_service.is_source_quarantined(source_id));
    assert!(!fallback_service.is_source_quarantined(source2_id));
    assert_eq!(report.paths_imported, 2);

    let _ = target_transport.close().await;
    let _ = fallback_transport.close().await;
    source2_server.server.shutdown().await;
    let _ = source2_server.transport.close().await;
}

#[tokio::test]
async fn real_iroh_drop_mid_chunk_resume_and_concurrent_pulls() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    // Larger than the 1 MiB maximum chunk so the NAR is always multi-chunk.
    let mut content = Vec::with_capacity(1_200_000);
    let mut state = 0x9e3779b97f4a7c15u64;
    for _ in 0..1_200_000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        content.push((state >> 33) as u8);
    }
    let fixture = create_fixture_with_root_content(&content);
    let source_key = Arc::new(NodeKeypair::from_secret_bytes([31; 32]));
    let source_id = source_key.node_id();
    let target_key = Arc::new(NodeKeypair::from_secret_bytes([32; 32]));
    let target_id = target_key.node_id();
    let concurrent_key = Arc::new(NodeKeypair::from_secret_bytes([33; 32]));
    let concurrent_id = concurrent_key.node_id();
    let source_state = tempfile::tempdir().unwrap();
    let (source_server, _service) = start_store_source(
        &fixture.source_store,
        source_key.clone(),
        &source_state.path().join("source-state"),
        &[target_id, concurrent_id],
        &[target_id, concurrent_id],
        &fixture.root,
    )
    .await;

    // First attempt drops the chunk stream after one chunk; verified staged
    // chunks persist and the retry resumes without refetching them.
    let target_state = tempfile::tempdir().unwrap();
    let (target_transport, target_service, client) = make_target_client(
        target_key.clone(),
        &[source_id],
        vec![source_id],
        fixture.target_store.clone(),
        &target_state.path().join("target-state"),
        None,
    )
    .await;
    let faulty: Arc<dyn StorePathSourcePort> =
        FaultySourcePort::dropping(client as Arc<dyn StorePathSourcePort>, source_id);
    let mut ports = target_service.ports().clone();
    ports.source = Some(faulty);
    let faulty_service = Arc::new(StoreDistributionService::new(ports, {
        let mut options = StoreDistributionOptions::new(target_id)
            .with_signing_key(target_key.clone())
            .with_serving(false, Vec::new());
        options.trust.trusted_nodes = vec![source_id];
        options.trust.require_nix_signatures = false;
        options.limits.transfer.quarantine_secs = 1;
        options
    }));
    faulty_service.initialize().await.unwrap();
    let request = StoreClosurePullRequest {
        sources: vec![StorePathSource {
            node_id: source_id,
            ticket: source_server.ticket.clone(),
        }],
        root: fixture.root.clone(),
        closure_digest: None,
        idempotency_key: None,
    };
    let error = faulty_service
        .pull_closure(request.clone())
        .await
        .err()
        .unwrap();
    assert!(
        error.code().starts_with("store."),
        "typed mid-chunk drop error: {} ({error})",
        error.code()
    );
    assert!(faulty_service.ports().staging.stats().await.unwrap().chunks >= 1);
    // Release the one-second source quarantine before resuming the pull.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let resumed = faulty_service.pull_closure(request).await.unwrap();
    assert_eq!(resumed.paths_total, 2);
    assert_eq!(resumed.paths_imported, 1);
    assert_eq!(resumed.paths_already_present, 1);
    assert!(
        resumed.chunks_reused >= 1,
        "resume reused staged chunks: {resumed:?}"
    );

    // Concurrent pulls of the same closure against a fresh target store:
    // path/root locks serialize and both calls complete successfully.
    let concurrent_state = tempfile::tempdir().unwrap();
    let concurrent_store = tempfile::tempdir().unwrap();
    let (concurrent_transport, concurrent_service, _) = make_target_client(
        concurrent_key.clone(),
        &[source_id],
        vec![source_id],
        concurrent_store.path().join("store"),
        &concurrent_state.path().join("state"),
        None,
    )
    .await;
    let request = StoreClosurePullRequest {
        sources: vec![StorePathSource {
            node_id: source_id,
            ticket: source_server.ticket.clone(),
        }],
        root: fixture.root.clone(),
        closure_digest: None,
        idempotency_key: None,
    };
    let (left, right) = tokio::join!(
        concurrent_service.pull_closure(request.clone()),
        concurrent_service.pull_closure(request)
    );
    let left = left.unwrap();
    let right = right.unwrap();
    assert_eq!(left.paths_total, 2);
    assert_eq!(right.paths_total, 2);
    assert_eq!(
        left.paths_imported + right.paths_imported,
        2,
        "each missing path imported once across concurrent pulls"
    );
    let _ = target_transport.close().await;
    let _ = concurrent_transport.close().await;
    source_server.server.shutdown().await;
    let _ = source_server.transport.close().await;
}

#[tokio::test]
async fn real_iroh_corrupt_source_falls_back_and_reports_last_serving_source() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let source1_key = Arc::new(NodeKeypair::from_secret_bytes([41; 32]));
    let source2_key = Arc::new(NodeKeypair::from_secret_bytes([42; 32]));
    let target_key = Arc::new(NodeKeypair::from_secret_bytes([43; 32]));
    let source1_id = source1_key.node_id();
    let source2_id = source2_key.node_id();
    let target_id = target_key.node_id();

    let state1 = tempfile::tempdir().unwrap();
    let state2 = tempfile::tempdir().unwrap();
    let (server1, _service1) = start_store_source(
        &fixture.source_store,
        source1_key,
        &state1.path().join("state"),
        &[target_id],
        &[target_id],
        &fixture.root,
    )
    .await;
    let (server2, _service2) = start_store_source(
        &fixture.source_store,
        source2_key,
        &state2.path().join("state"),
        &[target_id],
        &[target_id],
        &fixture.root,
    )
    .await;

    let target_state = tempfile::tempdir().unwrap();
    let (target_transport, target_service, client) = make_target_client(
        target_key.clone(),
        &[source1_id, source2_id],
        vec![source1_id, source2_id],
        fixture.target_store.clone(),
        &target_state.path().join("target-state"),
        None,
    )
    .await;
    // Multiplex real Iroh clients per source node id; corrupt source1 chunks
    // once so the service must quarantine it and fall back to source2.
    struct Multiplex {
        clients: BTreeMap<NodeId, Arc<dyn StorePathSourcePort>>,
        faulty: Arc<FaultySourcePort>,
    }
    #[async_trait]
    impl StorePathSourcePort for Multiplex {
        async fn fetch_closure_page(
            &self,
            source: &StorePathSource,
            request: &StoreClosurePageRequest,
        ) -> Result<StoreClosurePage, nod_domain::store_path::StorePathError> {
            let client = self.clients.get(&source.node_id).ok_or_else(|| {
                nod_domain::store_path::StorePathError::Unavailable("unknown source".into())
            })?;
            if source.node_id == self.faulty.corrupt_once.unwrap_or(source.node_id) {
                return self.faulty.fetch_closure_page(source, request).await;
            }
            client.fetch_closure_page(source, request).await
        }
        async fn open_manifest_stream(
            &self,
            source: &StorePathSource,
            request: &StorePathManifestRequest,
            limits: &nod_domain::store_path::StorePathLimits,
        ) -> Result<Box<dyn StorePathManifestStream>, nod_domain::store_path::StorePathError>
        {
            let client = self.clients.get(&source.node_id).ok_or_else(|| {
                nod_domain::store_path::StorePathError::Unavailable("unknown source".into())
            })?;
            if source.node_id == self.faulty.corrupt_once.unwrap_or(source.node_id) {
                return self
                    .faulty
                    .open_manifest_stream(source, request, limits)
                    .await;
            }
            client.open_manifest_stream(source, request, limits).await
        }
        async fn open_chunk_stream(
            &self,
            source: &StorePathSource,
            request: &StorePathChunkRequest,
        ) -> Result<Box<dyn StorePathChunkStream>, nod_domain::store_path::StorePathError> {
            let client = self.clients.get(&source.node_id).ok_or_else(|| {
                nod_domain::store_path::StorePathError::Unavailable("unknown source".into())
            })?;
            if source.node_id == self.faulty.corrupt_once.unwrap_or(source.node_id) {
                return self.faulty.open_chunk_stream(source, request).await;
            }
            client.open_chunk_stream(source, request).await
        }
    }
    let faulty =
        FaultySourcePort::corrupting(client.clone() as Arc<dyn StorePathSourcePort>, source1_id);
    let multiplex = Arc::new(Multiplex {
        clients: BTreeMap::from([
            (source1_id, client.clone() as Arc<dyn StorePathSourcePort>),
            (source2_id, client.clone() as Arc<dyn StorePathSourcePort>),
        ]),
        faulty: faulty.clone(),
    });
    let mut ports = target_service.ports().clone();
    ports.source = Some(multiplex);
    let mut options = StoreDistributionOptions::new(target_id)
        .with_signing_key(target_key.clone())
        .with_serving(false, Vec::new());
    options.trust.trusted_nodes = vec![source1_id, source2_id];
    options.trust.require_nix_signatures = false;
    let service = Arc::new(StoreDistributionService::new(ports, options));
    service.initialize().await.unwrap();
    let report = service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![
                StorePathSource {
                    node_id: source1_id,
                    ticket: server1.ticket.clone(),
                },
                StorePathSource {
                    node_id: source2_id,
                    ticket: server2.ticket.clone(),
                },
            ],
            root: fixture.root.clone(),
            closure_digest: None,
            idempotency_key: None,
        })
        .await
        .unwrap();
    assert_eq!(report.source_node_id, Some(source2_id));
    assert_eq!(report.paths_imported, 2);
    assert!(service.is_source_quarantined(source1_id));
    assert!(!service.is_source_quarantined(source2_id));
    let _ = target_transport.close().await;
    server1.server.shutdown().await;
    let _ = server1.transport.close().await;
    server2.server.shutdown().await;
    let _ = server2.transport.close().await;
}

fn free_loopback_range(span: u16, excluded: u16) -> PortRange {
    for _ in 0..256 {
        let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let start = probe.local_addr().unwrap().port();
        drop(probe);
        let end = match start.checked_add(span - 1) {
            Some(end) => end,
            None => continue,
        };
        if excluded >= start && excluded <= end {
            continue;
        }
        let mut sockets = Vec::new();
        let mut free = true;
        for port in start..=end {
            match std::net::UdpSocket::bind(("127.0.0.1", port)) {
                Ok(socket) => sockets.push(socket),
                Err(_) => {
                    free = false;
                    break;
                }
            }
        }
        drop(sockets);
        if free {
            return PortRange { start, end };
        }
    }
    panic!("could not allocate a free contiguous loopback UDP range");
}

#[tokio::test]
async fn standalone_store_runtime_in_range_serves_via_advertised_ticket() {
    if !nix_available() {
        eprintln!("skipping: nix CLI not available");
        return;
    }
    let fixture = create_fixture();
    let source_key = Arc::new(NodeKeypair::from_secret_bytes([61; 32]));
    let target_key = Arc::new(NodeKeypair::from_secret_bytes([62; 32]));
    let daemon_key = NodeKeypair::from_secret_bytes([63; 32]);
    let source_id = source_key.node_id();
    let target_id = target_key.node_id();

    // Simulate a local nod-daemon owning the stable configured fixed port.
    let daemon = IrohTransport::bind(&direct_transport(), &daemon_key)
        .await
        .unwrap();
    let occupied_port = daemon
        .endpoint()
        .bound_sockets()
        .into_iter()
        .next()
        .unwrap()
        .port();
    let range = free_loopback_range(2, occupied_port);

    let mut target_peer = peer(target_id);
    target_peer.store_serve = true;
    let mut config = node_config(
        source_id,
        BTreeMap::from([("target".to_string(), target_peer)]),
    );
    config.transport.iroh.port = occupied_port;
    config.transport.iroh.standalone_port_range = Some(range);
    config.store.nix_store_root = Some(fixture.source_store.clone());
    config.store.serve.enabled = true;
    config.store.trust.require_nix_signatures = false;
    config.store.trust.trusted_nodes = vec![target_id];
    config.capabilities.enabled = vec![NodeCapabilityId::parse("store.serve").unwrap()];
    // Keep the temp state directory alive for the whole test.
    let state_root = tempfile::tempdir().unwrap();
    config.state.root = state_root.path().to_path_buf();

    let transport = bind_standalone_serving_transport(&config, &source_key, &[])
        .await
        .unwrap();
    let socket = transport
        .endpoint()
        .bound_sockets()
        .into_iter()
        .next()
        .expect("standalone endpoint bound a socket");
    assert!(
        socket.port() >= range.start && socket.port() <= range.end,
        "bound port {} must be in {range}",
        socket.port()
    );
    assert_ne!(socket.port(), occupied_port);
    let actual_ticket = transport.ticket().unwrap().encode().unwrap();
    let parsed_ticket = IrohEndpointTicket::parse(&actual_ticket).unwrap();
    assert!(parsed_ticket
        .endpoint_addr()
        .ip_addrs()
        .any(|address| address.port() == socket.port()));

    let runtime =
        RuntimeStorePath::start(&config, Some(source_key.clone()), Some(&transport), None)
            .await
            .unwrap();
    let service = runtime.service();
    assert_eq!(
        service.options().local_ticket.as_deref(),
        Some(actual_ticket.as_str())
    );
    let reference = service
        .publish_closure(&fixture.root, "range-test", None)
        .await
        .unwrap();
    assert_eq!(
        reference.source_ticket.as_deref(),
        Some(actual_ticket.as_str())
    );
    let server = start_server_with_transport(
        &config,
        source_key.clone(),
        service.clone(),
        transport.clone(),
    )
    .await;
    assert_eq!(server.ticket, actual_ticket);

    let target_state = tempfile::tempdir().unwrap();
    let (target_transport, target_service, _) = make_target_client(
        target_key.clone(),
        &[source_id],
        vec![source_id],
        fixture.target_store.clone(),
        &target_state.path().join("target-state"),
        None,
    )
    .await;
    // The target pulls using the source-ticket advertised by the standalone
    // runtime (fallback range port), not the configured fixed port.
    let report = target_service
        .pull_closure(StoreClosurePullRequest {
            sources: vec![StorePathSource {
                node_id: source_id,
                ticket: reference.source_ticket.clone().unwrap(),
            }],
            root: fixture.root.clone(),
            closure_digest: Some(reference.closure_digest),
            idempotency_key: Some("range-pull".into()),
        })
        .await
        .unwrap();
    assert_eq!(report.paths_total, 2);
    assert_eq!(report.paths_imported, 2);
    assert_eq!(report.source_node_id, Some(source_id));
    assert!(target_service
        .ports()
        .nix
        .query_path_metadata(&fixture.root)
        .await
        .is_ok());

    let _ = target_transport.close().await;
    server.server.shutdown().await;
    let _ = server.transport.close().await;
    runtime.shutdown().await;
    daemon.close().await.unwrap();
}
