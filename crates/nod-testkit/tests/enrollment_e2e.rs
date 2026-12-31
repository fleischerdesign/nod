//! In-process loopback Iroh end-to-end test for device enrollment:
//! coordinator `NodeProtocolServer` + `EnrollmentService` + file registry store
//! and the device `EnrollmentClient` worker over a real pinned handshake.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use nod_application::enrollment::{EnrollmentOperator, EnrollmentService, TokenIssueParams};
use nod_application::remote_security::RemoteSecurityService;
use nod_domain::actor::Actor;
use nod_domain::capability::NodeDescriptor;
use nod_domain::enrollment::TokenKind;
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::identity::{IdentityState, NodeKeypair, TrustAnchors, TrustState};
use nod_domain::node_config::{
    CoordinatorConfig, CoordinatorEnrollmentConfig, IrohRelayMode, IrohTransportConfig, NodeConfig,
    TransportConfig, TrustConfig,
};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod_domain::ports::enrollment::{EnrollmentGatePort, EnrollmentProtocolHandlerPort};
use nod_domain::ports::events::EventSink;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::transport::TransportPort;
use nod_domain::time::{from_unix_secs, now};
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::{IrohRemoteNodePort, NodeProtocolServer};
use nod_infrastructure::state::{
    FileEnrollmentRegistryStore, PrivateApprovalStore, PrivateAuthorityStore,
    PrivatePlatformPolicyStore,
};
use nod_infrastructure::transport::{IrohBindOptions, IrohTransport};
use nod_node::daemon::enrollment_client::{EnrollmentClient, EnrollmentStep};

struct NoopExecutor;

#[async_trait]
impl CapabilityExecutorPort for NoopExecutor {
    async fn execute_capability(
        &self,
        _request: CapabilityRequest,
        _progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        Err(NodError::capability(
            "capability.unavailable",
            "noop executor has no capabilities",
        ))
    }

    fn descriptor(&self) -> NodeDescriptor {
        NodeDescriptor::default()
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<Event>>,
}

impl EventSink for RecordingSink {
    fn emit(&self, event: Event) {
        self.events.lock().unwrap().push(event);
    }
}

fn base_node_config() -> NodeConfig {
    NodeConfig {
        trust: TrustConfig {
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            ..Default::default()
        },
        transport: TransportConfig {
            iroh: IrohTransportConfig {
                enabled: true,
                relay_mode: IrohRelayMode::DirectOnly,
                bind_addr: Some("127.0.0.1".into()),
                ipv4: true,
                ipv6: false,
                port: 0,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

fn operator() -> EnrollmentOperator {
    EnrollmentOperator::actor(Actor {
        uid: 1000,
        user: "alice".into(),
        groups: Vec::new(),
        agent: None,
    })
}

struct CoordinatorFixture {
    _state: tempfile::TempDir,
    server: NodeProtocolServer,
    transport: Arc<IrohTransport>,
    service: Arc<EnrollmentService>,
    coordinator_key: Arc<NodeKeypair>,
    ticket: String,
}

async fn start_coordinator() -> CoordinatorFixture {
    let state = tempfile::tempdir().unwrap();
    let coordinator_key = Arc::new(NodeKeypair::from_secret_bytes([231; 32]));
    let coordinator_id = coordinator_key.node_id();
    let mut config = base_node_config();
    config.identity.node_id = Some(coordinator_id.to_hex());
    config.coordinator = Some(CoordinatorConfig {
        enabled: true,
        node_id: Some(coordinator_id.to_hex()),
        enrollment: CoordinatorEnrollmentConfig {
            enabled: true,
            ..Default::default()
        },
        ..Default::default()
    });
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &coordinator_key,
        IrohBindOptions::default(),
    )
    .await
    .unwrap();
    let ticket = transport.ticket().unwrap().encode().unwrap();
    let store = FileEnrollmentRegistryStore::new(state.path(), coordinator_id, "acme", "default");
    let service = Arc::new(
        EnrollmentService::new(
            coordinator_key.clone(),
            CoordinatorEnrollmentConfig {
                enabled: true,
                ..Default::default()
            },
            "acme",
            "default",
            Arc::new(store),
            None,
            None,
        )
        .unwrap(),
    );
    let identity_store = Arc::new(FileIdentityStateStore::for_state(state.path()));
    identity_store
        .save(&IdentityState {
            trust: TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([]),
            ),
            ..Default::default()
        })
        .unwrap();
    let remote = RemoteSecurityService::new(
        identity_store,
        Arc::new(PrivateAuthorityStore::new(state.path())),
        Arc::new(PrivateApprovalStore::new(state.path())),
        Arc::new(PrivatePlatformPolicyStore::new(state.path())),
        None,
        &config,
    )
    .unwrap();
    remote.set_enrollment_gate(service.clone() as Arc<dyn EnrollmentGatePort>);
    let security = RemoteSecurityService::protocol_context_with_handlers(
        Arc::new(remote),
        Arc::new(RwLock::new(None)),
        None,
        None,
        None,
        None,
        Some(service.clone() as Arc<dyn EnrollmentProtocolHandlerPort>),
    );
    let descriptor = NodeDescriptor {
        node_id: coordinator_id.to_hex(),
        ..Default::default()
    };
    let server = NodeProtocolServer::start(
        transport.clone(),
        config,
        coordinator_key.clone(),
        descriptor,
        Arc::new(NoopExecutor),
        security,
        None,
    )
    .await
    .unwrap();
    CoordinatorFixture {
        _state: state,
        server,
        transport,
        service,
        coordinator_key,
        ticket,
    }
}

struct DeviceFixture {
    state: tempfile::TempDir,
    key: Arc<NodeKeypair>,
    config: NodeConfig,
    transport: Arc<IrohTransport>,
    identity_store: Arc<FileIdentityStateStore>,
    events: Arc<RecordingSink>,
    token_path: std::path::PathBuf,
    console_path: std::path::PathBuf,
}

impl DeviceFixture {
    async fn new(coordinator: &CoordinatorFixture, hostname: &str) -> Self {
        let state = tempfile::tempdir().unwrap();
        let key = Arc::new(NodeKeypair::from_secret_bytes([232; 32]));
        let mut config = base_node_config();
        config.identity.key_path = Some(state.path().join("private/node.key"));
        config.identity.node_id = Some(key.node_id().to_hex());
        config.enrollment.remote = true;
        config.enrollment.token_file = Some(state.path().join("enrollment.token"));
        config.enrollment.coordinator_node_id =
            Some(coordinator.coordinator_key.node_id().to_hex());
        config.enrollment.coordinator_addresses = vec![coordinator.ticket.clone()];
        config.enrollment.display_label = Some("E2E Label".into());
        config.enrollment.retry_interval_secs = 1;
        config.enrollment.max_backoff_secs = 4;
        config.labels = BTreeMap::from([("region".into(), "eu".into())]);
        let transport = IrohTransport::bind_with_options(
            &config.transport.iroh,
            &key,
            IrohBindOptions::default(),
        )
        .await
        .unwrap();
        let identity_store = Arc::new(FileIdentityStateStore::for_state(state.path()));
        identity_store
            .save(&IdentityState {
                trust: TrustState::new(
                    Some("acme".into()),
                    Some("default".into()),
                    &TrustAnchors::new([]),
                ),
                ..Default::default()
            })
            .unwrap();
        let console_path = state.path().join("console.log");
        fs::write(&console_path, b"").unwrap();
        let token_path = config.enrollment.token_file.clone().unwrap();
        let _ = hostname;
        Self {
            state,
            key,
            config,
            transport,
            identity_store,
            events: Arc::new(RecordingSink::default()),
            token_path,
            console_path,
        }
    }

    fn write_token(&self, token: &nod_domain::enrollment::EnrollmentTokenV1) {
        fs::write(&self.token_path, serde_json::to_vec(token).unwrap()).unwrap();
        fs::set_permissions(&self.token_path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn worker(&self) -> EnrollmentClient {
        let exchange = Arc::new(IrohRemoteNodePort::new_with_transport(
            self.config.clone(),
            self.key.clone(),
            self.transport.clone(),
        ));
        EnrollmentClient::new(
            self.state.path(),
            self.config.clone(),
            self.key.clone(),
            self.identity_store.clone(),
            exchange,
        )
        .with_hostname("e2e-device")
        .with_event_sink(self.events.clone())
        .with_console_paths(vec![self.console_path.clone()])
    }

    fn status(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(self.state.path().join("enrollment-status.json")).unwrap())
            .unwrap()
    }

    fn console(&self) -> String {
        fs::read_to_string(&self.console_path).unwrap()
    }
}

async fn issue_single(
    coordinator: &CoordinatorFixture,
    host_binding: Option<&str>,
) -> nod_domain::enrollment::EnrollmentTokenV1 {
    coordinator
        .service
        .issue_token(
            TokenIssueParams {
                kind: TokenKind::SingleDevice,
                host_binding: host_binding.map(str::to_string),
                replaces_node_id: None,
                max_uses: None,
                ttl_secs: Some(3600),
                issued_by: "user:alice".into(),
            },
            &operator(),
            now(),
        )
        .await
        .unwrap()
        .token
}

#[tokio::test]
async fn loopback_device_enrolls_single_device_activates_and_records_identity() {
    let coordinator = start_coordinator().await;
    let device = DeviceFixture::new(&coordinator, "e2e-device").await;
    let token = issue_single(&coordinator, Some("e2e-device")).await;
    device.write_token(&token);
    let mut worker = device.worker();
    assert_eq!(
        worker.run_once(now()).await.unwrap(),
        EnrollmentStep::Active
    );

    let status = device.status();
    assert_eq!(status["state"], "active");
    assert_eq!(status["label"], "E2E Label");
    assert!(status["code"].is_null());
    assert_eq!(status["node_id"], device.key.node_id().to_hex());
    assert_eq!(
        status["coordinator_node_id"],
        coordinator.coordinator_key.node_id().to_hex()
    );
    assert_eq!(
        fs::metadata(device.state.path().join("enrollment-status.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    let console = device.console();
    assert!(console.contains(&format!(
        "nod-enroll: state=active code=- label=\"E2E Label\" node={} expires=-",
        &device.key.node_id().to_hex()[..12]
    )));
    assert!(!console.contains(&token.signature.to_hex()));
    assert!(!console.contains(&token.nonce.to_hex()));
    assert!(!device
        .state
        .path()
        .join("private/enrollment-pending.json")
        .exists());

    let state = device.identity_store.load().unwrap();
    let record = state.enrollment.node(&device.key.node_id()).unwrap();
    assert_eq!(record.hostname, "e2e-device");
    assert!(state.enrollment.used_tokens.is_empty());
    assert!(state.trust.anchors.is_empty());

    let devices = coordinator
        .service
        .list_devices(nod_domain::enrollment::DeviceStateFilter::Active, now())
        .await
        .unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].node_id, device.key.node_id());
    assert_eq!(devices[0].hostname, "e2e-device");
    assert_eq!(devices[0].display_label.as_str(), "E2E Label");

    let events = device.events.events.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    let events_json = serde_json::to_string(&events).unwrap();
    assert!(!events_json.contains(&token.signature.to_hex()));
    assert!(!events_json.contains(&token.nonce.to_hex()));

    coordinator.server.shutdown().await;
    let _ = coordinator.transport.close().await;
    let _ = device.transport.close().await;
}

#[tokio::test]
async fn loopback_batch_device_pends_with_code_then_accepts_active() {
    let coordinator = start_coordinator().await;
    let device = DeviceFixture::new(&coordinator, "e2e-batch").await;
    let issued = coordinator
        .service
        .issue_token(
            TokenIssueParams {
                kind: TokenKind::Batch,
                host_binding: None,
                replaces_node_id: None,
                max_uses: Some(2),
                ttl_secs: Some(3600),
                issued_by: "user:alice".into(),
            },
            &operator(),
            now(),
        )
        .await
        .unwrap();
    let token = issued.token;
    device.write_token(&token);
    let mut worker = device.worker();
    assert!(matches!(
        worker.run_once(now()).await.unwrap(),
        EnrollmentStep::Pending { .. }
    ));
    let pending_state: serde_json::Value = serde_json::from_slice(
        &fs::read(device.state.path().join("private/enrollment-pending.json")).unwrap(),
    )
    .unwrap();
    let code = pending_state["display_code"].as_str().unwrap().to_string();
    let pending = coordinator
        .service
        .list_devices(nod_domain::enrollment::DeviceStateFilter::Pending, now())
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].node_id, device.key.node_id());
    assert_eq!(pending[0].display_label.as_str(), "E2E Label");
    assert_eq!(pending[0].display_code.as_str(), code);
    let status = device.status();
    assert_eq!(status["state"], "pending");
    assert_eq!(status["code"], code.as_str());
    assert!(device.console().contains(&format!(
        "nod-enroll: state=pending code={code} label=\"E2E Label\""
    )));
    assert!(!device.console().contains(&token.signature.to_hex()));

    let accepted = coordinator
        .service
        .accept_device(
            device.key.node_id(),
            Some("accepted-e2e".into()),
            Some("profile-e2e".into()),
            &operator(),
            now(),
        )
        .await
        .unwrap();
    assert_eq!(accepted.hostname, "accepted-e2e");

    let next_poll = from_unix_secs(u64::try_from(now().timestamp() + 1).unwrap());
    assert_eq!(
        worker.run_once(next_poll).await.unwrap(),
        EnrollmentStep::Active
    );
    assert_eq!(device.status()["state"], "active");
    assert!(!device
        .state
        .path()
        .join("private/enrollment-pending.json")
        .exists());
    let state = device.identity_store.load().unwrap();
    let record = state.enrollment.node(&device.key.node_id()).unwrap();
    assert_eq!(record.hostname, "accepted-e2e");
    assert_eq!(
        state.enrollment.hostnames.get("accepted-e2e"),
        Some(&device.key.node_id())
    );
    assert_eq!(
        state
            .trust
            .nodes
            .get("accepted-e2e")
            .map(|node| node.active),
        Some(device.key.node_id())
    );
    let all_devices = coordinator
        .service
        .list_devices(nod_domain::enrollment::DeviceStateFilter::All, now())
        .await
        .unwrap();
    assert_eq!(all_devices.len(), 1);
    assert_eq!(all_devices[0].hostname, "accepted-e2e");
    assert_eq!(all_devices[0].profile.as_deref(), Some("profile-e2e"));

    coordinator.server.shutdown().await;
    let _ = coordinator.transport.close().await;
    let _ = device.transport.close().await;
}
