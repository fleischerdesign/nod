//! Real Iroh `store-path-v1` integration tests: cold/delta pull over direct
//! loopback using real Nix CLI stores, the existing `nod-node/1` node protocol
//! endpoint (no new ALPN/listener), source restart/published reload and
//! feature-negotiation rejection.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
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
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, NodeConfig, NodePeerConfig};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::StorePathNixPort;
use nod_domain::ports::store_path::StorePathSourcePort;
use nod_domain::ports::transport::{StreamPort, TransportPort};
use nod_domain::store_path::{
    StoreClosurePullRequest, StorePathSource, StorePathValidity, StoreStagingLimits,
};
use nod_domain::time::now;
use nod_infrastructure::crypto::random_nonce;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::NodeProtocolServer;
use nod_infrastructure::state::{
    PrivateApprovalStore, PrivateAuthorityStore, PrivatePlatformPolicyStore,
};
use nod_infrastructure::store_path::iroh_client::StorePathIrohClient;
use nod_infrastructure::store_path::runtime::StorePathInfrastructure;
use nod_infrastructure::store_path::server::StorePathServeRouter;
use nod_infrastructure::store_path::staging::StagingClock;
use nod_infrastructure::transport::{IrohBindOptions, IrohEndpointTicket, IrohTransport};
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
    std::fs::write(
        &root_file,
        b"root content for iroh store-path fixture with more bytes\n",
    )
    .unwrap();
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
