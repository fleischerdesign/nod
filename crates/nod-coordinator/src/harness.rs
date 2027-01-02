//! Minimal in-repo coordinator/gateway test harness over Iroh (and optional
//! TLS fallback). It is test infrastructure, not a SaaS control-plane product.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use async_trait::async_trait;
use nod_application::coordinator::CoordinatorControlPort;
use nod_application::execution::ExecutionRouter;
use nod_application::remote_security::{
    AuditForwardService, NodeProtocolSecurity, RemoteSecurityService,
};
use nod_domain::artifact::ArtifactHash;
use nod_domain::authority::AuthorityState;
use nod_domain::capability::{
    builtin, CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet, NodeDescriptor,
};
use nod_domain::errors::NodError;
use nod_domain::governance::{PolicyDocument, PolicyEffect, PolicyRule, PolicySet};
use nod_domain::host::{HostEntity, NodePeer};
use nod_domain::identity::{IdentityState, NodeId, NodeKeypair, TrustAnchors, TrustState};
use nod_domain::node_config::{
    AuthorityConfig, AuthorityKind, CapabilitiesConfig, IrohTransportConfig, NodeConfig,
    TransportConfig,
};
use nod_domain::ports::artifact::ArtifactCachePort;
use nod_domain::ports::authority::AuthorityStateStorePort;
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
    RemoteNodePort,
};
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::secret::SecretPort;
use nod_domain::ports::transport::TransportPort;
use nod_domain::secret::{
    RekeyOptions, RekeyReport, SecretBackendId, SecretCheckReport, SecretStatus,
};
use nod_domain::time::now;
use nod_infrastructure::identity_store::FileIdentityStateStore;
use nod_infrastructure::node_protocol::{IrohRemoteNodePort, NodeProtocolServer};
use nod_infrastructure::state::{
    FileCoordinatorSnapshotStore, PrivateApprovalStore, PrivateAuthorityStore,
    PrivatePlatformPolicyStore,
};
use nod_infrastructure::transport::{IrohTransport, TlsFallbackTransport};

use nod_testkit::tls_gateway::TlsTestGateway;

use crate::worker::{CoordinatorNodeRegistration, CoordinatorWorker, CoordinatorWorkerConfig};

type CapabilityHandler =
    Arc<dyn Fn(&CapabilityRequest) -> Result<serde_json::Value, NodError> + Send + Sync>;

/// In-memory executor used by harness node servers.
pub struct HarnessExecutor {
    descriptor: NodeDescriptor,
    calls: Arc<Mutex<Vec<String>>>,
    handler: Option<CapabilityHandler>,
}

impl HarnessExecutor {
    /// Builds an echo executor for `descriptor`.
    pub fn new(descriptor: NodeDescriptor, calls: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            descriptor,
            calls,
            handler: None,
        }
    }

    /// Overrides the result computation for each request.
    pub fn with_handler(mut self, handler: CapabilityHandler) -> Self {
        self.handler = Some(handler);
        self
    }

    /// Recorded capability invocations.
    pub fn calls(&self) -> Arc<Mutex<Vec<String>>> {
        self.calls.clone()
    }
}

#[async_trait]
impl CapabilityExecutorPort for HarnessExecutor {
    async fn execute_capability(
        &self,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.capability.to_string());
        if let Some(callback) = &progress {
            callback("harness", Some("executing harness capability"), Some(50));
        }
        let result = if let Some(handler) = &self.handler {
            handler(&request)?
        } else {
            serde_json::json!({
                "capability": request.capability.as_str(),
                "echo": request.arguments,
                "peer": request.peer.map(|id| id.to_hex()),
            })
        };
        Ok(CapabilityResult {
            result,
            duration_ms: Some(1),
        })
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

/// Specification for one harness node server.
#[derive(Debug, Clone)]
pub struct TestNodeSpec {
    /// Logical node name.
    pub name: String,
    /// Deterministic keypair seed byte.
    pub seed: u8,
    /// Tenant binding.
    pub tenant: Option<String>,
    /// Trust-domain binding.
    pub trust_domain: Option<String>,
    /// Trust anchors accepted by the node.
    pub trust_anchors: Vec<NodeId>,
    /// Enabled node capabilities.
    pub capabilities: Vec<String>,
    /// Desired-state authority configuration.
    pub authority: Option<AuthorityConfig>,
    /// Policy set enforced for peer/platform requests.
    pub policy: Option<PolicySet>,
    /// Optional transport override (defaults to direct loopback Iroh).
    pub transport: Option<TransportConfig>,
}

impl TestNodeSpec {
    /// Builds a default direct-Iroh test node spec.
    pub fn new(name: impl Into<String>, seed: u8) -> Self {
        Self {
            name: name.into(),
            seed,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            trust_anchors: Vec::new(),
            capabilities: vec![
                builtin::EXEC_PROBE.into(),
                builtin::EXEC_STATUS.into(),
                builtin::EXEC_BUILD.into(),
                builtin::EXEC_ACTIVATE.into(),
                builtin::EXEC_ROLLBACK.into(),
                builtin::EXEC_HEALTH.into(),
            ],
            authority: None,
            policy: None,
            transport: None,
        }
    }

    /// Sets trust anchors.
    pub fn with_trust_anchors(mut self, anchors: impl IntoIterator<Item = NodeId>) -> Self {
        self.trust_anchors = anchors.into_iter().collect();
        self
    }

    /// Sets enabled capabilities.
    pub fn with_capabilities(mut self, capabilities: impl IntoIterator<Item = String>) -> Self {
        self.capabilities = capabilities.into_iter().collect();
        self
    }

    /// Sets authority configuration.
    pub fn with_authority(mut self, authority: AuthorityConfig) -> Self {
        self.authority = Some(authority);
        self
    }

    /// Sets peer policy.
    pub fn with_policy(mut self, policy: PolicySet) -> Self {
        self.policy = Some(policy);
        self
    }

    /// Sets an explicit transport configuration.
    pub fn with_transport(mut self, transport: TransportConfig) -> Self {
        self.transport = Some(transport);
        self
    }
}

/// One running harness node server.
pub struct TestNode {
    /// Node name.
    pub name: String,
    /// Node keypair.
    pub keypair: Arc<NodeKeypair>,
    /// Node id.
    pub node_id: NodeId,
    /// Node configuration.
    pub config: NodeConfig,
    /// Policy set.
    pub policy: Option<PolicySet>,
    /// Recorded capability calls.
    pub calls: Arc<Mutex<Vec<String>>>,
    /// Executor bound to the server.
    pub executor: Arc<dyn CapabilityExecutorPort>,
    /// Node state directory.
    pub state_dir: PathBuf,
    /// Running server handle.
    pub server: Option<NodeProtocolServer>,
    /// Bound Iroh transport.
    pub transport: Option<Arc<IrohTransport>>,
    /// Current endpoint ticket.
    pub ticket: String,
    _temp: tempfile::TempDir,
}

impl std::fmt::Debug for TestNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestNode")
            .field("name", &self.name)
            .field("node_id", &self.node_id)
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

impl TestNode {
    /// Starts a node protocol server over direct loopback Iroh.
    pub async fn start_iroh(spec: TestNodeSpec) -> Result<Self, NodError> {
        let temp = tempfile::tempdir().map_err(|error| NodError::config(error.to_string()))?;
        let state_dir = temp.path().to_path_buf();
        let keypair = Arc::new(NodeKeypair::from_secret_bytes([spec.seed; 32]));
        let node_id = keypair.node_id();
        let config = node_config_for(&spec, &state_dir);
        let descriptor = node_descriptor(&config, &keypair);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let executor: Arc<dyn CapabilityExecutorPort> =
            Arc::new(HarnessExecutor::new(descriptor.clone(), calls.clone()));
        let mut node = Self {
            name: spec.name.clone(),
            keypair,
            node_id,
            config,
            policy: spec.policy.clone(),
            calls,
            executor,
            state_dir,
            server: None,
            transport: None,
            ticket: String::new(),
            _temp: temp,
        };
        node.start().await?;
        Ok(node)
    }

    /// Starts (or restarts) the node server using the same keypair and state.
    pub async fn start(&mut self) -> Result<String, NodError> {
        let identity_store = Arc::new(FileIdentityStateStore::for_state(&self.state_dir));
        let identity_state = IdentityState {
            enrollment: Default::default(),
            trust: TrustState::new(
                self.config.trust.tenant.clone(),
                self.config.trust.trust_domain.clone(),
                &self.config.peer_trust_anchors()?,
            ),
        };
        identity_store.save(&identity_state)?;
        let security = build_security(
            &self.config,
            &self.state_dir,
            identity_store,
            self.policy.clone(),
            None,
        )?;
        let transport = IrohTransport::bind(&self.config.transport.iroh, &self.keypair)
            .await
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let ticket = transport
            .ticket()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?
            .encode()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let server = NodeProtocolServer::start(
            transport.clone(),
            self.config.clone(),
            self.keypair.clone(),
            node_descriptor(&self.config, &self.keypair),
            self.executor.clone(),
            security,
            None,
        )
        .await?;
        self.transport = Some(transport);
        self.ticket = ticket.clone();
        self.server = Some(server);
        Ok(ticket)
    }

    /// Stops the server and closes the transport (simulates an offline node).
    pub async fn stop(&mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        if let Some(transport) = self.transport.take() {
            let _ = transport.close().await;
        }
    }

    /// Node peer descriptor for coordinator calls.
    pub fn peer(&self) -> NodePeer {
        NodePeer {
            host: self.name.clone(),
            node_id: Some(self.node_id),
            endpoint: Some(self.ticket.clone()),
            expected_capabilities: self.config.capabilities.enabled.to_vec(),
        }
    }

    /// Registration metadata for a coordinator worker.
    pub fn registration(&self) -> CoordinatorNodeRegistration {
        CoordinatorNodeRegistration {
            node_id: self.node_id,
            name: self.name.clone(),
            endpoint: self.ticket.clone(),
            tenant: self.config.trust.tenant.clone(),
            trust_domain: self.config.trust.trust_domain.clone(),
            capabilities: node_descriptor(&self.config, &self.keypair).capabilities,
            labels: self.config.labels.clone(),
            tags: self.config.tags.clone(),
            roles: self.config.roles.clone(),
        }
    }

    /// Reads the node's persisted authority/desired-state state.
    pub fn authority_state(&self) -> Result<AuthorityState, NodError> {
        PrivateAuthorityStore::new(&self.state_dir).load()
    }

    /// Locally revokes one node key in the persisted identity state.
    pub fn revoke_key(&self, node_id: NodeId) -> Result<(), NodError> {
        let store = FileIdentityStateStore::for_state(&self.state_dir);
        let mut state = store.load()?;
        state
            .trust
            .local_revoke(node_id, now(), "harness revocation")
            .map_err(|error| NodError::auth(error.to_string()))?;
        store.save(&state)
    }
}

/// Running test coordinator with its own Iroh endpoint, worker and gateway
/// server (for audit collection and optional `coordinate.apply` requests).
pub struct TestCoordinator {
    /// Coordinator keypair.
    pub keypair: Arc<NodeKeypair>,
    /// Coordinator node id.
    pub node_id: NodeId,
    /// Coordinator node config.
    pub config: NodeConfig,
    /// Coordinator ticket.
    pub ticket: String,
    /// Coordinator remote client.
    pub client: Arc<IrohRemoteNodePort>,
    /// Coordinator worker.
    pub worker: Arc<CoordinatorWorker>,
    /// Coordinator gateway server handle.
    pub server: Option<NodeProtocolServer>,
    /// Bound transport.
    pub transport: Option<Arc<IrohTransport>>,
    temp: tempfile::TempDir,
}

impl std::fmt::Debug for TestCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestCoordinator")
            .field("node_id", &self.node_id)
            .field("ticket", &self.ticket)
            .finish_non_exhaustive()
    }
}

/// Spec for a test coordinator/gateway.
#[derive(Debug, Clone)]
pub struct TestCoordinatorSpec {
    /// Coordinator keypair seed.
    pub seed: u8,
    /// Tenant binding.
    pub tenant: Option<String>,
    /// Trust-domain binding.
    pub trust_domain: Option<String>,
    /// Node ids trusted by the coordinator server (for audit forwarding).
    pub node_anchors: Vec<NodeId>,
    /// Policy enforced on the coordinator gateway server.
    pub policy: Option<PolicySet>,
    /// Capabilities enabled on the coordinator gateway server.
    pub capabilities: Vec<String>,
    /// Optional artifact/secret ports bound to the worker.
    pub ports: crate::worker::CoordinatorPorts,
    /// Optional transport override (defaults to direct loopback Iroh).
    pub transport: Option<TransportConfig>,
}

impl TestCoordinatorSpec {
    /// Default coordinator spec.
    pub fn new(seed: u8) -> Self {
        Self {
            seed,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            node_anchors: Vec::new(),
            policy: None,
            capabilities: vec!["coordinate.apply".into()],
            ports: Default::default(),
            transport: None,
        }
    }
}

impl TestCoordinator {
    /// Starts a coordinator worker and its Iroh gateway server. When
    /// `gateway_worker` is true, the server advertises `coordinate.apply` and
    /// forwards intent to the worker.
    pub async fn start(spec: TestCoordinatorSpec, gateway_worker: bool) -> Result<Self, NodError> {
        let temp = tempfile::tempdir().map_err(|error| NodError::config(error.to_string()))?;
        let state_dir = temp.path().to_path_buf();
        let keypair = Arc::new(NodeKeypair::from_secret_bytes([spec.seed; 32]));
        let node_id = keypair.node_id();
        let mut config = NodeConfig::default();
        config.trust.tenant = spec.tenant.clone();
        config.trust.trust_domain = spec.trust_domain.clone();
        config.trust.trust_anchors = spec.node_anchors.iter().map(|id| id.to_hex()).collect();
        config.capabilities.enabled = spec
            .capabilities
            .iter()
            .filter_map(|cap| NodeCapabilityId::parse(cap).ok())
            .collect();
        config.transport = spec.transport.clone().unwrap_or_else(direct_iroh_config);
        config.state.root = state_dir.clone();
        let transport = IrohTransport::bind(&config.transport.iroh, &keypair)
            .await
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let ticket = transport
            .ticket()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?
            .encode()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let client = Arc::new(IrohRemoteNodePort::new_with_transport(
            config.clone(),
            keypair.clone(),
            transport.clone(),
        ));
        let local_executor: Arc<dyn CapabilityExecutorPort> = Arc::new(HarnessExecutor::new(
            node_descriptor(&config, &keypair),
            Arc::new(Mutex::new(Vec::new())),
        ));
        let remote: Arc<dyn RemoteNodePort> = client.clone();
        let control: Arc<dyn CoordinatorControlPort> = client.clone();
        let router = Arc::new(ExecutionRouter::new(local_executor.clone(), remote.clone()));
        let snapshot_store = Arc::new(FileCoordinatorSnapshotStore::new(&state_dir));
        let worker = Arc::new(
            CoordinatorWorker::new(
                CoordinatorWorkerConfig::new(
                    keypair.clone(),
                    spec.tenant.clone(),
                    spec.trust_domain.clone(),
                ),
                remote,
                control,
                router,
            )
            .with_snapshot_store(Some(snapshot_store))
            .with_ports(spec.ports.clone()),
        );
        let executor: Arc<dyn CapabilityExecutorPort> = if gateway_worker {
            Arc::new(GatewayExecutor::new(
                worker.clone(),
                node_descriptor(&config, &keypair),
            ))
        } else {
            local_executor
        };
        let identity_store = Arc::new(FileIdentityStateStore::for_state(&state_dir));
        let identity_state = IdentityState {
            enrollment: Default::default(),
            trust: TrustState::new(
                spec.tenant.clone(),
                spec.trust_domain.clone(),
                &TrustAnchors::new(spec.node_anchors.iter().copied()),
            ),
        };
        identity_store.save(&identity_state)?;
        let audit_forwarder = worker.audit_collector();
        let security = build_security(
            &config,
            &state_dir,
            identity_store,
            spec.policy.clone(),
            Some(audit_forwarder),
        )?;
        let server = NodeProtocolServer::start(
            transport.clone(),
            config.clone(),
            keypair.clone(),
            node_descriptor(&config, &keypair),
            executor,
            security,
            None,
        )
        .await?;
        Ok(Self {
            keypair,
            node_id,
            config,
            ticket,
            client,
            worker,
            server: Some(server),
            transport: Some(transport),
            temp,
        })
    }

    /// Stops the coordinator server and transport.
    pub async fn stop(mut self) {
        if let Some(server) = self.server.take() {
            server.shutdown().await;
        }
        if let Some(transport) = self.transport.take() {
            let _ = transport.close().await;
        }
        let _ = &self.temp;
    }
}

/// Gateway executor handling `coordinate.apply` by driving the coordinator worker.
pub struct GatewayExecutor {
    worker: Arc<CoordinatorWorker>,
    descriptor: NodeDescriptor,
}

impl GatewayExecutor {
    /// Builds a gateway executor for `worker`.
    pub fn new(worker: Arc<CoordinatorWorker>, mut descriptor: NodeDescriptor) -> Self {
        // Ensure the gateway advertises the coordinator capability.
        let coordinate_apply = NodeCapabilityId::parse(builtin::COORDINATE_APPLY)
            .expect("builtin coordinate.apply capability id");
        if !descriptor.has_capability(&coordinate_apply) {
            if let Some(effective) = NodeCapabilitySet::builtin()
                .effective_capabilities(&[coordinate_apply], &CapabilityEnvironment::default())
                .into_iter()
                .next()
            {
                descriptor.capabilities.push(effective);
            }
        }
        Self { worker, descriptor }
    }
}

#[async_trait]
impl CapabilityExecutorPort for GatewayExecutor {
    async fn execute_capability(
        &self,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        if request.capability.as_str() != builtin::COORDINATE_APPLY {
            return Err(NodError::capability(
                "capability.unavailable",
                format!(
                    "gateway executor does not implement '{}'",
                    request.capability
                ),
            ));
        }
        if let Some(callback) = &progress {
            callback(
                "coordinate",
                Some("applying desired state through coordinator worker"),
                None,
            );
        }
        let targets: Vec<NodeId> = serde_json::from_value(
            request
                .arguments
                .get("targets")
                .cloned()
                .ok_or_else(|| NodError::config("coordinate.apply requires `targets`"))?,
        )
        .map_err(|error| NodError::config(format!("invalid coordinate.apply targets: {error}")))?;
        let desired_state = request
            .arguments
            .get("desired_state")
            .cloned()
            .ok_or_else(|| NodError::config("coordinate.apply requires `desired_state`"))?;
        let revision = request
            .arguments
            .get("revision")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| NodError::config("coordinate.apply requires `revision`"))?;
        let authority_epoch = request
            .arguments
            .get("authority_epoch")
            .and_then(serde_json::Value::as_u64);
        let now = now();
        let mut entries = Vec::new();
        for target in targets {
            entries.push(
                self.worker
                    .set_desired_state(
                        target,
                        desired_state.clone(),
                        revision,
                        authority_epoch,
                        now,
                    )
                    .await?,
            );
        }
        Ok(CapabilityResult {
            result: serde_json::to_value(entries)
                .map_err(|error| NodError::internal(error.to_string()))?,
            duration_ms: Some(1),
        })
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

/// Builds a direct-loopback Iroh transport config.
pub fn direct_iroh_config() -> TransportConfig {
    TransportConfig {
        iroh: IrohTransportConfig {
            enabled: true,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        },
        tls_fallback: None,
    }
}

/// Builds a node config for a harness node spec.
pub fn node_config_for(spec: &TestNodeSpec, state_dir: &Path) -> NodeConfig {
    NodeConfig {
        labels: BTreeMap::from([("node".into(), spec.name.clone())]),
        tags: vec!["harness".into()],
        roles: vec!["node".into()],
        trust: nod_domain::node_config::TrustConfig {
            tenant: spec.tenant.clone(),
            trust_domain: spec.trust_domain.clone(),
            trust_anchors: spec.trust_anchors.iter().map(|id| id.to_hex()).collect(),
            ..Default::default()
        },
        capabilities: CapabilitiesConfig {
            enabled: spec
                .capabilities
                .iter()
                .filter_map(|cap| NodeCapabilityId::parse(cap).ok())
                .collect(),
            ..Default::default()
        },
        transport: spec.transport.clone().unwrap_or_else(direct_iroh_config),
        state: nod_domain::node_config::StateConfig {
            root: state_dir.to_path_buf(),
            ..Default::default()
        },
        authority: spec.authority.clone(),
        ..Default::default()
    }
}

/// Builds a node descriptor for `config`/`keypair`.
pub fn node_descriptor(config: &NodeConfig, keypair: &NodeKeypair) -> NodeDescriptor {
    let environment = CapabilityEnvironment {
        nix: true,
        systemd: true,
        root: true,
        network: true,
        arch: "x86_64".into(),
        ..Default::default()
    };
    let mut descriptor = config.descriptor(
        "test",
        vec!["nod-node/1".into()],
        &NodeCapabilitySet::builtin(),
        &environment,
    );
    descriptor.node_id = keypair.node_id().to_hex();
    descriptor
}

fn build_security(
    config: &NodeConfig,
    state_dir: &Path,
    identity_store: Arc<FileIdentityStateStore>,
    policy: Option<PolicySet>,
    audit_forwarder: Option<Arc<AuditForwardService>>,
) -> Result<Arc<NodeProtocolSecurity>, NodError> {
    let approvals = Arc::new(PrivateApprovalStore::new(state_dir));
    let authority = Arc::new(PrivateAuthorityStore::new(state_dir));
    let platform = Arc::new(PrivatePlatformPolicyStore::new(state_dir));
    let service = Arc::new(RemoteSecurityService::new(
        identity_store,
        authority,
        approvals,
        platform,
        None,
        config,
    )?);
    let policy_slot = Arc::new(RwLock::new(policy.map(Arc::new)));
    Ok(RemoteSecurityService::protocol_context(
        service,
        policy_slot,
        None,
        audit_forwarder,
    ))
}

/// Builds a policy granting `actors` the listed capabilities (default deny).
pub fn allow_policy(actors: &[String], capabilities: &[String]) -> PolicySet {
    PolicySet::from_document(PolicyDocument {
        version: 1,
        default: PolicyEffect::Deny,
        approvers: Vec::new(),
        rules: vec![PolicyRule {
            id: "harness-allow".into(),
            actors: actors.to_vec(),
            capabilities: capabilities.to_vec(),
            scope: None,
            effect: PolicyEffect::Allow,
            require_plan: false,
            max_hosts: None,
            windows: Vec::new(),
            canary_hold_secs: None,
            require_canary_healthy: false,

            surfaces: Vec::new(),
            option_paths: Vec::new(),
        }],
    })
}

/// Builds authority configuration designating `coordinator` as authority.
pub fn coordinator_authority(coordinator: NodeId, tenant: Option<String>) -> AuthorityConfig {
    AuthorityConfig {
        kind: AuthorityKind::Coordinator,
        coordinator_node_id: Some(coordinator.to_hex()),
        tenant,
        authorization_keys: Vec::new(),
        max_validity_days: None,
    }
}

/// Builds a client config for a node identity talking to `trust_anchors`.
pub fn client_config(
    tenant: Option<String>,
    trust_domain: Option<String>,
    trust_anchors: &[NodeId],
) -> NodeConfig {
    NodeConfig {
        trust: nod_domain::node_config::TrustConfig {
            tenant,
            trust_domain,
            trust_anchors: trust_anchors.iter().map(|id| id.to_hex()).collect(),
            ..Default::default()
        },
        transport: direct_iroh_config(),
        ..Default::default()
    }
}

/// Test artifact cache port (in-memory).
#[derive(Debug, Default)]
pub struct TestArtifactCache {
    blobs: Mutex<BTreeMap<ArtifactHash, Vec<u8>>>,
}

#[async_trait]
impl ArtifactCachePort for TestArtifactCache {
    async fn put_bytes(&self, hash: &ArtifactHash, data: &[u8]) -> Result<(), NodError> {
        let actual = ArtifactHash::of_bytes(data);
        if &actual != hash {
            return Err(NodError::artifact(
                "artifact.hash_mismatch",
                "artifact content hash mismatch",
            ));
        }
        self.blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(*hash, data.to_vec());
        Ok(())
    }

    async fn get_bytes(&self, hash: &ArtifactHash, max_bytes: u64) -> Result<Vec<u8>, NodError> {
        let blobs = self
            .blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = blobs.get(hash).cloned().ok_or_else(|| {
            NodError::artifact(
                "artifact.not_found",
                format!("artifact {hash} is not cached"),
            )
        })?;
        if data.len() as u64 > max_bytes {
            return Err(NodError::artifact(
                "artifact.too_large",
                "artifact exceeds the requested byte limit",
            ));
        }
        Ok(data)
    }

    async fn has(&self, hash: &ArtifactHash) -> Result<bool, NodError> {
        Ok(self
            .blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(hash))
    }

    async fn remove(&self, hash: &ArtifactHash) -> Result<(), NodError> {
        self.blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(hash);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<ArtifactHash>, NodError> {
        Ok(self
            .blobs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect())
    }
}

/// Test secret port (in-memory) used by coordinator harness tests.
#[derive(Debug, Default)]
pub struct TestSecretPort {
    checks: Mutex<u64>,
    rekeys: Mutex<u64>,
}

impl TestSecretPort {
    /// Number of check calls observed.
    pub fn check_calls(&self) -> u64 {
        *self
            .checks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Number of rekey calls observed.
    pub fn rekey_calls(&self) -> u64 {
        *self
            .rekeys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[async_trait]
impl SecretPort for TestSecretPort {
    async fn check_secrets(
        &self,
        host: &HostEntity,
        _flake_path: &Path,
    ) -> Result<SecretCheckReport, NodError> {
        *self
            .checks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        Ok(SecretCheckReport {
            host_name: host.name.clone(),
            provider: SecretBackendId::parse("test").unwrap(),
            secrets_count: 1,
            valid: true,
            details: vec![SecretStatus {
                name: "fixture".into(),
                path: PathBuf::from("secrets/fixture.yaml"),
                decryptable: true,
                recipient_matched: true,
                error: None,
            }],
        })
    }

    async fn rekey_secrets(
        &self,
        host: &HostEntity,
        _flake_path: &Path,
        options: &RekeyOptions,
    ) -> Result<RekeyReport, NodError> {
        *self
            .rekeys
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) += 1;
        Ok(RekeyReport {
            host_name: host.name.clone(),
            provider: SecretBackendId::parse("test").unwrap(),
            files_rekeyed: if options.dry_run {
                Vec::new()
            } else {
                vec![PathBuf::from("secrets/fixture.yaml")]
            },
            ok: true,
            error: None,
        })
    }
}

/// Starts a node protocol server behind the loopback mTLS/HTTP2 test gateway
/// for optional TLS fallback tests. Returns the gateway and server handle.
pub async fn start_tls_node(
    spec: TestNodeSpec,
    client_key: Arc<NodeKeypair>,
    client_trust_anchors: &[NodeId],
) -> Result<
    (
        Arc<TlsTestGateway>,
        NodeProtocolServer,
        IrohRemoteNodePort,
        NodeId,
        TempDirHolder,
    ),
    NodError,
> {
    let temp = tempfile::tempdir().map_err(|error| NodError::config(error.to_string()))?;
    let state_dir = temp.path().to_path_buf();
    let keypair = Arc::new(NodeKeypair::from_secret_bytes([spec.seed; 32]));
    let node_id = keypair.node_id();
    let config = node_config_for(&spec, &state_dir);
    let descriptor = node_descriptor(&config, &keypair);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let executor: Arc<dyn CapabilityExecutorPort> =
        Arc::new(HarnessExecutor::new(descriptor.clone(), calls));
    let identity_store = Arc::new(FileIdentityStateStore::for_state(&state_dir));
    let identity_state = IdentityState {
        enrollment: Default::default(),
        trust: TrustState::new(
            config.trust.tenant.clone(),
            config.trust.trust_domain.clone(),
            &config.peer_trust_anchors()?,
        ),
    };
    identity_store.save(&identity_state)?;
    let security = build_security(
        &config,
        &state_dir,
        identity_store,
        spec.policy.clone(),
        None,
    )?;
    let gateway = TlsTestGateway::bind()
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let server = NodeProtocolServer::start(
        gateway.clone(),
        config.clone(),
        keypair.clone(),
        descriptor,
        executor,
        security,
        None,
    )
    .await?;
    let tls_transport = TlsFallbackTransport::new(
        nod_infrastructure::transport::TlsFallbackOptions {
            endpoint: gateway.url().to_string(),
            server_name: "localhost".into(),
            trust_roots_der: vec![gateway.ca_der()],
            timeout: std::time::Duration::from_secs(5),
        },
        &client_key,
    )
    .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let client_config = client_config(
        spec.tenant.clone(),
        spec.trust_domain.clone(),
        client_trust_anchors,
    );
    let client = IrohRemoteNodePort::new_with_tls(client_config, client_key, tls_transport);
    Ok((
        gateway,
        server,
        client,
        node_id,
        TempDirHolder { _temp: temp },
    ))
}

/// Holds a temp directory for TLS harness resources.
pub struct TempDirHolder {
    _temp: tempfile::TempDir,
}
