//! Node protocol session over the shared Iroh endpoint: mutual Ed25519
//! handshake and capability `OperationRequest` execution.
//!
//! Both the server (node runtime) and client (`RemoteNodePort`) use the
//! transport-neutral `nod-protocol` envelopes on one Iroh QUIC stream. The
//! server is default-deny: only configured trust anchors/peers can complete a
//! handshake, and only effective capabilities execute.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use nod_application::contract::ApiError;
use nod_application::coordinator::CoordinatorControlPort;
use nod_application::protocol_error::protocol_error_from_api;
use nod_application::remote_security::{AuditForwardSender, NodeProtocolSecurity, PeerAdmission};
use nod_domain::capability::{
    CapabilityDescriptor, EffectiveCapability, NodeCapabilitySet, NodeDescriptor, NodeLimits,
};
use nod_domain::enrollment::{EnrollmentError, EnrollmentRequestV1, EnrollmentResponseV1};
use nod_domain::errors::NodError;
use nod_domain::event::Event;
use nod_domain::governance::SignedPolicyLayer;
use nod_domain::host::NodePeer;
use nod_domain::identity::{NodeId, NodeKeypair, TrustAnchors};
use nod_domain::node_config::NodeConfig;
use nod_domain::permit::{GitOpsPermit, GitOpsPermitAck};
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
    RemoteNodePort,
};
use nod_domain::ports::enrollment::EnrollmentProtocolError;
use nod_domain::ports::shutdown::ShutdownPort;
use nod_domain::ports::store_path::StorePathServePort;
use nod_domain::ports::transport::{StreamPort, TransportEndpoint, TransportPort};
use nod_domain::release_authorization::{classify_customer_held, AuthorizationError, InboundPath};
use nod_domain::time::now;
use nod_domain::trust::Principal;
use nod_protocol::codec::{decode_payload, encode_payload, NODE_PROTOCOL_VERSION};
use nod_protocol::error::{ProtocolErrorBody, ProtocolErrorKind};
use nod_protocol::handshake::{
    create_ack, create_finish, create_hello, HandshakeError, HandshakeExpectation, NodeHelloAck,
    SessionParameters,
};
use nod_protocol::messages::{
    AuditAck, BuildCancel, BuildClaim, BuildLease, BuildLeaseAck, BuildProgress,
    BuildStepResultAck, BuildStepResultMessage, DesiredStateAck, DesiredStateUpdate, Envelope,
    LeaseAck, LeaseRenew, LeaseRevoke, Message, OperationAccepted, OperationError,
    OperationProgress, OperationRequest, OperationResult,
    StorePathChunkData as ProtocolStorePathChunkData,
    StorePathChunkEnd as ProtocolStorePathChunkEnd,
};
use nod_protocol::{
    BUILD_GRAPH_FEATURE, GIT_OPS_PERMIT_FEATURE, RELEASE_AUTHORIZATION_FEATURE,
    REMOTE_ENROLLMENT_FEATURE, STORE_PATH_FEATURE,
};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::{JoinHandle, JoinSet};

use crate::capabilities::detect_runtime_environment;
use crate::crypto::random_nonce;
use crate::transport::{
    IrohBindOptions, IrohEndpointTicket, IrohPortPolicy, IrohTransport, TlsFallbackTransport,
};

/// Baseline features every `nod-node/1` peer must negotiate.
const NODE_REQUIRED_FEATURES: &[&str] = &["capabilities-v1"];
/// Optional features advertised by this implementation.
const NODE_OPTIONAL_FEATURES: &[&str] = &[
    GIT_OPS_PERMIT_FEATURE,
    RELEASE_AUTHORIZATION_FEATURE,
    BUILD_GRAPH_FEATURE,
    STORE_PATH_FEATURE,
    REMOTE_ENROLLMENT_FEATURE,
];
const HANDSHAKE_TIMEOUT_SECS: u64 = 60;
const HANDSHAKE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const OPERATION_DEADLINE_SECS: u64 = 300;
/// Completely idle accepted connections are closed after this period so dead
/// peers are reaped; active streams keep the connection accept loop alive.
const CONNECTION_STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on any single store-path stream frame write so a slow/stalled peer
/// cannot pin export permits, leases or temp files indefinitely.
const STORE_PATH_STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);
/// Upper bound on graceful shutdown of the lazy outbound client endpoint.
/// Iroh `Endpoint::close` normally returns promptly once operations finish;
/// this keeps a wedged peer from stalling process exit indefinitely.
const CLIENT_ENDPOINT_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maps every inbound `Message` variant to a customer-held inbound path.
///
/// Exhaustive match with no wildcard arm: adding a future message variant is
/// a compile error until it is classified in the closed list.
pub(crate) fn inbound_path(message: &Message) -> InboundPath {
    match message {
        Message::GitOpsPermit(permit) => InboundPath::GitOpsPermit(permit.action),
        Message::OperationRequest(request) => {
            InboundPath::Operation(request.capability.as_str().to_string())
        }
        Message::PolicyUpdate(_) => InboundPath::PolicyUpdate,
        Message::TrustUpdate(_) => InboundPath::TrustUpdate,
        Message::KeyRevocation(_) => InboundPath::KeyRevocation,
        Message::DesiredStateUpdate(_) => InboundPath::DesiredStateUpdate,
        Message::LeaseRenew(_) => InboundPath::LeaseRenew,
        Message::LeaseRevoke(_) => InboundPath::LeaseRevoke,
        Message::BuildRequest(_)
        | Message::BuildResult(_)
        | Message::BuildLease(_)
        | Message::BuildLeaseAck(_)
        | Message::BuildClaim(_)
        | Message::BuildProgress(_)
        | Message::BuildCancel(_)
        | Message::BuildStepResult(_)
        | Message::BuildStepResultAck(_) => InboundPath::Build,
        Message::Hello(_) => InboundPath::Closed("hello"),
        Message::HelloAck(_) => InboundPath::Closed("hello_ack"),
        Message::HandshakeFinish(_) => InboundPath::Closed("handshake_finish"),
        Message::CapabilitiesGet(_) => InboundPath::Closed("capabilities_get"),
        Message::CapabilitiesUpdate(_) => InboundPath::Closed("capabilities_update"),
        Message::Heartbeat(_) => InboundPath::Closed("heartbeat"),
        Message::Presence(_) => InboundPath::Closed("presence"),
        Message::ConfigUpdate(_) => InboundPath::Closed("config_update"),
        Message::EnrollmentRequest(_) => InboundPath::Closed("enrollment_request"),
        Message::EnrollmentResponse(_) => InboundPath::Closed("enrollment_response"),
        Message::KeyRotation(_) => InboundPath::Closed("key_rotation"),
        Message::OperationAccepted(_) => InboundPath::Closed("operation_accepted"),
        Message::OperationProgress(_) => InboundPath::Closed("operation_progress"),
        Message::OperationResult(_) => InboundPath::Closed("operation_result"),
        Message::OperationError(_) => InboundPath::Closed("operation_error"),
        Message::OperationCancel(_) => InboundPath::Closed("operation_cancel"),
        Message::OperationCancelled(_) => InboundPath::Closed("operation_cancelled"),
        Message::EventSubscribe(_) => InboundPath::Closed("event_subscribe"),
        Message::Event(_) => InboundPath::Closed("event"),
        Message::EventUnsubscribe(_) => InboundPath::Closed("event_unsubscribe"),
        Message::SubscriptionAccepted(_) => InboundPath::Closed("subscription_accepted"),
        Message::SubscriptionClosed(_) => InboundPath::Closed("subscription_closed"),
        Message::StoreClosurePageRequest(_) => InboundPath::Closed("store_closure_page_request"),
        Message::StoreClosurePage(_) => InboundPath::Closed("store_closure_page"),
        Message::StorePathManifestRequest(_) => InboundPath::Closed("store_path_manifest_request"),
        Message::StorePathManifestHeader(_) => InboundPath::Closed("store_path_manifest_header"),
        Message::StorePathManifestChunkPage(_) => {
            InboundPath::Closed("store_path_manifest_chunk_page")
        }
        Message::StorePathChunkRequest(_) => InboundPath::Closed("store_path_chunk_request"),
        Message::StorePathChunkData(_) => InboundPath::Closed("store_path_chunk_data"),
        Message::StorePathChunkEnd(_) => InboundPath::Closed("store_path_chunk_end"),
        Message::AuditRecord(_) => InboundPath::Closed("audit_record"),
        Message::AuditForward(_) => InboundPath::Closed("audit_forward"),
        Message::AuditAck(_) => InboundPath::Closed("audit_ack"),
        Message::DesiredStateAck(_) => InboundPath::Closed("desired_state_ack"),
        Message::LeaseAck(_) => InboundPath::Closed("lease_ack"),
        Message::HealthProbe(_) => InboundPath::Closed("health_probe"),
        Message::HealthResult(_) => InboundPath::Closed("health_result"),
        Message::GitOpsPermitAck(_) => InboundPath::Closed("gitops_permit_ack"),
    }
}

async fn customer_held_path_gate(stream: &mut Box<dyn StreamPort>, message: &Message) -> bool {
    let path = inbound_path(message);
    let decision = classify_customer_held(path.clone());
    if decision.is_allowed() {
        return false;
    }
    let operation_id = match message {
        Message::OperationRequest(request) => request.operation_id.clone(),
        _ => "closed.path".to_string(),
    };
    send_operation_error(
        stream,
        &operation_id,
        NodError::authorization(AuthorizationError::RemotePathClosed(format!(
            "{path:?} is closed in customer-held mode"
        ))),
    )
    .await;
    let _ = stream.close().await;
    true
}

pub(crate) fn node_features() -> Vec<String> {
    NODE_REQUIRED_FEATURES
        .iter()
        .chain(NODE_OPTIONAL_FEATURES.iter())
        .map(|feature| (*feature).to_string())
        .collect()
}

pub(crate) fn required_node_features() -> Vec<String> {
    NODE_REQUIRED_FEATURES
        .iter()
        .map(|feature| (*feature).to_string())
        .collect()
}

fn require_gitops_permit_feature(features: &[String], peer_host: &str) -> Result<(), NodError> {
    if features
        .iter()
        .any(|feature| feature == GIT_OPS_PERMIT_FEATURE)
    {
        return Ok(());
    }
    Err(NodError::capability(
        "capability.version_mismatch",
        format!("peer `{peer_host}` did not negotiate protocol feature `{GIT_OPS_PERMIT_FEATURE}`"),
    ))
}

fn require_build_graph_feature(features: &[String], peer_host: &str) -> Result<(), NodError> {
    if features
        .iter()
        .any(|feature| feature == BUILD_GRAPH_FEATURE)
    {
        return Ok(());
    }
    Err(NodError::capability(
        "capability.version_mismatch",
        format!("peer `{peer_host}` did not negotiate protocol feature `{BUILD_GRAPH_FEATURE}`"),
    ))
}

fn require_release_authorization_feature(
    features: &[String],
    peer_host: &str,
) -> Result<(), NodError> {
    if features
        .iter()
        .any(|feature| feature == RELEASE_AUTHORIZATION_FEATURE)
    {
        return Ok(());
    }
    Err(NodError::capability(
        "capability.version_mismatch",
        format!(
            "peer `{peer_host}` did not negotiate protocol feature `{RELEASE_AUTHORIZATION_FEATURE}`"
        ),
    ))
}

fn require_remote_enrollment_feature(features: &[String], peer_host: &str) -> Result<(), NodError> {
    if features
        .iter()
        .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE)
    {
        return Ok(());
    }
    Err(NodError::capability(
        "capability.version_mismatch",
        format!(
            "peer `{peer_host}` did not negotiate protocol feature `{REMOTE_ENROLLMENT_FEATURE}`"
        ),
    ))
}

fn envelope(message: Message, correlation_id: Option<String>) -> Envelope {
    Envelope {
        protocol_version: NODE_PROTOCOL_VERSION,
        message_id: uuid::Uuid::new_v4().to_string(),
        correlation_id,
        sent_at: now(),
        message,
    }
}

pub(crate) async fn send_message(
    stream: &mut Box<dyn StreamPort>,
    message: Message,
    correlation_id: Option<String>,
) -> Result<(), NodError> {
    let envelope = envelope(message, correlation_id);
    let bytes = encode_payload(&envelope)
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    stream
        .send(&bytes)
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))
}

async fn send_store_stream_message(
    stream: &mut Box<dyn StreamPort>,
    message: Message,
    correlation_id: Option<String>,
) -> Result<(), NodError> {
    send_store_stream_message_with_timeout(
        stream,
        message,
        correlation_id,
        STORE_PATH_STREAM_WRITE_TIMEOUT,
    )
    .await
}

async fn send_store_stream_message_with_timeout(
    stream: &mut Box<dyn StreamPort>,
    message: Message,
    correlation_id: Option<String>,
    timeout: Duration,
) -> Result<(), NodError> {
    tokio::time::timeout(timeout, send_message(stream, message, correlation_id))
        .await
        .map_err(|_| NodError::timeout("store-path stream write timed out"))?
}

async fn send_store_operation_error(
    stream: &mut Box<dyn StreamPort>,
    operation_id: &str,
    error: NodError,
) {
    let _ = tokio::time::timeout(
        STORE_PATH_STREAM_WRITE_TIMEOUT,
        send_operation_error(stream, operation_id, error),
    )
    .await;
}

pub(crate) async fn recv_message(
    stream: &mut Box<dyn StreamPort>,
) -> Result<Option<Message>, NodError> {
    let Some(bytes) = stream
        .recv()
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?
    else {
        return Ok(None);
    };
    let envelope: Envelope = decode_payload(&bytes)
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    envelope
        .validate()
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    Ok(Some(envelope.message))
}

fn descriptors_from_descriptor(descriptor: &NodeDescriptor) -> Vec<CapabilityDescriptor> {
    descriptor
        .capabilities
        .iter()
        .map(|capability| CapabilityDescriptor {
            id: capability.id.clone(),
            version: capability.version.clone(),
            protocol_features: capability.protocol_features.clone(),
            description: format!("{} node capability", capability.id),
            requirements: Default::default(),
            limits: capability.limits.clone(),
            streams: Vec::new(),
            events: Vec::new(),
            input_schema: None,
            output_schema: None,
            stability: capability.stability,
            metadata: BTreeMap::new(),
        })
        .collect()
}

fn descriptor_from_ack(ack: &NodeHelloAck) -> NodeDescriptor {
    let capabilities = ack
        .capabilities
        .iter()
        .map(|capability| EffectiveCapability {
            id: capability.id.clone(),
            version: capability.version.clone(),
            protocol_features: capability.protocol_features.clone(),
            limits: capability.limits.clone(),
            preconditions: Vec::new(),
            stability: capability.stability,
        })
        .collect();
    NodeDescriptor {
        node_id: ack.node_id.to_hex(),
        tenant: ack.tenant.clone(),
        trust_domain: ack.trust_domain.clone(),
        labels: ack.labels.clone(),
        tags: Vec::new(),
        roles: Vec::new(),
        agent_version: String::new(),
        protocol_versions: vec![format!("nod-node/{}", ack.protocol_version)],
        capabilities,
        limits: ack.limits.clone(),
        transports: Vec::new(),
    }
}

fn session_parameters() -> SessionParameters {
    SessionParameters {
        heartbeat_interval_secs: 15,
        idle_timeout_secs: 60,
        max_in_flight: 16,
    }
}

fn negotiate_offered(offered: &[String], available: &[String]) -> Vec<String> {
    let offered: BTreeSet<&str> = offered.iter().map(String::as_str).collect();
    let available: BTreeSet<&str> = available.iter().map(String::as_str).collect();
    let mut negotiated: Vec<String> = offered
        .intersection(&available)
        .map(|value| (*value).to_string())
        .collect();
    negotiated.sort();
    negotiated
}

pub(crate) fn protocol_error_to_nod(body: &ProtocolErrorBody) -> NodError {
    let message = body.message.clone();
    if let Some(error) = EnrollmentError::from_code(&body.code) {
        return NodError::Enrollment(error);
    }
    match body.kind {
        ProtocolErrorKind::Auth => NodError::unauthorized(message),
        ProtocolErrorKind::Policy | ProtocolErrorKind::Plan | ProtocolErrorKind::Approval => {
            NodError::policy(body.code.clone(), message, body.retryable)
        }
        ProtocolErrorKind::Capability => NodError::capability(body.code.clone(), message),
        ProtocolErrorKind::Transport => NodError::transport(body.code.clone(), message),
        ProtocolErrorKind::Conflict if body.code == "host.busy" => NodError::busy(message),
        ProtocolErrorKind::Conflict => NodError::conflict(message),
        ProtocolErrorKind::Unavailable => NodError::unavailable(message),
        ProtocolErrorKind::Timeout => NodError::timeout(message),
        ProtocolErrorKind::Internal => NodError::internal(message),
    }
}

pub(crate) fn handshake_error_to_nod(error: HandshakeError) -> NodError {
    match error {
        HandshakeError::InvalidSignature
        | HandshakeError::UnknownAnchor
        | HandshakeError::TenantMismatch
        | HandshakeError::TrustDomainMismatch => NodError::unauthorized(error.to_string()),
        HandshakeError::Expired => NodError::timeout(error.to_string()),
        HandshakeError::UnsupportedVersion | HandshakeError::MissingFeature(_) => {
            NodError::capability("capability.version_mismatch", error.to_string())
        }
        other => NodError::transport("transport.protocol", other.to_string()),
    }
}

/// Running node protocol server mounted on the node's Iroh endpoint.
pub struct NodeProtocolServer {
    shutdown: watch::Sender<bool>,
    join: JoinHandle<()>,
}

impl NodeProtocolServer {
    /// Starts accepting node protocol connections from `transport`.
    pub async fn start(
        transport: Arc<dyn TransportPort>,
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        descriptor: NodeDescriptor,
        executor: Arc<dyn CapabilityExecutorPort>,
        security: Arc<NodeProtocolSecurity>,
        store_path: Option<Arc<dyn StorePathServePort>>,
    ) -> Result<Self, NodError> {
        Self::start_with_store_path(
            transport, config, keypair, descriptor, executor, security, store_path,
        )
        .await
    }

    /// Starts accepting node protocol connections with an optional store-path
    /// serving handler (`store-path-v1` core/cache scope routing).
    #[allow(clippy::too_many_arguments)]
    pub async fn start_with_store_path(
        transport: Arc<dyn TransportPort>,
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        descriptor: NodeDescriptor,
        executor: Arc<dyn CapabilityExecutorPort>,
        security: Arc<NodeProtocolSecurity>,
        store_path: Option<Arc<dyn StorePathServePort>>,
    ) -> Result<Self, NodError> {
        Self::start_with_store_path_and_idle_timeout(
            transport,
            config,
            keypair,
            descriptor,
            executor,
            security,
            store_path,
            CONNECTION_STREAM_IDLE_TIMEOUT,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_store_path_and_idle_timeout(
        transport: Arc<dyn TransportPort>,
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        mut descriptor: NodeDescriptor,
        executor: Arc<dyn CapabilityExecutorPort>,
        security: Arc<NodeProtocolSecurity>,
        store_path: Option<Arc<dyn StorePathServePort>>,
        connection_stream_idle_timeout: Duration,
    ) -> Result<Self, NodError> {
        if descriptor.node_id.is_empty() {
            descriptor.node_id = keypair.node_id().to_hex();
        }
        transport.enable_bidirectional_accept();
        let expectation = HandshakeExpectation {
            anchors: config.peer_trust_anchors()?,
            tenant: config.trust.tenant.clone(),
            trust_domain: config.trust.trust_domain.clone(),
            required_features: required_node_features(),
        };
        let capabilities = descriptors_from_descriptor(&descriptor);
        let limits = descriptor.limits.clone();
        let labels = descriptor.labels.clone();
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let join = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = transport.accept() => match accepted {
                        Ok(connection) => {
                            let keypair = keypair.clone();
                            let expectation = expectation.clone();
                            let capabilities = capabilities.clone();
                            let limits = limits.clone();
                            let labels = labels.clone();
                            let executor = executor.clone();
                            let security = security.clone();
                            let store_path = store_path.clone();
                            let mut conn_shutdown = shutdown_rx.clone();
                            connections.spawn(async move {
                                let mut streams = JoinSet::new();
                                loop {
                                    let streams_active = !streams.is_empty();
                                    tokio::select! {
                                        biased;
                                        changed = conn_shutdown.changed() => {
                                            if changed.is_err() || *conn_shutdown.borrow() {
                                                break;
                                            }
                                        }
                                        stream = tokio::time::timeout(
                                            connection_stream_idle_timeout,
                                            connection.accept_stream(),
                                        ) => match stream {
                                            Ok(Ok(stream)) => {
                                                let keypair = keypair.clone();
                                                let expectation = expectation.clone();
                                                let capabilities = capabilities.clone();
                                                let limits = limits.clone();
                                                let labels = labels.clone();
                                                let executor = executor.clone();
                                                let security = security.clone();
                                                let store_path = store_path.clone();
                                                streams.spawn(async move {
                                                    if let Err(error) = handle_server_stream(
                                                        stream,
                                                        keypair,
                                                        expectation,
                                                        capabilities,
                                                        limits,
                                                        labels,
                                                        executor,
                                                        security,
                                                        store_path,
                                                    )
                                                    .await
                                                    {
                                                        tracing::debug!(%error, "node protocol stream ended");
                                                    }
                                                });
                                            }
                                            Ok(Err(nod_domain::ports::transport::TransportError::Timeout)) => {
                                                continue;
                                            }
                                            Ok(Err(_)) => break,
                                            Err(_) if streams_active || connection.active_streams() > 0 => continue,
                                            Err(_) => {
                                                let _ = connection.close().await;
                                                break;
                                            }
                                        },
                                        Some(result) = streams.join_next(), if !streams.is_empty() => { let _ = result; }
                                    }
                                }
                                while streams.join_next().await.is_some() {}
                            });
                        }
                        Err(nod_domain::ports::transport::TransportError::Closed) => break,
                        Err(error) => {
                            tracing::debug!(%error, "node protocol accept failed");
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    },
                    Some(result) = connections.join_next(), if !connections.is_empty() => { let _ = result; }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        });
        Ok(Self { shutdown, join })
    }

    /// Stops accepting connections and waits for the accept task.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        let _ = self.join.await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_server_stream(
    mut stream: Box<dyn StreamPort>,
    keypair: Arc<NodeKeypair>,
    expectation: HandshakeExpectation,
    capabilities: Vec<CapabilityDescriptor>,
    limits: NodeLimits,
    labels: BTreeMap<String, String>,
    executor: Arc<dyn CapabilityExecutorPort>,
    security: Arc<NodeProtocolSecurity>,
    store_path: Option<Arc<dyn StorePathServePort>>,
) -> Result<(), NodError> {
    let hello = match recv_message(&mut stream).await? {
        Some(Message::Hello(hello)) => hello,
        _ => {
            let body = ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "protocol.invalid",
                "expected NodeHello",
                false,
            );
            let _ = send_message(
                &mut stream,
                Message::OperationError(OperationError {
                    operation_id: "handshake".to_string(),
                    error: body,
                }),
                None,
            )
            .await;
            let _ = stream.close().await;
            return Ok(());
        }
    };
    let now_ts = now();
    if let Err(error) = hello.verify(now_ts) {
        let body = ProtocolErrorBody::new(
            if matches!(
                error,
                HandshakeError::InvalidSignature | HandshakeError::Expired
            ) {
                ProtocolErrorKind::Auth
            } else {
                ProtocolErrorKind::Transport
            },
            "handshake.rejected",
            error.to_string(),
            false,
        );
        let _ = send_message(
            &mut stream,
            Message::OperationError(OperationError {
                operation_id: "handshake".to_string(),
                error: body,
            }),
            None,
        )
        .await;
        let _ = stream.close().await;
        return Ok(());
    }
    let features = negotiate_offered(&hello.features, &node_features());
    if expectation
        .required_features
        .iter()
        .any(|required| !features.contains(required))
    {
        let body = ProtocolErrorBody::new(
            ProtocolErrorKind::Capability,
            "capability.version_mismatch",
            "required protocol feature missing",
            false,
        );
        let _ = send_message(
            &mut stream,
            Message::OperationError(OperationError {
                operation_id: "handshake".to_string(),
                error: body,
            }),
            None,
        )
        .await;
        let _ = stream.close().await;
        return Ok(());
    }
    let admission = match security.service.verify_peer_handshake_admission(
        hello.node_id,
        hello.tenant.as_deref(),
        hello.trust_domain.as_deref(),
        &features,
        now_ts,
    ) {
        Ok(PeerAdmission::Full) => PeerAdmission::Full,
        Ok(PeerAdmission::DeliveryPeer) => PeerAdmission::DeliveryPeer,
        Ok(PeerAdmission::Limited) => PeerAdmission::Limited,
        Ok(PeerAdmission::Refused(error)) | Err(error) => {
            let api = ApiError::from(error);
            let body = protocol_error_from_api(&api);
            let _ = send_message(
                &mut stream,
                Message::OperationError(OperationError {
                    operation_id: "handshake".to_string(),
                    error: body,
                }),
                None,
            )
            .await;
            let _ = stream.close().await;
            return Ok(());
        }
    };
    let ack = match create_ack(
        &keypair,
        &hello,
        expectation.tenant.clone(),
        expectation.trust_domain.clone(),
        labels,
        capabilities,
        features,
        limits,
        random_nonce()?,
        session_parameters(),
    ) {
        Ok(ack) => ack,
        Err(error) => {
            let body = ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "handshake.failed",
                error.to_string(),
                false,
            );
            let _ = send_message(
                &mut stream,
                Message::OperationError(OperationError {
                    operation_id: "handshake".to_string(),
                    error: body,
                }),
                None,
            )
            .await;
            return Ok(());
        }
    };
    send_message(&mut stream, Message::HelloAck(ack.clone()), None).await?;
    let finish = match recv_message(&mut stream).await? {
        Some(Message::HandshakeFinish(finish)) => finish,
        _other => {
            return Ok(());
        }
    };
    if let Err(error) = finish.verify(&hello, &ack, now()) {
        let body = ProtocolErrorBody::new(
            ProtocolErrorKind::Auth,
            "handshake.rejected",
            error.to_string(),
            false,
        );
        let _ = send_message(
            &mut stream,
            Message::OperationError(OperationError {
                operation_id: "handshake".to_string(),
                error: body,
            }),
            None,
        )
        .await;
        let _ = stream.close().await;
        return Ok(());
    }
    let session = nod_protocol::handshake::NegotiatedSession {
        protocol_version: ack.protocol_version,
        peer_node_id: hello.node_id,
        tenant: hello.tenant.clone(),
        trust_domain: hello.trust_domain.clone(),
        features: ack.features.clone(),
        session: ack.session.clone(),
        initiator_nonce: hello.nonce,
        responder_nonce: ack.nonce,
        hello_digest: ack.hello_digest.clone(),
        ack_digest: finish.ack_digest.clone(),
    };

    if admission == PeerAdmission::Limited {
        let Some(message) = recv_message(&mut stream).await? else {
            let _ = stream.close().await;
            return Ok(());
        };
        if security.service.is_customer_held()
            && customer_held_path_gate(&mut stream, &message).await
        {
            return Ok(());
        }
        match Some(message) {
            Some(Message::EnrollmentRequest(request)) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE)
                {
                    send_enrollment_error(
                        &mut stream,
                        EnrollmentProtocolError::new(EnrollmentError::CapabilityVersionMismatch),
                    )
                    .await;
                } else {
                    match security.enrollment_handler.clone() {
                        Some(handler) => match handler
                            .handle_enrollment(*request, session.peer_node_id, now())
                            .await
                        {
                            Ok(response) => {
                                let _ = send_message(
                                    &mut stream,
                                    Message::EnrollmentResponse(Box::new(response)),
                                    None,
                                )
                                .await;
                            }
                            Err(failure) => {
                                send_enrollment_error(&mut stream, failure).await;
                            }
                        },
                        None => {
                            send_enrollment_error(
                                &mut stream,
                                EnrollmentProtocolError::new(EnrollmentError::Disabled),
                            )
                            .await;
                        }
                    }
                }
            }
            Some(_) => {
                let body = ProtocolErrorBody::new(
                    ProtocolErrorKind::Auth,
                    "enrollment.session_limited",
                    "enrollment session permits only one enrollment request",
                    false,
                );
                let _ = send_message(
                    &mut stream,
                    Message::OperationError(OperationError {
                        operation_id: "enrollment".to_string(),
                        error: body,
                    }),
                    None,
                )
                .await;
            }
            None => {}
        }
        let _ = stream.close().await;
        return Ok(());
    }

    loop {
        let Some(message) = recv_message(&mut stream).await? else {
            break;
        };
        if security.service.is_customer_held()
            && customer_held_path_gate(&mut stream, &message).await
        {
            break;
        }
        match message {
            Message::EnrollmentRequest(request) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "enrollment",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!(
                                "protocol feature `{REMOTE_ENROLLMENT_FEATURE}` was not negotiated"
                            ),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.enrollment_handler.clone() else {
                    send_enrollment_error(
                        &mut stream,
                        EnrollmentProtocolError::new(EnrollmentError::Disabled),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                };
                match handler
                    .handle_enrollment_retry(*request, session.peer_node_id, now())
                    .await
                {
                    Ok(response) => {
                        let _ = send_message(
                            &mut stream,
                            Message::EnrollmentResponse(Box::new(response)),
                            None,
                        )
                        .await;
                    }
                    Err(failure) => {
                        send_enrollment_error(&mut stream, failure).await;
                    }
                }
                let _ = stream.close().await;
                break;
            }
            Message::OperationRequest(request) => {
                let now_ts = now();
                if let Err(error) = request.verify_signature(now_ts) {
                    send_operation_error(
                        &mut stream,
                        &request.operation_id,
                        NodError::auth(error.to_string()),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let signed = request.to_signed_request();
                let policy = security
                    .policy_slot
                    .read()
                    .ok()
                    .and_then(|guard| guard.clone());
                if let Err(error) = security
                    .service
                    .authorize_signed_request_claims(
                        &signed,
                        policy.as_deref(),
                        Some(session.peer_node_id),
                        now_ts,
                    )
                    .await
                {
                    send_operation_error(&mut stream, &request.operation_id, error).await;
                    let _ = stream.close().await;
                    break;
                }
                handle_server_operation(
                    &mut stream,
                    *request,
                    session.peer_node_id,
                    executor.clone(),
                )
                .await?;
            }
            Message::PolicyUpdate(update) => {
                let layer = SignedPolicyLayer {
                    version: update.version,
                    policy: update.policy.clone(),
                    tenant: update.tenant.clone(),
                    trust_domain: update.trust_domain.clone(),
                    issued_at: update.issued_at,
                    expires_at: update.expires_at,
                    nonce: update.nonce,
                    signer: update.signer,
                    signature: update.signature,
                };
                match security.service.apply_policy_update(&layer, now()).await {
                    Ok(applied) => {
                        let base = security
                            .policy_slot
                            .read()
                            .ok()
                            .and_then(|guard| guard.clone());
                        let next = base
                            .as_deref()
                            .cloned()
                            .unwrap_or_default()
                            .with_platform(applied);
                        if let Ok(mut slot) = security.policy_slot.write() {
                            *slot = Some(Arc::new(next));
                        }
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "policy.update", error).await;
                    }
                }
            }
            Message::AuditForward(forward) => {
                let batch_id = forward.batch_id.clone();
                let ack = match &security.audit_forwarder {
                    Some(forwarder) => {
                        match forwarder.accept_forward(&forward, session.peer_node_id, now()) {
                            Ok(ack) => ack,
                            Err(error) => {
                                let api = ApiError::from(error);
                                let body = protocol_error_from_api(&api);
                                AuditAck {
                                    batch_id,
                                    through_sequence: 0,
                                    accepted: false,
                                    error: Some(body),
                                }
                            }
                        }
                    }
                    None => AuditAck {
                        batch_id,
                        through_sequence: 0,
                        accepted: false,
                        error: Some(ProtocolErrorBody::new(
                            ProtocolErrorKind::Unavailable,
                            "audit.forward_unavailable",
                            "audit forwarding is not configured on this node",
                            false,
                        )),
                    },
                };
                send_message(&mut stream, Message::AuditAck(ack), None).await?;
            }
            Message::KeyRotation(statement) => {
                if let Err(error) = security.service.apply_rotation(&statement, now()).await {
                    send_operation_error(&mut stream, "identity.rotation", error).await;
                }
            }
            Message::TrustUpdate(update) => {
                if let Err(error) = security.service.apply_trust_update(&update, now()).await {
                    send_operation_error(&mut stream, "trust.update", error).await;
                }
            }
            Message::KeyRevocation(list) => {
                if let Err(error) = security.service.apply_revocation_list(&list, now()).await {
                    send_operation_error(&mut stream, "identity.revocation", error).await;
                }
            }
            Message::DesiredStateUpdate(update) => {
                match security.service.apply_desired_state(&update, now()).await {
                    Ok(record) => {
                        send_message(
                            &mut stream,
                            Message::DesiredStateAck(DesiredStateAck {
                                version: record.version,
                                authority_epoch: record.authority_epoch,
                                revision: record.revision,
                                accepted: true,
                                error: None,
                            }),
                            None,
                        )
                        .await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "authority.desired_state", error).await;
                    }
                }
            }
            Message::LeaseRenew(renew) => match security.service.renew_lease(&renew, now()).await {
                Ok(()) => {
                    send_message(
                        &mut stream,
                        Message::LeaseAck(LeaseAck {
                            lease_id: renew.lease_id.clone(),
                            authority_epoch: renew.authority_epoch,
                            accepted: true,
                            error: None,
                        }),
                        None,
                    )
                    .await?;
                }
                Err(error) => {
                    send_operation_error(&mut stream, "authority.lease_renew", error).await;
                }
            },
            Message::LeaseRevoke(revoke) => {
                match security.service.revoke_lease(&revoke, now()).await {
                    Ok(()) => {
                        send_message(
                            &mut stream,
                            Message::LeaseAck(LeaseAck {
                                lease_id: revoke.lease_id.clone(),
                                authority_epoch: revoke.authority_epoch,
                                accepted: true,
                                error: None,
                            }),
                            None,
                        )
                        .await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "authority.lease_revoke", error).await;
                    }
                }
            }
            Message::GitOpsPermit(permit) => {
                let permit = *permit;
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == GIT_OPS_PERMIT_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "gitops.permit",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!(
                                "protocol feature `{GIT_OPS_PERMIT_FEATURE}` was not negotiated"
                            ),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                if (permit.release_authorization.is_some() || security.service.is_customer_held())
                    && !session
                        .features
                        .iter()
                        .any(|feature| feature == RELEASE_AUTHORIZATION_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "gitops.permit",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!(
                                "protocol feature `{RELEASE_AUTHORIZATION_FEATURE}` was not negotiated"
                            ),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                match security
                    .service
                    .accept_gitops_permit(&permit, Some(session.peer_node_id), now())
                    .await
                {
                    Ok(ack) => {
                        if let Some(sink) = &security.event_sink {
                            if ack.accepted {
                                sink.emit(Event::GitOpsPermitAccepted {
                                    permit_id: permit.permit_id.clone(),
                                    target: permit.target_host.clone(),
                                    action: permit.action.as_str().to_string(),
                                    sequence: permit.sequence,
                                    authority_epoch: permit.authority_epoch,
                                    plan_hash: permit.plan_hash.clone(),
                                });
                                if let Some(authorization) = &permit.release_authorization {
                                    sink.emit(Event::ReleaseAuthorizationAccepted {
                                        authorization_id: authorization.authorization_id.clone(),
                                        release: authorization.release,
                                        signer: authorization
                                            .signatures
                                            .first()
                                            .map(|entry| entry.signer.to_hex())
                                            .unwrap_or_default(),
                                        authorization_digest: authorization
                                            .digest()
                                            .unwrap_or_default(),
                                        permit_id: permit.permit_id.clone(),
                                        target: permit.target_host.clone(),
                                    });
                                }
                            } else {
                                sink.emit(Event::GitOpsPermitRejected {
                                    permit_id: permit.permit_id.clone(),
                                    target: Some(permit.target_host.clone()),
                                    code: ack
                                        .code
                                        .clone()
                                        .unwrap_or_else(|| "gitops.permit_rejected".into()),
                                    detail: ack
                                        .message
                                        .clone()
                                        .unwrap_or_else(|| "permit rejected".into()),
                                });
                                if security.service.is_customer_held()
                                    || permit.release_authorization.is_some()
                                {
                                    sink.emit(Event::ReleaseAuthorizationRejected {
                                        permit_id: permit.permit_id.clone(),
                                        target: Some(permit.target_host.clone()),
                                        code: ack
                                            .code
                                            .clone()
                                            .unwrap_or_else(|| "gitops.permit_rejected".into()),
                                        detail: ack
                                            .message
                                            .clone()
                                            .unwrap_or_else(|| "permit rejected".into()),
                                    });
                                }
                            }
                        }
                        send_message(
                            &mut stream,
                            Message::GitOpsPermitAck(ack),
                            Some(permit.permit_id.clone()),
                        )
                        .await?;
                    }
                    Err(error) => {
                        let api = ApiError::from(error);
                        let ack = GitOpsPermitAck::rejected(
                            &permit,
                            api.body.code.clone(),
                            api.body.message.clone(),
                        );
                        if let Some(sink) = &security.event_sink {
                            sink.emit(Event::GitOpsPermitRejected {
                                permit_id: permit.permit_id.clone(),
                                target: Some(permit.target_host.clone()),
                                code: api.body.code.clone(),
                                detail: api.body.message.clone(),
                            });
                            if security.service.is_customer_held()
                                || permit.release_authorization.is_some()
                            {
                                sink.emit(Event::ReleaseAuthorizationRejected {
                                    permit_id: permit.permit_id.clone(),
                                    target: Some(permit.target_host.clone()),
                                    code: api.body.code.clone(),
                                    detail: api.body.message.clone(),
                                });
                            }
                        }
                        send_message(
                            &mut stream,
                            Message::GitOpsPermitAck(ack),
                            Some(permit.permit_id.clone()),
                        )
                        .await?;
                    }
                }
            }
            Message::BuildLease(lease) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.lease",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.build_handler.clone() else {
                    send_operation_error(
                        &mut stream,
                        "build.lease",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                    continue;
                };
                match handler
                    .handle_build_lease(*lease, session.peer_node_id, now())
                    .await
                {
                    Ok(ack) => {
                        send_message(&mut stream, Message::BuildLeaseAck(ack), None).await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "build.lease", error).await;
                    }
                }
            }
            Message::BuildLeaseAck(_ack) => {
                if let Some(sink) = &security.event_sink {
                    let _ = sink;
                }
                send_operation_error(
                    &mut stream,
                    "build.lease_ack",
                    NodError::capability(
                        "capability.unavailable",
                        "unexpected build lease acknowledgement on server stream",
                    ),
                )
                .await;
            }
            Message::BuildClaim(claim) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.claim",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.build_handler.clone() else {
                    send_operation_error(
                        &mut stream,
                        "build.claim",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                    continue;
                };
                match handler
                    .handle_build_claim(*claim, session.peer_node_id, now())
                    .await
                {
                    Ok(Some(lease)) => {
                        send_message(&mut stream, Message::BuildLease(Box::new(lease)), None)
                            .await?;
                    }
                    Ok(None) => {
                        send_operation_error(
                            &mut stream,
                            "build.claim",
                            NodError::build(nod_domain::build::BuildError::NoEligibleBuilder(
                                "no lease available for claim".into(),
                            )),
                        )
                        .await;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "build.claim", error).await;
                    }
                }
            }
            Message::BuildProgress(progress) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.progress",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.build_handler.clone() else {
                    send_operation_error(
                        &mut stream,
                        "build.progress",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                    continue;
                };
                match handler
                    .handle_build_progress(*progress, session.peer_node_id, now())
                    .await
                {
                    Ok(()) => {
                        send_message(
                            &mut stream,
                            Message::OperationResult(OperationResult {
                                operation_id: "build.progress".into(),
                                idempotency_key: "build.progress".into(),
                                completed_at: now(),
                                result: serde_json::json!({}),
                                duration_ms: None,
                            }),
                            None,
                        )
                        .await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "build.progress", error).await;
                    }
                }
            }
            Message::BuildCancel(cancel) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.cancel",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.build_handler.clone() else {
                    send_operation_error(
                        &mut stream,
                        "build.cancel",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                    continue;
                };
                match handler
                    .handle_build_cancel(*cancel, session.peer_node_id, now())
                    .await
                {
                    Ok(()) => {
                        send_message(
                            &mut stream,
                            Message::OperationResult(OperationResult {
                                operation_id: "build.cancel".into(),
                                idempotency_key: "build.cancel".into(),
                                completed_at: now(),
                                result: serde_json::json!({}),
                                duration_ms: None,
                            }),
                            None,
                        )
                        .await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "build.cancel", error).await;
                    }
                }
            }
            Message::BuildStepResult(result) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.result",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                let Some(handler) = security.build_handler.clone() else {
                    send_operation_error(
                        &mut stream,
                        "build.result",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                    continue;
                };
                match handler
                    .handle_build_step_result(*result, session.peer_node_id, now())
                    .await
                {
                    Ok(ack) => {
                        send_message(&mut stream, Message::BuildStepResultAck(ack), None).await?;
                    }
                    Err(error) => {
                        send_operation_error(&mut stream, "build.result", error).await;
                    }
                }
            }
            Message::BuildStepResultAck(ack) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == BUILD_GRAPH_FEATURE)
                {
                    send_operation_error(
                        &mut stream,
                        "build.result_ack",
                        NodError::capability(
                            "capability.version_mismatch",
                            format!("protocol feature `{BUILD_GRAPH_FEATURE}` was not negotiated"),
                        ),
                    )
                    .await;
                    let _ = stream.close().await;
                    break;
                }
                if let Some(handler) = security.build_handler.clone() {
                    match handler
                        .handle_build_step_result_ack(ack, session.peer_node_id, now())
                        .await
                    {
                        Ok(()) => {
                            send_message(
                                &mut stream,
                                Message::OperationResult(OperationResult {
                                    operation_id: "build.result_ack".into(),
                                    idempotency_key: "build.result_ack".into(),
                                    completed_at: now(),
                                    result: serde_json::json!({}),
                                    duration_ms: None,
                                }),
                                None,
                            )
                            .await?;
                        }
                        Err(error) => {
                            send_operation_error(&mut stream, "build.result_ack", error).await;
                        }
                    }
                } else {
                    send_operation_error(
                        &mut stream,
                        "build.result_ack",
                        NodError::capability(
                            "capability.unavailable",
                            "distributed build handler is not configured on this node",
                        ),
                    )
                    .await;
                }
            }
            Message::StoreClosurePageRequest(request) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == STORE_PATH_FEATURE)
                {
                    send_store_feature_error(&mut stream, &request.request_id).await;
                    continue;
                }
                let Some(handler) = &store_path else {
                    send_store_capability_unavailable(&mut stream, &request.request_id).await;
                    continue;
                };
                let request_id = request.request_id.clone();
                match handler.closure_page(session.peer_node_id, request).await {
                    Ok(page) => {
                        if send_store_stream_message(
                            &mut stream,
                            Message::StoreClosurePage(page),
                            Some(request_id),
                        )
                        .await
                        .is_err()
                        {
                            let _ = stream.close().await;
                            break;
                        }
                    }
                    Err(error) => {
                        send_store_operation_error(&mut stream, &request_id, error.into()).await;
                    }
                }
            }
            Message::StorePathManifestRequest(request) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == STORE_PATH_FEATURE)
                {
                    send_store_feature_error(&mut stream, &request.request_id).await;
                    continue;
                }
                let Some(handler) = &store_path else {
                    send_store_capability_unavailable(&mut stream, &request.request_id).await;
                    continue;
                };
                let request_id = request.request_id.clone();
                match handler.manifest_stream(session.peer_node_id, request).await {
                    Ok(mut manifest) => {
                        let header = manifest.header().clone();
                        if send_store_stream_message(
                            &mut stream,
                            Message::StorePathManifestHeader(header),
                            Some(request_id.clone()),
                        )
                        .await
                        .is_err()
                        {
                            let _ = manifest.close().await;
                            let _ = stream.close().await;
                            break;
                        }
                        let mut failure: Option<NodError> = None;
                        loop {
                            match manifest.next_page().await {
                                Ok(Some(page)) => {
                                    if send_store_stream_message(
                                        &mut stream,
                                        Message::StorePathManifestChunkPage(page),
                                        Some(request_id.clone()),
                                    )
                                    .await
                                    .is_err()
                                    {
                                        let _ = manifest.close().await;
                                        let _ = stream.close().await;
                                        return Ok(());
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    failure = Some(error.into());
                                    break;
                                }
                            }
                        }
                        let _ = manifest.close().await;
                        if let Some(error) = failure {
                            send_store_operation_error(&mut stream, &request_id, error).await;
                        }
                    }
                    Err(error) => {
                        send_store_operation_error(&mut stream, &request_id, error.into()).await;
                    }
                }
            }
            Message::StorePathChunkRequest(request) => {
                if !session
                    .features
                    .iter()
                    .any(|feature| feature == STORE_PATH_FEATURE)
                {
                    send_store_feature_error(&mut stream, &request.request_id).await;
                    continue;
                }
                let Some(handler) = &store_path else {
                    send_store_capability_unavailable(&mut stream, &request.request_id).await;
                    continue;
                };
                let request_id = request.request_id.clone();
                match handler.chunks(session.peer_node_id, request).await {
                    Ok(mut chunks) => {
                        let bandwidth = chunks.bandwidth_limit_bytes_per_sec();
                        let mut chunks_sent = 0u32;
                        let mut bytes_sent = 0u64;
                        let mut failure: Option<NodError> = None;
                        loop {
                            match chunks.next_chunk().await {
                                Ok(Some(chunk)) => {
                                    let encoded = base64::engine::general_purpose::STANDARD
                                        .encode(&chunk.data);
                                    let message = ProtocolStorePathChunkData {
                                        request_id: chunk.request_id,
                                        scope: chunk.scope,
                                        store_path: chunk.store_path,
                                        manifest_hash: chunk.manifest_hash,
                                        chunk_index: chunk.chunk_index,
                                        content_hash: chunk.content_hash,
                                        raw_len: chunk.raw_len,
                                        data_base64: encoded,
                                    };
                                    if let Err(error) = send_store_stream_message(
                                        &mut stream,
                                        Message::StorePathChunkData(message),
                                        Some(request_id.clone()),
                                    )
                                    .await
                                    {
                                        let _ = chunks.close().await;
                                        let _ = stream.close().await;
                                        return Err(error);
                                    }
                                    chunks_sent = chunks_sent.saturating_add(1);
                                    bytes_sent = bytes_sent.saturating_add(chunk.raw_len);
                                    if bandwidth > 0 && chunk.raw_len > 0 {
                                        let nanos = ((u128::from(chunk.raw_len) * 1_000_000_000)
                                            / u128::from(bandwidth))
                                        .min(u128::from(u64::MAX))
                                            as u64;
                                        if nanos > 0 {
                                            tokio::time::sleep(Duration::from_nanos(nanos)).await;
                                        }
                                    }
                                }
                                Ok(None) => break,
                                Err(error) => {
                                    failure = Some(error.into());
                                    break;
                                }
                            }
                        }
                        let _ = chunks.close().await;
                        if let Some(error) = failure {
                            send_store_operation_error(&mut stream, &request_id, error).await;
                        } else if send_store_stream_message(
                            &mut stream,
                            Message::StorePathChunkEnd(ProtocolStorePathChunkEnd {
                                request_id: request_id.clone(),
                                chunks_sent,
                                bytes_sent,
                            }),
                            Some(request_id),
                        )
                        .await
                        .is_err()
                        {
                            let _ = stream.close().await;
                            break;
                        }
                    }
                    Err(error) => {
                        send_store_operation_error(&mut stream, &request_id, error.into()).await;
                    }
                }
            }
            _ => {
                let body = ProtocolErrorBody::new(
                    ProtocolErrorKind::Transport,
                    "protocol.invalid",
                    "unexpected message for this session",
                    false,
                );
                let _ = send_message(
                    &mut stream,
                    Message::OperationError(OperationError {
                        operation_id: "unknown".to_string(),
                        error: body,
                    }),
                    None,
                )
                .await;
                let _ = stream.close().await;
                break;
            }
        }
    }
    Ok(())
}

async fn send_store_feature_error(stream: &mut Box<dyn StreamPort>, request_id: &str) {
    let _ = send_store_stream_message(
        stream,
        Message::OperationError(OperationError {
            operation_id: request_id.to_string(),
            error: ProtocolErrorBody::new(
                ProtocolErrorKind::Unavailable,
                "store.unavailable.feature",
                format!("protocol feature `{STORE_PATH_FEATURE}` was not negotiated"),
                false,
            ),
        }),
        Some(request_id.to_string()),
    )
    .await;
}

async fn send_store_capability_unavailable(stream: &mut Box<dyn StreamPort>, request_id: &str) {
    let _ = send_store_stream_message(
        stream,
        Message::OperationError(OperationError {
            operation_id: request_id.to_string(),
            error: ProtocolErrorBody::new(
                ProtocolErrorKind::Capability,
                "capability.unavailable",
                "store-path serving is not enabled on this node",
                false,
            ),
        }),
        Some(request_id.to_string()),
    )
    .await;
}

async fn send_operation_error(
    stream: &mut Box<dyn StreamPort>,
    operation_id: &str,
    error: NodError,
) {
    let api = ApiError::from(error);
    let body = protocol_error_from_api(&api);
    let _ = send_message(
        stream,
        Message::OperationError(OperationError {
            operation_id: operation_id.to_string(),
            error: body,
        }),
        Some(operation_id.to_string()),
    )
    .await;
}

async fn send_enrollment_error(stream: &mut Box<dyn StreamPort>, failure: EnrollmentProtocolError) {
    let api = ApiError::from(NodError::Enrollment(failure.error));
    let mut body = protocol_error_from_api(&api);
    if let Some(retry_after_secs) = failure.retry_after_secs {
        body = body.with_details(serde_json::json!({
            "retry_after_secs": retry_after_secs
        }));
    }
    let _ = send_message(
        stream,
        Message::OperationError(OperationError {
            operation_id: "enrollment".to_string(),
            error: body,
        }),
        Some("enrollment".to_string()),
    )
    .await;
}

async fn handle_server_operation(
    stream: &mut Box<dyn StreamPort>,
    request: OperationRequest,
    peer: NodeId,
    executor: Arc<dyn CapabilityExecutorPort>,
) -> Result<(), NodError> {
    request
        .validate()
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    let operation_id = request.operation_id.clone();
    if now() > request.deadline {
        let error = NodError::timeout("operation deadline elapsed");
        let api = ApiError::from(error);
        let body = protocol_error_from_api(&api);
        let _ = send_message(
            stream,
            Message::OperationError(OperationError {
                operation_id,
                error: body,
            }),
            None,
        )
        .await;
        let _ = stream.close().await;
        return Ok(());
    }
    send_message(
        stream,
        Message::OperationAccepted(OperationAccepted {
            operation_id: operation_id.clone(),
            accepted_at: now(),
            deadline: request.deadline,
        }),
        Some(operation_id.clone()),
    )
    .await?;

    let capability_request = CapabilityRequest {
        operation_id: request.operation_id.clone(),
        idempotency_key: request.idempotency_key.clone(),
        capability: request.capability.clone(),
        capability_version: request.capability_version.clone(),
        target: request.target.clone(),
        arguments: request.arguments.clone(),
        actor_chain: request.actor_chain.clone(),
        plan_hash: request.plan_hash.clone(),
        delegation_grant: request.delegation_grant.clone(),
        approval_assertion: request.approval_assertion.clone(),
        authority_epoch: request.authority_epoch,
        deadline: Some(request.deadline),
        peer: Some(peer),
    };
    let (progress_tx, mut progress_rx) = mpsc::unbounded_channel::<OperationProgress>();
    let progress: CapabilityProgressCallback = Arc::new(move |step, message, percent| {
        let _ = progress_tx.send(OperationProgress {
            operation_id: operation_id.clone(),
            sequence: 0,
            step: step.to_string(),
            host: None,
            message: message.map(ToOwned::to_owned),
            percent,
        });
    });
    let mut sequence = 0u64;
    let mut future = Box::pin(executor.execute_capability(capability_request, Some(progress)));
    let result = loop {
        tokio::select! {
            result = &mut future => break result,
            Some(mut progress) = progress_rx.recv() => {
                sequence += 1;
                progress.sequence = sequence;
                if send_message(stream, Message::OperationProgress(progress), Some(request.operation_id.clone())).await.is_err() {
                    // Client disconnected; finish execution without streaming.
                    break future.await;
                }
            }
        }
    };
    let correlation = request.operation_id.clone();
    match result {
        Ok(result) => {
            send_message(
                stream,
                Message::OperationResult(OperationResult {
                    operation_id: request.operation_id,
                    idempotency_key: request.idempotency_key,
                    completed_at: now(),
                    result: result.result,
                    duration_ms: result.duration_ms,
                }),
                Some(correlation),
            )
            .await?;
        }
        Err(error) => {
            let api = ApiError::from(error);
            let body = protocol_error_from_api(&api);
            send_message(
                stream,
                Message::OperationError(OperationError {
                    operation_id: request.operation_id,
                    error: body,
                }),
                Some(correlation),
            )
            .await?;
        }
    }
    Ok(())
}

/// Client implementing `RemoteNodePort` over the local node's Iroh endpoint.
pub struct IrohRemoteNodePort {
    config: NodeConfig,
    keypair: Arc<NodeKeypair>,
    descriptor: NodeDescriptor,
    transport: Mutex<Option<Arc<IrohTransport>>>,
    tls_transport: Option<Arc<TlsFallbackTransport>>,
    owns_transport: bool,
}

impl IrohRemoteNodePort {
    /// Builds a remote node client for the local node identity/config.
    ///
    /// The Iroh endpoint is bound lazily on first use with an ephemeral local
    /// UDP port: this client only dials peers and never serves inbound
    /// node-protocol or storage traffic, so it must not conflict with a local
    /// `nod-daemon` that owns the configured fixed bind port. Serving runtimes
    /// use [`Self::new_with_transport`] with their shared runtime endpoint.
    pub fn new(config: NodeConfig, keypair: Arc<NodeKeypair>) -> Self {
        let environment = detect_runtime_environment(&config);
        let mut descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec![format!("nod-node/{NODE_PROTOCOL_VERSION}")],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        descriptor.node_id = keypair.node_id().to_hex();
        Self {
            config,
            keypair,
            descriptor,
            transport: Mutex::new(None),
            tls_transport: None,
            owns_transport: true,
        }
    }

    /// Builds a remote node client that reuses an already bound Iroh endpoint.
    pub fn new_with_transport(
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<IrohTransport>,
    ) -> Self {
        let environment = detect_runtime_environment(&config);
        let mut descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec![format!("nod-node/{NODE_PROTOCOL_VERSION}")],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        descriptor.node_id = keypair.node_id().to_hex();
        Self {
            config,
            keypair,
            descriptor,
            transport: Mutex::new(Some(transport)),
            tls_transport: None,
            owns_transport: false,
        }
    }

    /// Builds a remote node client that speaks the node protocol over the
    /// outbound TLS fallback transport.
    pub fn new_with_tls(
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<TlsFallbackTransport>,
    ) -> Self {
        let environment = detect_runtime_environment(&config);
        let mut descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec![format!("nod-node/{NODE_PROTOCOL_VERSION}")],
            &NodeCapabilitySet::builtin(),
            &environment,
        );
        descriptor.node_id = keypair.node_id().to_hex();
        Self {
            config,
            keypair,
            descriptor,
            transport: Mutex::new(None),
            tls_transport: Some(transport),
            owns_transport: false,
        }
    }

    /// Gracefully closes the lazy outbound Iroh endpoint owned by this client.
    ///
    /// The endpoint is taken out of the lazy slot once and closed through
    /// [`IrohTransport::close`], which drains connections and endpoint actors
    /// so dropping the last handle does not log an ungraceful-abort warning.
    /// Repeated calls are no-ops. Clients built with
    /// [`Self::new_with_transport`] or [`Self::new_with_tls`] do not own the
    /// endpoint and are left untouched: the daemon or CLI serving runtime
    /// owns and closes its shared endpoint.
    pub async fn shutdown(&self) {
        if !self.owns_transport {
            return;
        }
        let transport = self.transport.lock().await.take();
        if let Some(transport) = transport {
            let result =
                tokio::time::timeout(CLIENT_ENDPOINT_CLOSE_TIMEOUT, transport.close()).await;
            if result.is_err() {
                tracing::debug!(
                    timeout_secs = CLIENT_ENDPOINT_CLOSE_TIMEOUT.as_secs(),
                    "lazy client Iroh endpoint close timed out"
                );
            }
        }
    }

    async fn transport(&self) -> Result<Arc<IrohTransport>, NodError> {
        let mut slot = self.transport.lock().await;
        if let Some(transport) = slot.as_ref() {
            return Ok(transport.clone());
        }
        if !self.config.transport.iroh.enabled {
            return Err(NodError::transport(
                "transport.unavailable",
                "transport.iroh is not enabled for the local node client",
            ));
        }
        // Outbound-only client endpoint: no NodeProtocolServer accept loop or
        // store serving is attached to this lazy transport, peer connections
        // are dialed with the peer's NodeAddr, and a running runtime's fixed
        // listener and existing bidirectional connections are reused through
        // new_with_transport rather than this endpoint. Binding port 0
        // preserves the configured bind IP/IP family/relay mode/identity
        // without competing with a local nod-daemon for its advertised port.
        let transport = IrohTransport::bind_with_options(
            &self.config.transport.iroh,
            &self.keypair,
            IrohBindOptions {
                port_policy: IrohPortPolicy::Ephemeral,
                ..Default::default()
            },
        )
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        *slot = Some(transport.clone());
        Ok(transport)
    }

    fn expectation(&self, target: NodeId) -> HandshakeExpectation {
        HandshakeExpectation {
            anchors: TrustAnchors::new([target]),
            tenant: self.config.trust.tenant.clone(),
            trust_domain: self.config.trust.trust_domain.clone(),
            required_features: required_node_features(),
        }
    }

    async fn handshake(
        &self,
        mut stream: Box<dyn StreamPort>,
        target: NodeId,
    ) -> Result<(Box<dyn StreamPort>, NodeHelloAck), NodError> {
        let hello = create_hello(
            &self.keypair,
            vec![NODE_PROTOCOL_VERSION],
            self.config.trust.tenant.clone(),
            self.config.trust.trust_domain.clone(),
            self.descriptor.labels.clone(),
            descriptors_from_descriptor(&self.descriptor),
            node_features(),
            self.descriptor.limits.clone(),
            random_nonce()?,
            now() + chrono::Duration::seconds(HANDSHAKE_TIMEOUT_SECS as i64),
        )
        .map_err(handshake_error_to_nod)?;
        send_message(&mut stream, Message::Hello(hello.clone()), None).await?;
        let ack = match recv_message(&mut stream).await? {
            Some(Message::HelloAck(ack)) => ack,
            Some(Message::OperationError(error)) => {
                return Err(protocol_error_to_nod(&error.error))
            }
            _ => {
                return Err(NodError::transport(
                    "transport.protocol",
                    "expected NodeHelloAck",
                ))
            }
        };
        let expected = self.expectation(target);
        ack.verify(&hello, &expected, now())
            .map_err(handshake_error_to_nod)?;
        let finish = create_finish(&self.keypair, &hello, &ack).map_err(handshake_error_to_nod)?;
        send_message(&mut stream, Message::HandshakeFinish(finish), None).await?;
        Ok((stream, ack))
    }

    fn should_retry_reused_handshake(error: &NodError) -> bool {
        matches!(
            error,
            NodError::Transport { .. } | NodError::Timeout { .. } | NodError::Unavailable { .. }
        )
    }

    async fn open_session(
        &self,
        peer: &NodePeer,
    ) -> Result<(Box<dyn StreamPort>, NodeHelloAck), NodError> {
        let named_peer = self.config.peers.get(&peer.host);
        let pinned_peer = peer
            .node_id
            .and_then(|node_id| self.config.peer_by_node_id(&node_id));
        let endpoint = peer
            .endpoint
            .clone()
            .or_else(|| named_peer.and_then(|configured| configured.endpoint.clone()))
            .or_else(|| pinned_peer.and_then(|configured| configured.endpoint.clone()));
        let endpoint = endpoint.as_deref().ok_or_else(|| {
            NodError::transport(
                "transport.unavailable",
                format!("peer `{}` has no endpoint ticket", peer.host),
            )
        })?;
        let configured_node_id = peer.node_id.or_else(|| {
            named_peer
                .and_then(|configured| configured.node_id().ok())
                .or_else(|| pinned_peer.and_then(|configured| configured.node_id().ok()))
        });
        if let Some(tls) = &self.tls_transport {
            let target = configured_node_id.ok_or_else(|| {
                NodError::transport(
                    "transport.unavailable",
                    format!("TLS peer `{}` requires a pinned node id", peer.host),
                )
            })?;
            let connection = tokio::time::timeout(
                Duration::from_secs(10),
                tls.connect(&TransportEndpoint::new(endpoint.to_string())),
            )
            .await
            .map_err(|_| NodError::transport("transport.unavailable", "connect timed out"))?
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
            let stream = connection
                .open_stream()
                .await
                .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
            return self.handshake(stream, target).await;
        }
        let ticket = IrohEndpointTicket::parse(endpoint).map_err(|error| {
            NodError::transport(
                "transport.unavailable",
                format!("invalid peer endpoint for `{}`: {error}", peer.host),
            )
        })?;
        let ticket_node_id = ticket
            .node_id()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let target = match configured_node_id {
            Some(node_id) => {
                if node_id != ticket_node_id {
                    return Err(NodError::unauthorized(format!(
                        "peer `{}` ticket node id does not match pinned node id",
                        peer.host
                    )));
                }
                node_id
            }
            None => ticket_node_id,
        };
        let transport = self.transport().await?;
        let encoded = ticket
            .encode()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let mut gave_up = None;
        for attempt in 0..2 {
            let reused = transport.has_live_connection_to(ticket.endpoint_addr());
            let result: Result<(Box<dyn StreamPort>, NodeHelloAck), NodError> = async {
                let connection = tokio::time::timeout(
                    Duration::from_secs(10),
                    transport.connect(&TransportEndpoint::new(encoded.clone())),
                )
                .await
                .map_err(|_| NodError::transport("transport.unavailable", "connect timed out"))?
                .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
                let stream = connection.open_stream().await.map_err(|error| {
                    NodError::transport("transport.unavailable", error.to_string())
                })?;
                let handshake = self.handshake(stream, target);
                if reused {
                    tokio::time::timeout(HANDSHAKE_ATTEMPT_TIMEOUT, handshake)
                        .await
                        .map_err(|_| NodError::timeout("peer handshake timed out"))?
                } else {
                    handshake.await
                }
            }
            .await;
            match result {
                Ok(session) => return Ok(session),
                Err(error)
                    if attempt == 0 && reused && Self::should_retry_reused_handshake(&error) =>
                {
                    transport.evict_connection_to(ticket.endpoint_addr());
                    gave_up = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(gave_up.unwrap_or_else(|| {
            NodError::transport("transport.unavailable", "peer connection retry failed")
        }))
    }
}

impl IrohRemoteNodePort {
    /// Performs one remote-enrollment exchange: handshake, feature check, one
    /// request and exactly one response or typed error, then closes the stream.
    pub async fn exchange_enrollment(
        &self,
        peer: &NodePeer,
        request: EnrollmentRequestV1,
    ) -> Result<EnrollmentResponseV1, NodError> {
        let (mut stream, ack) = self.open_session(peer).await?;
        if let Err(error) = require_remote_enrollment_feature(&ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::EnrollmentRequest(Box::new(request)),
            Some("enrollment".to_string()),
        )
        .await?;
        let reply = recv_message(&mut stream).await?;
        let result = match reply {
            Some(Message::EnrollmentResponse(response)) => Ok(*response),
            Some(Message::OperationError(error)) => Err(protocol_error_to_nod(&error.error)),
            Some(_) => Err(NodError::transport(
                "transport.protocol",
                "unexpected message during enrollment exchange",
            )),
            None => Err(NodError::transport(
                "transport.unavailable",
                "peer closed the enrollment stream before responding",
            )),
        };
        let _ = stream.close().await;
        result
    }

    /// Sends one audit forwarding batch and waits for the peer acknowledgement.
    pub async fn send_audit_forward(
        &self,
        peer: &NodePeer,
        forward: nod_protocol::messages::AuditForward,
    ) -> Result<AuditAck, NodError> {
        let (mut stream, _ack) = self.open_session(peer).await?;
        send_message(&mut stream, Message::AuditForward(forward), None).await?;
        loop {
            let Some(message) = recv_message(&mut stream).await? else {
                return Err(NodError::transport(
                    "transport.unavailable",
                    "peer closed the audit stream before acknowledgement",
                ));
            };
            match message {
                Message::AuditAck(ack) => return Ok(ack),
                Message::OperationError(error) => return Err(protocol_error_to_nod(&error.error)),
                _ => {}
            }
        }
    }

    /// Sends a signed desired-state update and waits for the node acknowledgement.
    pub async fn send_desired_state(
        &self,
        peer: &NodePeer,
        update: &DesiredStateUpdate,
    ) -> Result<DesiredStateAck, NodError> {
        let (mut stream, _ack) = self.open_session(peer).await?;
        send_message(
            &mut stream,
            Message::DesiredStateUpdate(update.clone()),
            None,
        )
        .await?;
        loop {
            let Some(message) = recv_message(&mut stream).await? else {
                return Err(NodError::transport(
                    "transport.unavailable",
                    "peer closed the desired-state stream before acknowledgement",
                ));
            };
            match message {
                Message::DesiredStateAck(ack) => return Ok(ack),
                Message::OperationError(error) => return Err(protocol_error_to_nod(&error.error)),
                _ => {}
            }
        }
    }

    /// Sends a signed lease renewal and waits for the node acknowledgement.
    pub async fn renew_lease(
        &self,
        peer: &NodePeer,
        renew: &LeaseRenew,
    ) -> Result<LeaseAck, NodError> {
        let (mut stream, _ack) = self.open_session(peer).await?;
        send_message(&mut stream, Message::LeaseRenew(renew.clone()), None).await?;
        loop {
            let Some(message) = recv_message(&mut stream).await? else {
                return Err(NodError::transport(
                    "transport.unavailable",
                    "peer closed the lease stream before acknowledgement",
                ));
            };
            match message {
                Message::LeaseAck(ack) => return Ok(ack),
                Message::OperationError(error) => return Err(protocol_error_to_nod(&error.error)),
                _ => {}
            }
        }
    }

    /// Sends a signed lease revocation and waits for the node acknowledgement.
    pub async fn revoke_lease(
        &self,
        peer: &NodePeer,
        revoke: &LeaseRevoke,
    ) -> Result<LeaseAck, NodError> {
        let (mut stream, _ack) = self.open_session(peer).await?;
        send_message(&mut stream, Message::LeaseRevoke(revoke.clone()), None).await?;
        loop {
            let Some(message) = recv_message(&mut stream).await? else {
                return Err(NodError::transport(
                    "transport.unavailable",
                    "peer closed the lease stream before acknowledgement",
                ));
            };
            match message {
                Message::LeaseAck(ack) => return Ok(ack),
                Message::OperationError(error) => return Err(protocol_error_to_nod(&error.error)),
                _ => {}
            }
        }
    }
    /// Sends a signed pull permit and waits for the target acknowledgement.
    pub async fn send_gitops_permit(
        &self,
        peer: &NodePeer,
        permit: &GitOpsPermit,
    ) -> Result<GitOpsPermitAck, NodError> {
        let (mut stream, ack) = self.open_session(peer).await?;
        if let Err(error) = require_gitops_permit_feature(&ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        if permit.release_authorization.is_some() {
            if let Err(error) = require_release_authorization_feature(&ack.features, &peer.host) {
                let _ = stream.close().await;
                return Err(error);
            }
        }
        send_message(
            &mut stream,
            Message::GitOpsPermit(Box::new(permit.clone())),
            Some(permit.permit_id.clone()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Err(NodError::transport(
                "transport.unavailable",
                "peer closed the pull-permit stream before acknowledgement",
            ));
        };
        match message {
            Message::GitOpsPermitAck(ack) => {
                if ack.permit_id != permit.permit_id {
                    return Err(NodError::transport(
                        "transport.protocol",
                        "pull-permit acknowledgement id mismatch",
                    ));
                }
                Ok(ack)
            }
            Message::OperationError(error) => Err(protocol_error_to_nod(&error.error)),
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during permit acknowledgement",
            )),
        }
    }

    /// Sends a signed build lease and waits for the builder acknowledgement.
    pub async fn send_build_lease(
        &self,
        peer: &NodePeer,
        lease: &BuildLease,
    ) -> Result<BuildLeaseAck, NodError> {
        let (mut stream, handshake_ack) = self.open_session(peer).await?;
        if let Err(error) = require_build_graph_feature(&handshake_ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::BuildLease(Box::new(lease.clone())),
            Some(lease.lease_id.to_string()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Err(NodError::transport(
                "transport.unavailable",
                "peer closed the build-lease stream before acknowledgement",
            ));
        };
        match message {
            Message::BuildLeaseAck(ack) => {
                if ack.lease_id != lease.lease_id {
                    return Err(NodError::transport(
                        "transport.protocol",
                        "build lease acknowledgement id mismatch",
                    ));
                }
                Ok(ack)
            }
            Message::OperationError(error) => Err(protocol_error_to_nod(&error.error)),
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during build lease acknowledgement",
            )),
        }
    }

    /// Sends a signed build cancellation and waits for best-effort handling.
    pub async fn send_build_cancel(
        &self,
        peer: &NodePeer,
        cancel: &BuildCancel,
    ) -> Result<(), NodError> {
        let (mut stream, handshake_ack) = self.open_session(peer).await?;
        if let Err(error) = require_build_graph_feature(&handshake_ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::BuildCancel(Box::new(cancel.clone())),
            Some(cancel.lease_id.to_string()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Ok(());
        };
        match message {
            Message::OperationResult(_) => Ok(()),
            Message::OperationError(error) => Err(protocol_error_to_nod(&error.error)),
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during build cancellation",
            )),
        }
    }

    /// Sends builder progress/renewal and waits for coordinator handling.
    pub async fn send_build_progress(
        &self,
        peer: &NodePeer,
        progress: &BuildProgress,
    ) -> Result<(), NodError> {
        let (mut stream, handshake_ack) = self.open_session(peer).await?;
        if let Err(error) = require_build_graph_feature(&handshake_ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::BuildProgress(Box::new(progress.clone())),
            Some(progress.lease_id.to_string()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Err(NodError::transport(
                "transport.unavailable",
                "peer closed the build-progress stream before acknowledgement",
            ));
        };
        match message {
            Message::OperationResult(_) => Ok(()),
            Message::OperationError(error) => Err(protocol_error_to_nod(&error.error)),
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during build progress",
            )),
        }
    }

    /// Sends a signed terminal step result and waits for coordinator ack.
    pub async fn send_build_step_result(
        &self,
        peer: &NodePeer,
        result: &BuildStepResultMessage,
    ) -> Result<BuildStepResultAck, NodError> {
        let (mut stream, handshake_ack) = self.open_session(peer).await?;
        if let Err(error) = require_build_graph_feature(&handshake_ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::BuildStepResult(Box::new(result.clone())),
            Some(result.step_id.to_string()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Err(NodError::transport(
                "transport.unavailable",
                "peer closed the build-result stream before acknowledgement",
            ));
        };
        match message {
            Message::BuildStepResultAck(ack) => Ok(ack),
            Message::OperationError(error) => Err(protocol_error_to_nod(&error.error)),
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during build result acknowledgement",
            )),
        }
    }

    /// Sends a builder pull-mode claim returning an offered lease when one is
    /// available, or `None` for a typed no-work refusal.
    pub async fn send_build_claim(
        &self,
        peer: &NodePeer,
        claim: &BuildClaim,
    ) -> Result<Option<BuildLease>, NodError> {
        let (mut stream, handshake_ack) = self.open_session(peer).await?;
        if let Err(error) = require_build_graph_feature(&handshake_ack.features, &peer.host) {
            let _ = stream.close().await;
            return Err(error);
        }
        send_message(
            &mut stream,
            Message::BuildClaim(Box::new(claim.clone())),
            Some(claim.claim_id.clone()),
        )
        .await?;
        let Some(message) = recv_message(&mut stream).await? else {
            return Ok(None);
        };
        match message {
            Message::BuildLease(lease) => Ok(Some(*lease)),
            Message::OperationError(error) => {
                let mapped = protocol_error_to_nod(&error.error);
                if matches!(
                    &mapped,
                    NodError::Build(nod_domain::build::BuildError::NoEligibleBuilder(_))
                ) || error.error.code == "build.no_eligible_builder"
                {
                    Ok(None)
                } else {
                    Err(mapped)
                }
            }
            _ => Err(NodError::transport(
                "transport.protocol",
                "unexpected protocol message during build claim",
            )),
        }
    }
}

#[async_trait]
impl ShutdownPort for IrohRemoteNodePort {
    async fn shutdown(&self) {
        IrohRemoteNodePort::shutdown(self).await;
    }
}

#[async_trait]
impl AuditForwardSender for IrohRemoteNodePort {
    async fn send_audit_forward(
        &self,
        peer: &NodePeer,
        forward: nod_protocol::messages::AuditForward,
    ) -> Result<AuditAck, NodError> {
        IrohRemoteNodePort::send_audit_forward(self, peer, forward).await
    }
}

#[async_trait]
impl CoordinatorControlPort for IrohRemoteNodePort {
    async fn send_desired_state(
        &self,
        peer: &NodePeer,
        update: &DesiredStateUpdate,
    ) -> Result<DesiredStateAck, NodError> {
        IrohRemoteNodePort::send_desired_state(self, peer, update).await
    }

    async fn renew_lease(&self, peer: &NodePeer, renew: &LeaseRenew) -> Result<LeaseAck, NodError> {
        IrohRemoteNodePort::renew_lease(self, peer, renew).await
    }

    async fn revoke_lease(
        &self,
        peer: &NodePeer,
        revoke: &LeaseRevoke,
    ) -> Result<LeaseAck, NodError> {
        IrohRemoteNodePort::revoke_lease(self, peer, revoke).await
    }
}

#[async_trait]
impl RemoteNodePort for IrohRemoteNodePort {
    async fn execute_capability(
        &self,
        peer: &NodePeer,
        request: CapabilityRequest,
        progress: Option<CapabilityProgressCallback>,
    ) -> Result<CapabilityResult, NodError> {
        let (mut stream, ack) = self.open_session(peer).await?;
        let advertised = descriptor_from_ack(&ack);
        let Some(capability) = advertised.capability(&request.capability) else {
            return Err(NodError::capability(
                "capability.unavailable",
                format!(
                    "peer `{}` does not advertise capability `{}`",
                    peer.host, request.capability
                ),
            ));
        };
        if let Some(version) = &request.capability_version {
            if version != &capability.version {
                return Err(NodError::capability(
                    "capability.version_mismatch",
                    format!(
                        "peer `{}` advertises {} version {}, required {version}",
                        peer.host, request.capability, capability.version
                    ),
                ));
            }
        }
        let actor_chain = if request.actor_chain.is_empty() {
            vec![Principal::node(
                self.keypair.node_id(),
                self.config.trust.tenant.clone(),
            )]
        } else {
            request.actor_chain.clone()
        };
        let deadline = request
            .deadline
            .unwrap_or_else(|| now() + chrono::Duration::seconds(OPERATION_DEADLINE_SECS as i64));
        let mut operation = OperationRequest {
            operation_id: request.operation_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            capability: request.capability.clone(),
            capability_version: request.capability_version.clone(),
            target: request.target.clone(),
            arguments: request.arguments.clone(),
            actor_chain,
            delegation_grant: request.delegation_grant.clone(),
            plan_hash: request.plan_hash.clone(),
            approval_assertion: request.approval_assertion.clone(),
            authority_epoch: request.authority_epoch,
            tenant: self.config.trust.tenant.clone(),
            trust_domain: self.config.trust.trust_domain.clone(),
            issued_at: now(),
            nonce: random_nonce()?,
            signer: self.keypair.node_id(),
            deadline,
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        operation
            .sign(&self.keypair)
            .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
        send_message(
            &mut stream,
            Message::OperationRequest(Box::new(operation)),
            Some(request.operation_id.clone()),
        )
        .await?;
        loop {
            let Some(message) = recv_message(&mut stream).await? else {
                return Err(NodError::transport(
                    "transport.unavailable",
                    "peer closed the operation stream before a terminal result",
                ));
            };
            match message {
                Message::OperationAccepted(_) => {}
                Message::OperationProgress(progress_message) => {
                    if let Some(callback) = &progress {
                        callback(
                            &progress_message.step,
                            progress_message.message.as_deref(),
                            progress_message.percent,
                        );
                    }
                }
                Message::OperationResult(result) => {
                    if result.operation_id != request.operation_id {
                        return Err(NodError::transport(
                            "transport.protocol",
                            "operation result id mismatch",
                        ));
                    }
                    return Ok(CapabilityResult {
                        result: result.result,
                        duration_ms: result.duration_ms,
                    });
                }
                Message::OperationError(error) => {
                    if error.operation_id == "handshake"
                        || error.operation_id == request.operation_id
                    {
                        return Err(protocol_error_to_nod(&error.error));
                    }
                    return Err(NodError::transport(
                        "transport.protocol",
                        "operation error id mismatch",
                    ));
                }
                _ => {
                    return Err(NodError::transport(
                        "transport.protocol",
                        "unexpected protocol message during operation",
                    ))
                }
            }
        }
    }

    async fn descriptor(&self, peer: &NodePeer) -> Result<NodeDescriptor, NodError> {
        let (_stream, ack) = self.open_session(peer).await?;
        Ok(descriptor_from_ack(&ack))
    }

    async fn send_gitops_permit(
        &self,
        peer: &NodePeer,
        permit: GitOpsPermit,
    ) -> Result<GitOpsPermitAck, NodError> {
        IrohRemoteNodePort::send_gitops_permit(self, peer, &permit).await
    }
}

/// Converts a peer's protocol error body into the shared domain error.
pub fn node_error_from_protocol(body: &ProtocolErrorBody) -> NodError {
    protocol_error_to_nod(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_application::enrollment::{EnrollmentOperator, EnrollmentService, TokenIssueParams};
    use nod_application::remote_security::RemoteSecurityService;
    use nod_domain::actor::Actor;
    use nod_domain::capability::{
        builtin, CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet,
    };
    use nod_domain::enrollment::{
        DisplayCode, DisplayLabel, EnrollmentResponseStatus, EnrollmentTokenV1, TokenKind,
    };
    use nod_domain::identity::{Nonce, Signature};
    use nod_domain::node_config::{
        CapabilitiesConfig, CoordinatorConfig, CoordinatorEnrollmentConfig, IrohTransportConfig,
        NodeConfig, TransportConfig,
    };
    use nod_domain::ports::capability_executor::CapabilityResult;
    use nod_domain::ports::enrollment::{EnrollmentGatePort, EnrollmentProtocolHandlerPort};
    use nod_domain::ports::transport::TransportError;
    use nod_protocol::messages::Heartbeat;
    use serde_json::json;

    struct EchoExecutor {
        descriptor: NodeDescriptor,
        calls: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl CapabilityExecutorPort for EchoExecutor {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.calls.lock().await.push(request.capability.to_string());
            if let Some(callback) = &progress {
                callback("echo", Some("working"), Some(50));
            }
            if request.capability.as_str() == builtin::EXEC_ROLLBACK {
                return Err(NodError::capability(
                    "capability.unavailable",
                    "rollback not configured",
                ));
            }
            Ok(CapabilityResult {
                result: json!({ "echo": request.arguments, "peer": request.peer.map(|id| id.to_hex()) }),
                duration_ms: Some(7),
            })
        }

        fn descriptor(&self) -> NodeDescriptor {
            self.descriptor.clone()
        }
    }

    fn iroh_config() -> NodeConfig {
        NodeConfig {
            trust: nod_domain::node_config::TrustConfig {
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                ..Default::default()
            },
            capabilities: CapabilitiesConfig {
                enabled: vec![
                    NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                    NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
                ],
                ..Default::default()
            },
            transport: TransportConfig {
                iroh: IrohTransportConfig {
                    enabled: true,
                    bind_addr: Some("127.0.0.1".into()),
                    ipv4: true,
                    ipv6: false,
                    ..Default::default()
                },
                tls_fallback: None,
            },
            ..Default::default()
        }
    }

    fn descriptor(config: &NodeConfig, keypair: &NodeKeypair) -> NodeDescriptor {
        let mut env = CapabilityEnvironment {
            nix: true,
            systemd: true,
            root: true,
            network: true,
            arch: "x86_64".into(),
            ..Default::default()
        };
        env.transports.insert("iroh".into());
        let mut descriptor = config.descriptor(
            env!("CARGO_PKG_VERSION"),
            vec!["nod-node/1".into()],
            &NodeCapabilitySet::builtin(),
            &env,
        );
        descriptor.node_id = keypair.node_id().to_hex();
        descriptor
    }

    fn test_policy(
        peer_ids: &[NodeId],
        capabilities: &[&str],
    ) -> nod_domain::governance::PolicySet {
        nod_domain::governance::PolicySet::from_document(nod_domain::governance::PolicyDocument {
            version: 1,
            default: nod_domain::governance::PolicyEffect::Deny,
            approvers: Vec::new(),
            rules: peer_ids
                .iter()
                .map(|peer| nod_domain::governance::PolicyRule {
                    id: format!("peer-{}", peer.to_hex()),
                    actors: vec![format!("node:{}", peer.to_hex())],
                    capabilities: capabilities
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect(),
                    scope: None,
                    effect: nod_domain::governance::PolicyEffect::Allow,
                    require_plan: false,
                    max_hosts: None,
                    windows: Vec::new(),
                    canary_hold_secs: None,
                    require_canary_healthy: false,

                    surfaces: Vec::new(),
                    option_paths: Vec::new(),
                })
                .collect(),
        })
    }

    async fn start_test_protocol_server(
        keypair: Arc<NodeKeypair>,
        config: NodeConfig,
        transport: Arc<IrohTransport>,
        trusted_peers: &[NodeId],
        capabilities: &[&str],
        executor: Arc<dyn CapabilityExecutorPort>,
        idle_timeout: Duration,
    ) -> (NodeProtocolServer, tempfile::TempDir) {
        let descriptor = descriptor(&config, &keypair);
        let state = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            state.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new(trusted_peers.iter().copied()),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(state.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(state.path()));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(state.path()));
        let policy = Arc::new(test_policy(trusted_peers, capabilities));
        let policy_slot = Arc::new(std::sync::RwLock::new(Some(policy)));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform,
                None,
                &config,
            )
            .unwrap(),
        );
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context(
            service,
            policy_slot,
            None,
            None,
        );
        let server = NodeProtocolServer::start_with_store_path_and_idle_timeout(
            transport,
            config,
            keypair,
            descriptor,
            executor,
            security,
            None,
            idle_timeout,
        )
        .await
        .unwrap();
        (server, state)
    }

    struct ReverseCall {
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<IrohTransport>,
        coordinator: NodePeer,
        coordinator_id: NodeId,
        timeout: Duration,
        evicted: Arc<std::sync::atomic::AtomicBool>,
    }

    struct SlowReverseExecutor {
        descriptor: NodeDescriptor,
        reverse: std::sync::OnceLock<ReverseCall>,
    }

    #[async_trait]
    impl CapabilityExecutorPort for SlowReverseExecutor {
        async fn execute_capability(
            &self,
            request: CapabilityRequest,
            progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            if request.capability.as_str() != builtin::EXEC_PROBE {
                return Err(NodError::capability(
                    "capability.unavailable",
                    "slow test executor only supports exec.probe",
                ));
            }
            if !request
                .arguments
                .get("slow")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            {
                return Ok(CapabilityResult {
                    result: json!({"reachable": true}),
                    duration_ms: None,
                });
            }
            // Stay active longer than the short connection accept-loop idle
            // timeout used by the test, emitting progress frames meanwhile.
            for tick in 1..=6u8 {
                if let Some(callback) = &progress {
                    callback("slow", Some("working"), Some(tick * 10));
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            let reverse = self.reverse.get().expect("reverse call configured");
            let client = IrohRemoteNodePort::new_with_transport(
                reverse.config.clone(),
                reverse.keypair.clone(),
                reverse.transport.clone(),
            );
            let reverse_request = CapabilityRequest::new(
                NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                "coordinator",
                json!({"reverse": true}),
            );
            let reverse_result = tokio::time::timeout(
                reverse.timeout,
                client.execute_capability(&reverse.coordinator, reverse_request, None),
            )
            .await;
            let reverse_result = match reverse_result {
                Ok(Ok(result)) => result.result,
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    // Reproduce the stale reused connection eviction a client
                    // performs after its handshake attempt times out.
                    reverse
                        .evicted
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    reverse.transport.evict_connection(reverse.coordinator_id);
                    return Err(NodError::timeout(
                        "reverse operation stream was not accepted before timeout",
                    ));
                }
            };
            Ok(CapabilityResult {
                result: json!({"slow": true, "reverse": reverse_result}),
                duration_ms: Some(500),
            })
        }

        fn descriptor(&self) -> NodeDescriptor {
            self.descriptor.clone()
        }
    }

    #[tokio::test]
    async fn active_operation_stream_keeps_connection_accepting_reverse_streams_past_idle_timeout()
    {
        // Regression: the connection accept loop must account for explicitly
        // initiated (outbound) streams on a reused connection. Otherwise a
        // long operation whose connection is quiet on the accept side lets the
        // accept loop stop after the idle timeout, a reused store-path/peer
        // stream is never accepted, and the client evicts the connection,
        // killing the coordinator's in-flight operation stream.
        let coordinator_key = Arc::new(NodeKeypair::from_secret_bytes([101; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([102; 32]));
        let coordinator_id = coordinator_key.node_id();
        let target_id = target_key.node_id();
        let idle_timeout = Duration::from_millis(100);

        let mut coordinator_config = iroh_config();
        coordinator_config.trust.trust_anchors = vec![target_id.to_hex()];
        let mut target_config = iroh_config();
        target_config.trust.trust_anchors = vec![coordinator_id.to_hex()];

        let coordinator_transport =
            IrohTransport::bind(&coordinator_config.transport.iroh, &coordinator_key)
                .await
                .unwrap();
        let target_transport = IrohTransport::bind(&target_config.transport.iroh, &target_key)
            .await
            .unwrap();
        let coordinator_ticket = coordinator_transport.ticket().unwrap().encode().unwrap();
        let target_ticket = target_transport.ticket().unwrap().encode().unwrap();

        let evicted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let slow_executor = Arc::new(SlowReverseExecutor {
            descriptor: descriptor(&target_config, &target_key),
            reverse: std::sync::OnceLock::new(),
        });
        assert!(slow_executor
            .reverse
            .set(ReverseCall {
                config: target_config.clone(),
                keypair: target_key.clone(),
                transport: target_transport.clone(),
                coordinator: NodePeer {
                    host: "coordinator".into(),
                    node_id: Some(coordinator_id),
                    endpoint: Some(coordinator_ticket.clone()),
                    expected_capabilities: Vec::new(),
                },
                coordinator_id,
                timeout: Duration::from_secs(2),
                evicted: evicted.clone(),
            })
            .is_ok());

        let (coordinator_server, _coordinator_state) = start_test_protocol_server(
            coordinator_key.clone(),
            coordinator_config.clone(),
            coordinator_transport.clone(),
            &[target_id],
            &[builtin::EXEC_PROBE],
            Arc::new(EchoExecutor {
                descriptor: descriptor(&coordinator_config, &coordinator_key),
                calls: Mutex::new(Vec::new()),
            }),
            idle_timeout,
        )
        .await;
        let (target_server, _target_state) = start_test_protocol_server(
            target_key.clone(),
            target_config.clone(),
            target_transport.clone(),
            &[coordinator_id],
            &[builtin::EXEC_PROBE],
            slow_executor.clone(),
            idle_timeout,
        )
        .await;

        let client = IrohRemoteNodePort::new_with_transport(
            coordinator_config,
            coordinator_key.clone(),
            coordinator_transport.clone(),
        );
        let target_peer = NodePeer {
            host: "target".into(),
            node_id: Some(target_id),
            endpoint: Some(target_ticket),
            expected_capabilities: Vec::new(),
        };
        let progress_steps = Arc::new(std::sync::Mutex::new(Vec::new()));
        let captured = progress_steps.clone();
        let progress: Option<CapabilityProgressCallback> = Some(Arc::new(
            move |step: &str, _message: Option<&str>, _percent: Option<u8>| {
                captured
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(step.to_string());
            },
        ));
        let result = client
            .execute_capability(
                &target_peer,
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                    "target",
                    json!({"slow": true}),
                ),
                progress,
            )
            .await
            .expect("long active operation must complete while the connection stays acceptable");
        assert_eq!(result.result["slow"], true);
        assert_eq!(result.result["reverse"]["echo"]["reverse"], true);
        assert!(
            !evicted.load(std::sync::atomic::Ordering::SeqCst),
            "reverse stream must be accepted on the reused connection without eviction"
        );
        assert!(!progress_steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_empty());

        target_server.shutdown().await;
        coordinator_server.shutdown().await;
        let _ = target_transport.close().await;
        let _ = coordinator_transport.close().await;
    }

    #[tokio::test]
    async fn completely_idle_connection_is_still_reaped_after_idle_timeout() {
        let server_key = Arc::new(NodeKeypair::from_secret_bytes([103; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([104; 32]));
        let server_id = server_key.node_id();
        let client_id = client_key.node_id();
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_id.to_hex()];
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_id.to_hex()];
        let server_transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let server_ticket = server_transport.ticket().unwrap().encode().unwrap();
        let (server, _state) = start_test_protocol_server(
            server_key.clone(),
            server_config.clone(),
            server_transport.clone(),
            &[client_id],
            &[builtin::EXEC_PROBE],
            Arc::new(EchoExecutor {
                descriptor: descriptor(&server_config, &server_key),
                calls: Mutex::new(Vec::new()),
            }),
            Duration::from_millis(80),
        )
        .await;
        let client_transport = IrohTransport::bind(&client_config.transport.iroh, &client_key)
            .await
            .unwrap();
        let connection = client_transport
            .connect(&nod_domain::ports::transport::TransportEndpoint::new(
                server_ticket,
            ))
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline && !connection.is_closed() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            connection.is_closed(),
            "a completely idle connection with no streams must still be reaped"
        );
        server.shutdown().await;
        let _ = client_transport.close().await;
        let _ = server_transport.close().await;
    }

    struct HangingExecutor {
        descriptor: NodeDescriptor,
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl CapabilityExecutorPort for HangingExecutor {
        async fn execute_capability(
            &self,
            _request: CapabilityRequest,
            _progress: Option<CapabilityProgressCallback>,
        ) -> Result<CapabilityResult, NodError> {
            self.started.notify_one();
            std::future::pending::<Result<CapabilityResult, NodError>>().await
        }

        fn descriptor(&self) -> NodeDescriptor {
            self.descriptor.clone()
        }
    }

    #[tokio::test]
    async fn dead_peer_still_fails_an_active_operation_stream() {
        let coordinator_key = Arc::new(NodeKeypair::from_secret_bytes([105; 32]));
        let target_key = Arc::new(NodeKeypair::from_secret_bytes([106; 32]));
        let coordinator_id = coordinator_key.node_id();
        let target_id = target_key.node_id();
        let mut coordinator_config = iroh_config();
        coordinator_config.trust.trust_anchors = vec![target_id.to_hex()];
        let mut target_config = iroh_config();
        target_config.trust.trust_anchors = vec![coordinator_id.to_hex()];
        let coordinator_transport =
            IrohTransport::bind(&coordinator_config.transport.iroh, &coordinator_key)
                .await
                .unwrap();
        let target_transport = IrohTransport::bind(&target_config.transport.iroh, &target_key)
            .await
            .unwrap();
        let target_ticket = target_transport.ticket().unwrap().encode().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let (coordinator_server, _coordinator_state) = start_test_protocol_server(
            coordinator_key.clone(),
            coordinator_config.clone(),
            coordinator_transport.clone(),
            &[target_id],
            &[builtin::EXEC_PROBE],
            Arc::new(EchoExecutor {
                descriptor: descriptor(&coordinator_config, &coordinator_key),
                calls: Mutex::new(Vec::new()),
            }),
            Duration::from_secs(10),
        )
        .await;
        let (target_server, _target_state) = start_test_protocol_server(
            target_key.clone(),
            target_config.clone(),
            target_transport.clone(),
            &[coordinator_id],
            &[builtin::EXEC_PROBE],
            Arc::new(HangingExecutor {
                descriptor: descriptor(&target_config, &target_key),
                started: started.clone(),
            }),
            Duration::from_secs(10),
        )
        .await;
        let client = IrohRemoteNodePort::new_with_transport(
            coordinator_config,
            coordinator_key.clone(),
            coordinator_transport.clone(),
        );
        let target_peer = NodePeer {
            host: "target".into(),
            node_id: Some(target_id),
            endpoint: Some(target_ticket),
            expected_capabilities: Vec::new(),
        };
        let operation = tokio::spawn(async move {
            client
                .execute_capability(
                    &target_peer,
                    CapabilityRequest::new(
                        NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                        "target",
                        json!({}),
                    ),
                    None,
                )
                .await
        });
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .expect("operation must start on the target");
        target_transport.close().await.unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(3), operation)
            .await
            .expect("dead peer must not hang the operation stream")
            .unwrap();
        assert!(
            matches!(outcome, Err(NodError::Transport { .. })),
            "dead peer must produce a transport error, got {outcome:?}"
        );
        target_server.shutdown().await;
        coordinator_server.shutdown().await;
        let _ = coordinator_transport.close().await;
    }

    #[tokio::test]
    async fn lazy_client_shutdown_closes_owned_endpoint_idempotently() {
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([114; 32]));
        let config = iroh_config();
        let client = IrohRemoteNodePort::new(config, client_key);
        let transport = client.transport().await.unwrap();
        assert!(!transport.is_closed());
        assert!(transport.status().ready);

        client.shutdown().await;
        assert!(
            transport.is_closed(),
            "lazy client shutdown must close the owned Iroh endpoint"
        );
        assert!(!transport.status().ready);
        assert!(
            client.transport.lock().await.is_none(),
            "the closed transport must be taken out of the lazy slot"
        );

        // A second shutdown is a no-op and must not fail or reopen anything.
        client.shutdown().await;
        assert!(transport.is_closed());
        assert!(client.transport.lock().await.is_none());
    }

    #[tokio::test]
    async fn shared_transport_client_shutdown_leaves_runtime_endpoint_open() {
        let runtime_key = Arc::new(NodeKeypair::from_secret_bytes([115; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([116; 32]));
        let config = iroh_config();
        let transport = IrohTransport::bind(&config.transport.iroh, &runtime_key)
            .await
            .unwrap();
        let client = IrohRemoteNodePort::new_with_transport(config, client_key, transport.clone());

        client.shutdown().await;
        assert!(
            !transport.is_closed(),
            "a client over a shared runtime endpoint must not close it"
        );
        assert!(transport.status().ready);

        transport.close().await.unwrap();
        assert!(transport.is_closed());
    }

    #[tokio::test]
    async fn lazy_client_uses_ephemeral_port_when_configured_port_is_occupied() {
        let server_key = Arc::new(NodeKeypair::from_secret_bytes([111; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([112; 32]));
        let daemon_key = Arc::new(NodeKeypair::from_secret_bytes([113; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_key.node_id().to_hex()];
        let server_transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let server_ticket = server_transport.ticket().unwrap().encode().unwrap();
        let (server, _server_state) = start_test_protocol_server(
            server_key.clone(),
            server_config.clone(),
            server_transport.clone(),
            &[client_key.node_id()],
            &[builtin::EXEC_PROBE, builtin::EXEC_ROLLBACK],
            Arc::new(EchoExecutor {
                descriptor: descriptor(&server_config, &server_key),
                calls: Mutex::new(Vec::new()),
            }),
            Duration::from_secs(5),
        )
        .await;

        // Simulate a local nod-daemon owning the configured fixed Iroh port.
        let daemon_config = iroh_config();
        let daemon = IrohTransport::bind(&daemon_config.transport.iroh, &daemon_key)
            .await
            .unwrap();
        let occupied_port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();
        assert_ne!(occupied_port, 0);

        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        client_config.transport.iroh.port = occupied_port;
        let client = IrohRemoteNodePort::new(client_config.clone(), client_key.clone());
        let peer = NodePeer {
            host: "server".into(),
            node_id: Some(server_key.node_id()),
            endpoint: Some(server_ticket),
            expected_capabilities: vec![
                NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
            ],
        };
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            client.execute_capability(
                &peer,
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                    "target",
                    json!({"reachable": true}),
                ),
                None,
            ),
        )
        .await
        .expect("lazy client operation timed out")
        .expect("lazy client must reach the peer while the configured port is occupied");
        assert_eq!(result.result["echo"]["reachable"], true);

        // A serving/fixed bind on the same configured port still fails
        // instead of silently falling back to an unreachable port.
        let fixed_error = IrohTransport::bind(&client_config.transport.iroh, &client_key)
            .await
            .err()
            .expect("fixed bind on the daemon's port must fail");
        assert!(
            matches!(fixed_error, TransportError::AddressInUse { .. }),
            "got: {fixed_error:?}"
        );
        let message = fixed_error.to_string();
        assert!(
            message.contains(&format!("127.0.0.1:{occupied_port}")),
            "got: {message}"
        );
        assert!(message.contains("nod-daemon"), "got: {message}");

        server.shutdown().await;
        let _ = server_transport.close().await;
        daemon.close().await.unwrap();
    }

    #[tokio::test]
    async fn iroh_client_and_server_execute_capability_with_typed_errors() {
        let server_key = Arc::new(NodeKeypair::from_secret_bytes([71; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([72; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_key.node_id().to_hex()];
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            dir.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([client_key.node_id()]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(dir.path()));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(dir.path()));
        let policy = nod_domain::governance::PolicySet::from_document(
            nod_domain::governance::PolicyDocument {
                version: 1,
                default: nod_domain::governance::PolicyEffect::Deny,
                approvers: Vec::new(),
                rules: vec![nod_domain::governance::PolicyRule {
                    id: "peer".into(),
                    actors: vec![format!("node:{}", client_key.node_id())],
                    capabilities: vec!["exec.probe".into(), "exec.rollback".into()],
                    scope: None,
                    effect: nod_domain::governance::PolicyEffect::Allow,
                    require_plan: false,
                    max_hosts: None,
                    windows: Vec::new(),
                    canary_hold_secs: None,
                    require_canary_healthy: false,

                    surfaces: Vec::new(),
                    option_paths: Vec::new(),
                }],
            },
        );
        let policy_slot = Arc::new(std::sync::RwLock::new(Some(Arc::new(policy))));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform,
                None,
                &server_config,
            )
            .unwrap(),
        );
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context(
            service,
            policy_slot,
            None,
            None,
        );
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor.clone(),
            security,
            None,
        )
        .await
        .unwrap();
        let client = IrohRemoteNodePort::new(client_config, client_key.clone());
        let peer = NodePeer {
            host: "server".into(),
            node_id: Some(server_key.node_id()),
            endpoint: Some(ticket),
            expected_capabilities: vec![
                NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
            ],
        };
        let advertised = client.descriptor(&peer).await.unwrap();
        assert!(advertised.has_capability(&NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap()));

        let request = CapabilityRequest::new(
            NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
            "target",
            json!({"hello": "world"}),
        )
        .with_idempotency_key("probe-1");
        let result = client
            .execute_capability(&peer, request, None)
            .await
            .unwrap();
        assert_eq!(result.result["echo"]["hello"], "world");
        assert_eq!(result.result["peer"], client_key.node_id().to_hex());
        assert_eq!(executor.calls.lock().await.as_slice(), &["exec.probe"]);

        let error = client
            .execute_capability(
                &peer,
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
                    "target",
                    json!({}),
                ),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.unavailable")
        );

        let untrusted_key = Arc::new(NodeKeypair::from_secret_bytes([73; 32]));
        let mut untrusted_config = iroh_config();
        untrusted_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let untrusted = IrohRemoteNodePort::new(untrusted_config, untrusted_key);
        let error = untrusted
            .execute_capability(
                &peer,
                CapabilityRequest::new(
                    NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                    "target",
                    json!({}),
                ),
                None,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Unauthorized { .. }),
            "got: {error:?}"
        );

        server.shutdown().await;
        transport.close().await.unwrap();
    }
    async fn recv_operation_outcome(
        stream: &mut Box<dyn StreamPort>,
    ) -> Result<OperationResult, OperationError> {
        loop {
            let Some(message) = recv_message(stream).await.unwrap() else {
                panic!("stream closed before operation outcome");
            };
            match message {
                Message::OperationResult(result) => return Ok(result),
                Message::OperationError(error) => return Err(error),
                Message::OperationAccepted(_) | Message::OperationProgress(_) => {}
                other => panic!("unexpected message: {other:?}"),
            }
        }
    }

    fn signed_operation(
        keypair: &NodeKeypair,
        capability: &str,
        actor_chain: Vec<Principal>,
        nonce: u8,
        plan_hash: Option<&str>,
        approval_assertion: Option<nod_domain::trust::ApprovalAssertion>,
    ) -> OperationRequest {
        let now_ts = now();
        let mut request = OperationRequest {
            operation_id: format!("op-{nonce}"),
            idempotency_key: format!("key-{nonce}"),
            capability: NodeCapabilityId::parse(capability).unwrap(),
            capability_version: None,
            target: "target".into(),
            arguments: json!({"nonce": nonce}),
            actor_chain,
            delegation_grant: None,
            plan_hash: plan_hash.map(str::to_string),
            approval_assertion,
            authority_epoch: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            nonce: nod_domain::identity::Nonce::from_bytes([nonce; 32]),
            signer: keypair.node_id(),
            deadline: nod_domain::time::from_unix_secs(now_ts.timestamp() as u64 + 60),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        request.sign(keypair).unwrap();
        request
    }

    #[tokio::test]
    async fn iroh_server_enforces_peer_policy_approval_assertions_replay_and_audit_forwarding() {
        let server_key = Arc::new(NodeKeypair::from_secret_bytes([81; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([82; 32]));
        let platform_key = Arc::new(NodeKeypair::from_secret_bytes([83; 32]));
        let approver_key = Arc::new(NodeKeypair::from_secret_bytes([84; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![
            client_key.node_id().to_hex(),
            platform_key.node_id().to_hex(),
            approver_key.node_id().to_hex(),
        ];
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            dir.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([
                    client_key.node_id(),
                    platform_key.node_id(),
                    approver_key.node_id(),
                ]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(dir.path()));
        let platform_policies = Arc::new(crate::state::PrivatePlatformPolicyStore::new(dir.path()));
        let policy_slot = Arc::new(std::sync::RwLock::new(None));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform_policies,
                None,
                &server_config,
            )
            .unwrap(),
        );
        let forwarder = Arc::new(nod_application::remote_security::AuditForwardService::new(
            server_key.clone(),
            16,
        ));
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context(
            service,
            policy_slot,
            None,
            Some(forwarder),
        );
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor.clone(),
            security,
            None,
        )
        .await
        .unwrap();
        let client = IrohRemoteNodePort::new(client_config, client_key.clone());
        let peer = NodePeer {
            host: "server".into(),
            node_id: Some(server_key.node_id()),
            endpoint: Some(ticket),
            expected_capabilities: vec![
                NodeCapabilityId::parse(builtin::EXEC_PROBE).unwrap(),
                NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
            ],
        };
        let requester = Principal::platform("acme", "requester", vec!["operator".into()]);

        // Default-deny peer access is refused before execution.
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            let request = signed_operation(
                &client_key,
                builtin::EXEC_PROBE,
                vec![requester.clone()],
                31,
                None,
                None,
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let error = recv_operation_outcome(&mut stream).await.unwrap_err();
            assert_eq!(error.error.code, "policy.denied");
            assert_eq!(executor.calls.lock().await.len(), 0);
        }

        // Signed platform policy update grants the peer operation.
        let policy_doc = nod_domain::governance::PolicyDocument {
            version: 1,
            default: nod_domain::governance::PolicyEffect::Deny,
            approvers: vec!["platform:acme/alice".into()],
            rules: vec![
                nod_domain::governance::PolicyRule {
                    id: "probe".into(),
                    actors: vec!["platform:acme/*".into()],
                    capabilities: vec![builtin::EXEC_PROBE.into()],
                    scope: None,
                    effect: nod_domain::governance::PolicyEffect::Allow,
                    require_plan: false,
                    max_hosts: None,
                    windows: Vec::new(),
                    canary_hold_secs: None,
                    require_canary_healthy: false,

                    surfaces: Vec::new(),
                    option_paths: Vec::new(),
                },
                nod_domain::governance::PolicyRule {
                    id: "rollback".into(),
                    actors: vec!["platform:acme/*".into()],
                    capabilities: vec![builtin::EXEC_ROLLBACK.into()],
                    scope: None,
                    effect: nod_domain::governance::PolicyEffect::RequireApproval,
                    require_plan: false,
                    max_hosts: None,
                    windows: Vec::new(),
                    canary_hold_secs: None,
                    require_canary_healthy: false,

                    surfaces: Vec::new(),
                    option_paths: Vec::new(),
                },
            ],
        };
        let issued = now();
        let mut update = nod_protocol::messages::PolicyUpdate {
            version: 1,
            policy: policy_doc,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: issued,
            expires_at: nod_domain::time::from_unix_secs(issued.timestamp() as u64 + 300),
            nonce: nod_domain::identity::Nonce::from_bytes([32; 32]),
            signer: platform_key.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        update.sign(&platform_key).unwrap();

        let probe_request = signed_operation(
            &client_key,
            builtin::EXEC_PROBE,
            vec![requester.clone()],
            33,
            None,
            None,
        );
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            send_message(&mut stream, Message::PolicyUpdate(update), None)
                .await
                .unwrap();
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(probe_request.clone())),
                None,
            )
            .await
            .unwrap();
            let result = recv_operation_outcome(&mut stream).await.unwrap();
            assert_eq!(result.result["echo"]["nonce"], 33);
            assert_eq!(executor.calls.lock().await.as_slice(), &["exec.probe"]);

            // Replaying the same signed request nonce is refused.
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(probe_request)),
                None,
            )
            .await
            .unwrap();
            let error = recv_operation_outcome(&mut stream).await.unwrap_err();
            assert_eq!(error.error.code, "policy.replay");
        }

        // Platform-signed approval assertion authorizes once and is consumed.
        let assertion = |nonce: u8| {
            let mut assertion = nod_domain::trust::ApprovalAssertion {
                approval_id: format!("approval-{nonce}"),
                requester: Some(requester.clone()),
                approver: Principal::platform("acme", "alice", vec!["approver".into()]),
                capability: NodeCapabilityId::parse(builtin::EXEC_ROLLBACK).unwrap(),
                plan_hash: "sha256:plan".into(),
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                issued_at: issued,
                expires_at: nod_domain::time::from_unix_secs(issued.timestamp() as u64 + 300),
                nonce: nod_domain::identity::Nonce::from_bytes([nonce; 32]),
                signer: approver_key.node_id(),
                signature: nod_domain::identity::Signature::from_bytes([0; 64]),
            };
            assertion.sign(&approver_key).unwrap();
            assertion
        };
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            let request = signed_operation(
                &client_key,
                builtin::EXEC_ROLLBACK,
                vec![requester.clone()],
                41,
                Some("sha256:plan"),
                Some(assertion(42)),
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let error = recv_operation_outcome(&mut stream).await.unwrap_err();
            assert_eq!(error.error.code, "capability.unavailable");
        }
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            let request = signed_operation(
                &client_key,
                builtin::EXEC_ROLLBACK,
                vec![requester.clone()],
                43,
                Some("sha256:plan"),
                Some(assertion(42)),
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let error = recv_operation_outcome(&mut stream).await.unwrap_err();
            assert_eq!(error.error.code, "policy.approval_invalid");
            assert_eq!(
                error
                    .error
                    .details
                    .as_ref()
                    .and_then(|details| details.get("reason"))
                    .and_then(serde_json::Value::as_str),
                Some("used")
            );
        }

        // Node-signed audit forwarding acknowledges valid batches and rejects tampering.
        let mut entry = nod_domain::audit::AuditEntry::at(
            now(),
            "atlas",
            nod_domain::audit::AuditOperation::deploy(),
            "completed",
        )
        .with_actor_chain(vec![requester.clone()]);
        entry.version = Some(nod_domain::audit::AUDIT_ENTRY_VERSION);
        entry.seq = Some(1);
        entry.prev_hash = Some(nod_domain::audit::AUDIT_GENESIS_PREV_HASH.to_string());
        entry.hash = Some("a".repeat(64));
        entry.signature = Some("b".repeat(128));
        entry.key_id = Some("c".repeat(64));
        let signed_record =
            nod_domain::audit_forward::SignedAuditRecord::from_entry(&client_key, entry).unwrap();
        let record = nod_protocol::messages::AuditRecord {
            node_id: signed_record.node_id,
            sequence: signed_record.sequence,
            entry: serde_json::to_value(&signed_record.entry).unwrap(),
            signature: signed_record.signature,
        };
        let forward = nod_protocol::messages::AuditForward {
            batch_id: "batch-1".into(),
            node_id: client_key.node_id(),
            from_sequence: 1,
            to_sequence: 1,
            records: vec![record.clone()],
        };
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            send_message(&mut stream, Message::AuditForward(forward), None)
                .await
                .unwrap();
            let Some(Message::AuditAck(ack)) = recv_message(&mut stream).await.unwrap() else {
                panic!("expected audit ack");
            };
            assert!(ack.accepted);
            assert_eq!(ack.through_sequence, 1);
        }
        let mut tampered = record;
        tampered.entry["host"] = json!("tampered");
        let tampered_forward = nod_protocol::messages::AuditForward {
            batch_id: "batch-2".into(),
            node_id: client_key.node_id(),
            from_sequence: 1,
            to_sequence: 1,
            records: vec![tampered],
        };
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            send_message(&mut stream, Message::AuditForward(tampered_forward), None)
                .await
                .unwrap();
            let Some(Message::AuditAck(ack)) = recv_message(&mut stream).await.unwrap() else {
                panic!("expected audit ack");
            };
            assert!(!ack.accepted);
            assert_eq!(
                ack.error.as_ref().map(|error| error.code.as_str()),
                Some("audit.forward_invalid")
            );
        }

        server.shutdown().await;
        transport.close().await.unwrap();
    }

    #[test]
    fn client_rejects_peer_without_gitops_permit_feature_before_sending() {
        let old_peer = vec!["capabilities-v1".to_string()];
        let error = require_gitops_permit_feature(&old_peer, "target").unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.version_mismatch"),
            "{error:?}"
        );
        assert!(error.to_string().contains(GIT_OPS_PERMIT_FEATURE));
        let new_peer = vec![
            "capabilities-v1".to_string(),
            GIT_OPS_PERMIT_FEATURE.to_string(),
        ];
        require_gitops_permit_feature(&new_peer, "target").unwrap();
    }

    #[tokio::test]
    async fn unnegotiated_gitops_permit_is_rejected_with_typed_protocol_error() {
        use nod_domain::node_config::GitOpsPullAction;
        use nod_domain::permit::{GitOpsPermit, StoreClosureSource};
        use nod_domain::ports::transport::TransportEndpoint;
        use nod_protocol::handshake::create_hello;

        let server_key = Arc::new(NodeKeypair::from_secret_bytes([91; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([92; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_key.node_id().to_hex()];
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            dir.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([client_key.node_id()]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(dir.path()));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(dir.path()));
        let policy_slot = Arc::new(std::sync::RwLock::new(None));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform,
                None,
                &server_config,
            )
            .unwrap(),
        );
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context(
            service,
            policy_slot,
            None,
            None,
        );
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor,
            security,
            None,
        )
        .await
        .unwrap();

        let client_transport = IrohTransport::bind(&client_config.transport.iroh, &client_key)
            .await
            .unwrap();
        let connection = client_transport
            .connect(&TransportEndpoint::new(ticket.clone()))
            .await
            .unwrap();
        let mut stream = connection.open_stream().await.unwrap();
        let hello = create_hello(
            &client_key,
            vec![NODE_PROTOCOL_VERSION],
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into()],
            NodeLimits::default(),
            crate::crypto::random_nonce().unwrap(),
            now() + chrono::Duration::seconds(60),
        )
        .unwrap();
        send_message(&mut stream, Message::Hello(hello.clone()), None)
            .await
            .unwrap();
        let ack = match recv_message(&mut stream).await.unwrap().unwrap() {
            Message::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        let expectation = HandshakeExpectation {
            anchors: TrustAnchors::new([server_key.node_id()]),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            required_features: required_node_features(),
        };
        ack.verify(&hello, &expectation, now()).unwrap();
        assert!(
            !ack.features
                .iter()
                .any(|feature| feature == GIT_OPS_PERMIT_FEATURE),
            "old peer must not negotiate the optional feature: {:?}",
            ack.features
        );
        let finish = create_finish(&client_key, &hello, &ack).unwrap();
        send_message(&mut stream, Message::HandshakeFinish(finish), None)
            .await
            .unwrap();

        let mut permit = GitOpsPermit {
            permit_id: "permit-1".into(),
            plan_hash: format!("sha256:{}", "a".repeat(64)),
            revision: "abc".into(),
            target_host: "target".into(),
            action: GitOpsPullAction::Switch,
            expected_closure: format!("/nix/store/{}", "0".repeat(32) + "-target"),
            expected_closure_digest: "b".repeat(64),
            store_sources: vec![StoreClosureSource {
                node_id: client_key.node_id(),
                source_ticket: "nod-iroh:v1:ticket".into(),
            }],
            release_authorization: None,
            authority_epoch: 1,
            sequence: 1,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now(),
            expires_at: now() + chrono::Duration::seconds(60),
            nonce: nod_domain::identity::Nonce::from_bytes([7; 32]),
            signer: client_key.node_id(),
            signature: nod_domain::identity::Signature::from_bytes([0; 64]),
        };
        permit.sign(&client_key).unwrap();
        send_message(&mut stream, Message::GitOpsPermit(Box::new(permit)), None)
            .await
            .unwrap();
        let reply = recv_message(&mut stream).await.unwrap().unwrap();
        match reply {
            Message::OperationError(error) => {
                assert_eq!(error.error.code, "capability.version_mismatch");
                assert!(error.error.message.contains(GIT_OPS_PERMIT_FEATURE));
            }
            other => panic!("expected typed OperationError, got {other:?}"),
        }
        server.shutdown().await;
        let _ = client_transport.close().await;
        transport.close().await.unwrap();
    }
    #[test]
    fn build_graph_feature_negotiation_is_explicit_and_compatible() {
        let old_peer = vec!["capabilities-v1".to_string()];
        let error = require_build_graph_feature(&old_peer, "builder").unwrap_err();
        assert!(matches!(
            error,
            NodError::Capability { ref code, .. } if code == "capability.version_mismatch"
        ));
        assert!(error.to_string().contains(BUILD_GRAPH_FEATURE));
        let new_peer = vec![
            "capabilities-v1".to_string(),
            BUILD_GRAPH_FEATURE.to_string(),
        ];
        require_build_graph_feature(&new_peer, "builder").unwrap();
        assert!(node_features().iter().any(|f| f == BUILD_GRAPH_FEATURE));
        assert!(node_features().iter().any(|f| f == GIT_OPS_PERMIT_FEATURE));
        assert!(required_node_features()
            .iter()
            .all(|f| f == "capabilities-v1"));
    }

    #[tokio::test]
    async fn unnegotiated_build_lease_is_rejected_with_typed_protocol_error() {
        use nod_domain::build::descriptor::{
            AuthorityId, BuildRequirements, CampaignId, LeaseId, StepId, VerificationMode,
        };
        use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
        use nod_domain::build::model::{BuildPlanHash, GraphDigest};
        use nod_domain::identity::Nonce;
        use nod_domain::ports::transport::TransportEndpoint;
        use nod_protocol::handshake::create_hello;

        let server_key = Arc::new(NodeKeypair::from_secret_bytes([93; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([94; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_key.node_id().to_hex()];
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            dir.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([client_key.node_id()]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(dir.path()));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(dir.path()));
        let policy_slot = Arc::new(std::sync::RwLock::new(None));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform,
                None,
                &server_config,
            )
            .unwrap(),
        );
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context(
            service,
            policy_slot,
            None,
            None,
        );
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor,
            security,
            None,
        )
        .await
        .unwrap();
        let client_transport = IrohTransport::bind(&client_config.transport.iroh, &client_key)
            .await
            .unwrap();
        let connection = client_transport
            .connect(&TransportEndpoint::new(ticket.clone()))
            .await
            .unwrap();
        let mut stream = connection.open_stream().await.unwrap();
        // An old peer only offers the required baseline feature.
        let hello = create_hello(
            &client_key,
            vec![NODE_PROTOCOL_VERSION],
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into()],
            NodeLimits::default(),
            crate::crypto::random_nonce().unwrap(),
            now() + chrono::Duration::seconds(60),
        )
        .unwrap();
        send_message(&mut stream, Message::Hello(hello.clone()), None)
            .await
            .unwrap();
        let ack = match recv_message(&mut stream).await.unwrap().unwrap() {
            Message::HelloAck(ack) => ack,
            other => panic!("expected HelloAck, got {other:?}"),
        };
        let expectation = HandshakeExpectation {
            anchors: TrustAnchors::new([server_key.node_id()]),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            required_features: required_node_features(),
        };
        ack.verify(&hello, &expectation, now()).unwrap();
        assert!(
            !ack.features
                .iter()
                .any(|feature| feature == BUILD_GRAPH_FEATURE),
            "old peer must not negotiate the optional build feature: {:?}",
            ack.features
        );
        let finish = create_finish(&client_key, &hello, &ack).unwrap();
        send_message(&mut stream, Message::HandshakeFinish(finish), None)
            .await
            .unwrap();

        let now_ts = now();
        let mut lease = BuildLease {
            schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
            lease_id: LeaseId::parse("lease-old-peer").unwrap(),
            campaign_id: CampaignId::parse("campaign-old-peer").unwrap(),
            plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            steps: vec![BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            }],
            input_refs: Vec::new(),
            verification: VerificationMode::TrustedBuilder,
            coordinator_node_id: client_key.node_id(),
            builder_node_id: server_key.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            nonce: Nonce::from_bytes([15; 32]),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            policy_constraints: BTreeMap::new(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            graph_ref: None,
            signature: None,
        };
        lease.sign(&client_key).unwrap();
        send_message(&mut stream, Message::BuildLease(Box::new(lease)), None)
            .await
            .unwrap();
        let reply = recv_message(&mut stream).await.unwrap().unwrap();
        match reply {
            Message::OperationError(error) => {
                assert_eq!(error.error.code, "capability.version_mismatch");
                assert!(error.error.message.contains(BUILD_GRAPH_FEATURE));
            }
            other => panic!("expected typed OperationError, got {other:?}"),
        }
        server.shutdown().await;
        let _ = client_transport.close().await;
        transport.close().await.unwrap();
    }

    struct TestBuildHandler {
        builder_key: Arc<NodeKeypair>,
        seen: std::sync::Mutex<Vec<String>>,
    }

    fn make_build_ack(lease: &nod_domain::build::BuildLease, key: &NodeKeypair) -> BuildLeaseAck {
        let now_ts = now();
        let mut ack = BuildLeaseAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: lease.campaign_id.clone(),
            lease_id: lease.lease_id.clone(),
            builder_node_id: key.node_id(),
            fencing_token: lease.fencing_token,
            authority_id: lease.authority_id.clone(),
            authority_epoch: lease.authority_epoch,
            authority_sequence: lease.authority_sequence,
            accepted: true,
            queued: true,
            reason_code: None,
            reason: None,
            renewed_expires_at: None,
            tenant: lease.tenant.clone(),
            trust_domain: lease.trust_domain.clone(),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: nod_domain::identity::Nonce::from_bytes([88; 32]),
            signature: None,
        };
        ack.sign(key).unwrap();
        ack
    }

    #[async_trait]
    impl nod_domain::ports::build::BuildProtocolHandlerPort for TestBuildHandler {
        async fn handle_build_lease(
            &self,
            lease: nod_domain::build::BuildLease,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<BuildLeaseAck, NodError> {
            lease.verify(now_ts)?;
            self.seen.lock().unwrap().push("lease".into());
            Ok(make_build_ack(&lease, &self.builder_key))
        }
        async fn handle_build_claim(
            &self,
            claim: nod_domain::build::BuildClaim,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<Option<nod_domain::build::BuildLease>, NodError> {
            claim.verify(now_ts)?;
            self.seen.lock().unwrap().push("claim".into());
            Ok(None)
        }
        async fn handle_build_progress(
            &self,
            progress: nod_domain::build::BuildProgress,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<(), NodError> {
            progress.verify(now_ts)?;
            self.seen.lock().unwrap().push("progress".into());
            Ok(())
        }
        async fn handle_build_cancel(
            &self,
            cancel: BuildCancel,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<(), NodError> {
            cancel.verify(now_ts)?;
            self.seen.lock().unwrap().push("cancel".into());
            Ok(())
        }
        async fn handle_build_step_result(
            &self,
            result: nod_domain::build::BuildStepResult,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<BuildStepResultAck, NodError> {
            result.verify_signature()?;
            result.verify_expiry(now_ts)?;
            self.seen.lock().unwrap().push("result".into());
            let campaign_id = result.campaign_id.clone().unwrap();
            let mut ack = BuildStepResultAck {
                schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
                campaign_id,
                step_id: result.step_id.clone(),
                attempt: result.attempt,
                lease_id: result.lease_id.clone(),
                fencing_token: result.fencing_token,
                accepted: true,
                duplicate: false,
                retain_outputs: false,
                code: None,
                message: None,
                tenant: result.tenant.clone(),
                trust_domain: result.trust_domain.clone(),
                issued_at: now_ts,
                expires_at: now_ts + chrono::Duration::seconds(60),
                nonce: nod_domain::identity::Nonce::from_bytes([89; 32]),
                coordinator_node_id: self.builder_key.node_id(),
                signature: None,
            };
            ack.sign(&self.builder_key)?;
            Ok(ack)
        }
        async fn handle_build_step_result_ack(
            &self,
            ack: BuildStepResultAck,
            _peer_node_id: NodeId,
            now_ts: nod_domain::time::Timestamp,
        ) -> Result<(), NodError> {
            ack.verify(now_ts)?;
            self.seen.lock().unwrap().push("result_ack".into());
            Ok(())
        }
    }

    #[tokio::test]
    async fn iroh_build_graph_messages_negotiate_feature_sign_verify_and_ack() {
        use nod_domain::build::descriptor::{
            AuthorityId, BuildRequirements, CampaignId, LeaseId, StepId, VerificationMode,
        };
        use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
        use nod_domain::build::message::{
            BuildCancel, BuildClaim, BuildProgress, BuildProgressPhase,
        };
        use nod_domain::build::model::{
            BuildPlanHash, BuildStepResult, BuildStepResultStatus, BuildUsage, GraphDigest,
        };
        use nod_domain::build::BuildError;
        use nod_domain::identity::Nonce;

        let server_key = Arc::new(NodeKeypair::from_secret_bytes([91; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([92; 32]));
        let mut server_config = iroh_config();
        server_config.trust.trust_anchors = vec![client_key.node_id().to_hex()];
        server_config.trust.tenant = Some("acme".into());
        server_config.trust.trust_domain = Some("default".into());
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        client_config.trust.tenant = Some("acme".into());
        client_config.trust.trust_domain = Some("default".into());
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let dir = tempfile::tempdir().unwrap();
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            dir.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([client_key.node_id()]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(dir.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(dir.path()));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(dir.path()));
        let policy_slot = Arc::new(std::sync::RwLock::new(
            None::<Arc<nod_domain::governance::PolicySet>>,
        ));
        let service = Arc::new(
            nod_application::remote_security::RemoteSecurityService::new(
                identity_store,
                authority,
                assertions,
                platform,
                None,
                &server_config,
            )
            .unwrap(),
        );
        let handler = Arc::new(TestBuildHandler {
            builder_key: server_key.clone(),
            seen: std::sync::Mutex::new(Vec::new()),
        });
        let security = nod_application::remote_security::RemoteSecurityService::protocol_context_with_build_handler(
            service,
            policy_slot,
            None,
            None,
            None,
            Some(handler.clone()),
        );
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor,
            security,
            None,
        )
        .await
        .unwrap();
        let client = IrohRemoteNodePort::new(client_config, client_key.clone());
        let peer = NodePeer {
            host: "builder".into(),
            node_id: Some(server_key.node_id()),
            endpoint: Some(ticket),
            expected_capabilities: Vec::new(),
        };
        let now_ts = now();
        let mut lease = BuildLease {
            schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
            lease_id: LeaseId::parse("lease-iroh").unwrap(),
            campaign_id: CampaignId::parse("campaign-iroh").unwrap(),
            plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
            graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
            steps: vec![BuildLeaseStep {
                step_id: StepId::parse("leaf").unwrap(),
                attempt: 1,
                action_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"action"),
                input_digests: Vec::new(),
                requirements: BuildRequirements::default(),
            }],
            input_refs: Vec::new(),
            verification: VerificationMode::TrustedBuilder,
            coordinator_node_id: client_key.node_id(),
            builder_node_id: server_key.node_id(),
            authority_id: AuthorityId::parse("authority-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            nonce: Nonce::from_bytes([1; 32]),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            policy_constraints: Default::default(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            graph_ref: None,
            signature: None,
        };
        lease.sign(&client_key).unwrap();
        let ack = client.send_build_lease(&peer, &lease).await.unwrap();
        assert!(ack.accepted && ack.queued);
        assert_eq!(ack.lease_id, lease.lease_id);
        let mut claim = BuildClaim {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            claim_id: "claim-iroh".into(),
            builder_node_id: client_key.node_id(),
            available_slots: 1,
            adapters: vec![nod_domain::build::BuildSystemId::parse("test").unwrap()],
            platforms: Vec::new(),
            features: Vec::new(),
            verification_modes: vec![VerificationMode::TrustedBuilder],
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: Nonce::from_bytes([2; 32]),
            signature: None,
        };
        claim.sign(&client_key).unwrap();
        assert!(client
            .send_build_claim(&peer, &claim)
            .await
            .unwrap()
            .is_none());
        let mut progress = BuildProgress {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            lease_id: lease.lease_id.clone(),
            campaign_id: lease.campaign_id.clone(),
            builder_node_id: client_key.node_id(),
            authority_id: lease.authority_id.clone(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            progress_seq: 1,
            phase: BuildProgressPhase::Heartbeat,
            percent: Some(10),
            renew_requested: false,
            requested_expires_at: None,
            detail: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: Nonce::from_bytes([3; 32]),
            signature: None,
        };
        progress.sign(&client_key).unwrap();
        client.send_build_progress(&peer, &progress).await.unwrap();
        let mut cancel = BuildCancel {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            lease_id: lease.lease_id.clone(),
            campaign_id: lease.campaign_id.clone(),
            step_ids: vec![StepId::parse("leaf").unwrap()],
            coordinator_node_id: client_key.node_id(),
            authority_id: lease.authority_id.clone(),
            authority_epoch: 1,
            authority_sequence: 1,
            fencing_token: 1,
            reason: "cancel".into(),
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: Nonce::from_bytes([4; 32]),
            signature: None,
        };
        cancel.sign(&client_key).unwrap();
        client.send_build_cancel(&peer, &cancel).await.unwrap();
        let mut result = BuildStepResult::failed(
            lease.graph_digest.clone(),
            StepId::parse("leaf").unwrap(),
            1,
            client_key.node_id(),
            BuildStepResultStatus::Failed,
            &BuildError::ExecutionFailed("x".into()),
            BuildUsage::default(),
        );
        result.campaign_id = Some(lease.campaign_id.clone());
        result.plan_hash = Some(lease.plan_hash.clone());
        result.lease_id = Some(lease.lease_id.clone());
        result.fencing_token = Some(1);
        result.authority_id = Some(lease.authority_id.clone());
        result.authority_epoch = Some(1);
        result.authority_sequence = Some(1);
        result.tenant = Some("acme".into());
        result.trust_domain = Some("default".into());
        result.completed_at = now_ts;
        result.nonce = Some(Nonce::from_bytes([5; 32]));
        result.expires_at = Some(now_ts + chrono::Duration::seconds(60));
        result.sign(&client_key).unwrap();
        let result_ack = client.send_build_step_result(&peer, &result).await.unwrap();
        assert!(result_ack.accepted);
        assert_eq!(
            handler.seen.lock().unwrap().as_slice(),
            &["lease", "claim", "progress", "cancel", "result"]
        );
        server.shutdown().await;
        transport.close().await.unwrap();
    }

    struct StalledStream;

    #[async_trait]
    impl StreamPort for StalledStream {
        async fn send(
            &mut self,
            _frame: &[u8],
        ) -> Result<(), nod_domain::ports::transport::TransportError> {
            std::future::pending::<()>().await;
            Ok(())
        }

        async fn recv(
            &mut self,
        ) -> Result<Option<Vec<u8>>, nod_domain::ports::transport::TransportError> {
            Ok(None)
        }

        async fn close(&mut self) -> Result<(), nod_domain::ports::transport::TransportError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn store_path_stream_writes_time_out_without_waiting_for_stalled_peer() {
        let mut stream: Box<dyn StreamPort> = Box::new(StalledStream);
        let message = Message::OperationError(OperationError {
            operation_id: "stall".into(),
            error: ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "transport.protocol",
                "test",
                false,
            ),
        });
        let started = std::time::Instant::now();
        let error = send_store_stream_message_with_timeout(
            &mut stream,
            message,
            Some("stall".into()),
            Duration::from_millis(20),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, NodError::Timeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    fn test_enrollment_operator() -> EnrollmentOperator {
        EnrollmentOperator::actor(Actor {
            uid: 1000,
            user: "alice".into(),
            groups: Vec::new(),
            agent: None,
        })
    }

    fn enrollment_request(
        node_key: &NodeKeypair,
        token: &EnrollmentTokenV1,
        hostname: &str,
        nonce_byte: u8,
    ) -> EnrollmentRequestV1 {
        let issued_at = now();
        let mut request = EnrollmentRequestV1 {
            schema_version: 1,
            token: token.clone(),
            node_id: node_key.node_id(),
            hostname: hostname.into(),
            labels: BTreeMap::from([("region".into(), "eu".into())]),
            display_code: DisplayCode::parse("ABCDEF").unwrap(),
            display_label: DisplayLabel::parse("Device One").unwrap(),
            tenant: "acme".into(),
            trust_domain: "default".into(),
            nonce: Nonce::from_bytes([nonce_byte; 32]),
            issued_at,
            expires_at: issued_at + chrono::Duration::seconds(300),
            signature: Signature::from_bytes([0; 64]),
        };
        request.sign(node_key).unwrap();
        request
    }

    struct EnrollmentTestFixture {
        _service_state: tempfile::TempDir,
        _server_state: tempfile::TempDir,
        server: NodeProtocolServer,
        service: Arc<EnrollmentService>,
        coordinator_id: NodeId,
        coordinator_transport: Arc<IrohTransport>,
        client_key: Arc<NodeKeypair>,
        client_config: NodeConfig,
        client_transport: Arc<IrohTransport>,
        peer: NodePeer,
        registry_path: std::path::PathBuf,
    }

    impl EnrollmentTestFixture {
        fn client(&self) -> IrohRemoteNodePort {
            IrohRemoteNodePort::new_with_transport(
                self.client_config.clone(),
                self.client_key.clone(),
                self.client_transport.clone(),
            )
        }

        async fn issue_token(
            &self,
            kind: TokenKind,
            host_binding: Option<&str>,
            replaces_node_id: Option<NodeId>,
            max_uses: Option<u32>,
        ) -> EnrollmentTokenV1 {
            self.service
                .issue_token(
                    TokenIssueParams {
                        kind,
                        host_binding: host_binding.map(str::to_string),
                        replaces_node_id,
                        max_uses,
                        ttl_secs: Some(600),
                        issued_by: "user:alice".into(),
                    },
                    &test_enrollment_operator(),
                    now(),
                )
                .await
                .unwrap()
                .token
        }

        fn registry_bytes(&self) -> Vec<u8> {
            std::fs::read(&self.registry_path).unwrap_or_default()
        }
    }

    async fn enrollment_fixture(enabled: bool) -> EnrollmentTestFixture {
        let service_state = tempfile::tempdir().unwrap();
        let server_state = tempfile::tempdir().unwrap();
        let coordinator_key = Arc::new(NodeKeypair::from_secret_bytes([151; 32]));
        let coordinator_id = coordinator_key.node_id();
        let mut coordinator_config = iroh_config();
        coordinator_config.identity.node_id = Some(coordinator_id.to_hex());
        coordinator_config.coordinator = Some(CoordinatorConfig {
            enabled: true,
            node_id: Some(coordinator_id.to_hex()),
            enrollment: CoordinatorEnrollmentConfig {
                enabled,
                ..Default::default()
            },
            ..Default::default()
        });
        let coordinator_descriptor = descriptor(&coordinator_config, &coordinator_key);
        let coordinator_transport =
            IrohTransport::bind(&coordinator_config.transport.iroh, &coordinator_key)
                .await
                .unwrap();
        let server_ticket = coordinator_transport.ticket().unwrap().encode().unwrap();
        let store = crate::state::FileEnrollmentRegistryStore::new(
            service_state.path(),
            coordinator_id,
            "acme",
            "default",
        );
        let registry_path = service_state
            .path()
            .join("private")
            .join("enrollment-registry.json");
        let enrollment_config = CoordinatorEnrollmentConfig {
            enabled,
            ..Default::default()
        };
        let service = Arc::new(
            EnrollmentService::new(
                coordinator_key.clone(),
                enrollment_config,
                "acme",
                "default",
                Arc::new(store),
                None,
                None,
            )
            .unwrap(),
        );
        use nod_domain::ports::identity::IdentityStateStorePort;
        let identity_store = Arc::new(crate::identity_store::FileIdentityStateStore::for_state(
            server_state.path(),
        ));
        let identity_state = nod_domain::identity::IdentityState {
            trust: nod_domain::identity::TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([]),
            ),
            ..Default::default()
        };
        identity_store.save(&identity_state).unwrap();
        let assertions = Arc::new(crate::state::PrivateApprovalStore::new(server_state.path()));
        let authority = Arc::new(crate::state::PrivateAuthorityStore::new(
            server_state.path(),
        ));
        let platform = Arc::new(crate::state::PrivatePlatformPolicyStore::new(
            server_state.path(),
        ));
        let remote = RemoteSecurityService::new(
            identity_store,
            authority,
            assertions,
            platform,
            None,
            &coordinator_config,
        )
        .unwrap();
        if enabled {
            remote.set_enrollment_gate(service.clone() as Arc<dyn EnrollmentGatePort>);
        }
        let enrollment_handler: Option<Arc<dyn EnrollmentProtocolHandlerPort>> =
            enabled.then(|| service.clone() as Arc<dyn EnrollmentProtocolHandlerPort>);
        let security = RemoteSecurityService::protocol_context_with_handlers(
            Arc::new(remote),
            Arc::new(std::sync::RwLock::new(None)),
            None,
            None,
            None,
            None,
            enrollment_handler,
        );
        let executor = Arc::new(EchoExecutor {
            descriptor: coordinator_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let server = NodeProtocolServer::start_with_store_path(
            coordinator_transport.clone(),
            coordinator_config,
            coordinator_key,
            coordinator_descriptor,
            executor,
            security,
            None,
        )
        .await
        .unwrap();
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([152; 32]));
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![coordinator_id.to_hex()];
        let client_transport = IrohTransport::bind(&client_config.transport.iroh, &client_key)
            .await
            .unwrap();
        let peer = NodePeer {
            host: "coordinator".into(),
            node_id: Some(coordinator_id),
            endpoint: Some(server_ticket),
            expected_capabilities: Vec::new(),
        };
        EnrollmentTestFixture {
            _service_state: service_state,
            _server_state: server_state,
            server,
            service,
            coordinator_id,
            coordinator_transport,
            client_key,
            client_config,
            client_transport,
            peer,
            registry_path,
        }
    }

    #[test]
    fn remote_enrollment_feature_is_optional_and_client_requires_it() {
        let old_peer = vec!["capabilities-v1".to_string()];
        let error = require_remote_enrollment_feature(&old_peer, "coordinator").unwrap_err();
        assert!(
            matches!(error, NodError::Capability { ref code, .. } if code == "capability.version_mismatch"),
            "{error:?}"
        );
        assert!(error.to_string().contains(REMOTE_ENROLLMENT_FEATURE));
        let new_peer = vec![
            "capabilities-v1".to_string(),
            REMOTE_ENROLLMENT_FEATURE.to_string(),
        ];
        require_remote_enrollment_feature(&new_peer, "coordinator").unwrap();
        assert!(node_features()
            .iter()
            .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE));
        assert!(!required_node_features()
            .iter()
            .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE));
    }

    #[tokio::test]
    async fn protocol_enrollment_single_device_retry_and_exhaustion() {
        let fixture = enrollment_fixture(true).await;
        let token = fixture
            .issue_token(TokenKind::SingleDevice, None, None, None)
            .await;
        let client = fixture.client();
        let request = enrollment_request(&fixture.client_key, &token, "device-1", 1);
        let response = client
            .exchange_enrollment(&fixture.peer, request.clone())
            .await
            .unwrap();
        response.verify(&fixture.coordinator_id, now()).unwrap();
        assert_eq!(response.status, EnrollmentResponseStatus::Active);
        assert_eq!(response.node_id, fixture.client_key.node_id());
        assert_eq!(response.token_id, token.token_id);
        assert_eq!(response.hostname, "device-1");
        assert_eq!(response.nonce, request.nonce);
        let response_json = serde_json::to_string(&response).unwrap();
        assert!(!response_json.contains(&token.signature.to_hex()));
        assert!(!response_json.contains(&token.nonce.to_hex()));

        // An active registry device is admitted to a full session and may send
        // an idempotent retry for its existing use.
        let retry = enrollment_request(&fixture.client_key, &token, "device-1", 2);
        let retried = client
            .exchange_enrollment(&fixture.peer, retry)
            .await
            .unwrap();
        retried.verify(&fixture.coordinator_id, now()).unwrap();
        assert_eq!(retried.status, EnrollmentResponseStatus::Active);
        assert_eq!(retried.first_seen_at, response.first_seen_at);
        assert_eq!(retried.enrolled_at, response.enrolled_at);

        // A different token/request from an already-active key is rejected as
        // duplicate_node without consuming a use.
        let second_token = fixture
            .issue_token(TokenKind::SingleDevice, None, None, None)
            .await;
        let second_request =
            enrollment_request(&fixture.client_key, &second_token, "device-1-other", 3);
        let error = client
            .exchange_enrollment(&fixture.peer, second_request)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Enrollment(EnrollmentError::DuplicateNode)),
            "{error:?}"
        );

        // Another unknown key presenting the consumed single-device token is
        // refused token_exhausted at the limited exchange.
        let other_key = Arc::new(NodeKeypair::from_secret_bytes([153; 32]));
        let other_client = IrohRemoteNodePort::new_with_transport(
            fixture.client_config.clone(),
            other_key.clone(),
            fixture.client_transport.clone(),
        );
        let other_request = enrollment_request(&other_key, &token, "device-2", 4);
        let error = other_client
            .exchange_enrollment(&fixture.peer, other_request)
            .await
            .unwrap_err();
        assert!(
            matches!(error, NodError::Enrollment(EnrollmentError::TokenExhausted)),
            "{error:?}"
        );

        fixture.server.shutdown().await;
        let _ = fixture.coordinator_transport.close().await;
        let _ = fixture.client_transport.close().await;
    }

    #[tokio::test]
    async fn limited_session_refuses_non_enrollment_messages_and_leaves_registry_unchanged() {
        let fixture = enrollment_fixture(true).await;
        let client = fixture.client();
        let before = fixture.registry_bytes();

        // Heartbeat as the first message in a limited session.
        {
            let (mut stream, ack) = client.open_session(&fixture.peer).await.unwrap();
            assert!(ack
                .features
                .iter()
                .any(|feature| feature == REMOTE_ENROLLMENT_FEATURE));
            send_message(
                &mut stream,
                Message::Heartbeat(Heartbeat {
                    node_id: fixture.client_key.node_id(),
                    sequence: 1,
                    sent_at: now(),
                }),
                None,
            )
            .await
            .unwrap();
            let error = match recv_message(&mut stream).await.unwrap().unwrap() {
                Message::OperationError(error) => error,
                other => panic!("expected session_limited, got {other:?}"),
            };
            assert_eq!(error.operation_id, "enrollment");
            assert_eq!(error.error.code, "enrollment.session_limited");
            assert!(recv_message(&mut stream).await.unwrap().is_none());
        }

        // OperationRequest as the first message in a limited session.
        {
            let (mut stream, _) = client.open_session(&fixture.peer).await.unwrap();
            let request = signed_operation(
                &fixture.client_key,
                builtin::EXEC_PROBE,
                vec![Principal::node(
                    fixture.client_key.node_id(),
                    Some("acme".into()),
                )],
                9,
                None,
                None,
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let error = match recv_message(&mut stream).await.unwrap().unwrap() {
                Message::OperationError(error) => error,
                other => panic!("expected session_limited, got {other:?}"),
            };
            assert_eq!(error.error.code, "enrollment.session_limited");
            assert!(recv_message(&mut stream).await.unwrap().is_none());
        }
        assert_eq!(fixture.registry_bytes(), before);
        assert_eq!(
            fixture
                .service
                .status(now())
                .await
                .unwrap()
                .metrics
                .requests_total,
            0
        );

        fixture.server.shutdown().await;
        let _ = fixture.coordinator_transport.close().await;
        let _ = fixture.client_transport.close().await;
    }

    #[tokio::test]
    async fn pending_batch_device_is_limited_until_accepted_then_gets_active_retry() {
        let fixture = enrollment_fixture(true).await;
        let token = fixture
            .issue_token(TokenKind::Batch, None, None, Some(2))
            .await;
        let client = fixture.client();
        let request = enrollment_request(&fixture.client_key, &token, "claimed-name", 1);
        let pending = client
            .exchange_enrollment(&fixture.peer, request)
            .await
            .unwrap();
        pending.verify(&fixture.coordinator_id, now()).unwrap();
        assert_eq!(pending.status, EnrollmentResponseStatus::Pending);
        let derived = format!("node-{}", &fixture.client_key.node_id().to_hex()[..12]);
        assert_eq!(pending.hostname, derived);
        assert!(pending.pending_expires_at.is_some());
        assert!(pending.enrolled_at.is_none());

        // A pending registry key is limited: a non-enrollment message is
        // refused and closes the session.
        {
            let (mut stream, _) = client.open_session(&fixture.peer).await.unwrap();
            send_message(
                &mut stream,
                Message::Heartbeat(Heartbeat {
                    node_id: fixture.client_key.node_id(),
                    sequence: 1,
                    sent_at: now(),
                }),
                None,
            )
            .await
            .unwrap();
            let error = match recv_message(&mut stream).await.unwrap().unwrap() {
                Message::OperationError(error) => error,
                other => panic!("expected session_limited, got {other:?}"),
            };
            assert_eq!(error.error.code, "enrollment.session_limited");
            assert!(recv_message(&mut stream).await.unwrap().is_none());
        }

        let accepted = fixture
            .service
            .accept_device(
                fixture.client_key.node_id(),
                Some("accepted-name".into()),
                Some("profile-ref".into()),
                &test_enrollment_operator(),
                now(),
            )
            .await
            .unwrap();
        assert_eq!(accepted.hostname, "accepted-name");

        // After acceptance the device gets a full session; its retry is
        // idempotent and returns the active response with the stable first
        // seen time.
        let retry = enrollment_request(&fixture.client_key, &token, "claimed-name", 2);
        let active = client
            .exchange_enrollment(&fixture.peer, retry)
            .await
            .unwrap();
        active.verify(&fixture.coordinator_id, now()).unwrap();
        assert_eq!(active.status, EnrollmentResponseStatus::Active);
        assert_eq!(active.hostname, "accepted-name");
        assert_eq!(active.first_seen_at, pending.first_seen_at);
        assert!(active.enrolled_at.is_some());
        assert!(active.pending_expires_at.is_none());
        let status = fixture.service.status(now()).await.unwrap();
        assert_eq!(status.counts.devices_active, 1);
        assert_eq!(status.counts.devices_pending, 0);

        fixture.server.shutdown().await;
        let _ = fixture.coordinator_transport.close().await;
        let _ = fixture.client_transport.close().await;
    }

    #[tokio::test]
    async fn revoked_key_handshake_is_refused_and_unknown_peer_without_feature_is_refused() {
        let fixture = enrollment_fixture(true).await;
        let client = fixture.client();
        let token = fixture
            .issue_token(TokenKind::SingleDevice, Some("device-1"), None, None)
            .await;
        let request = enrollment_request(&fixture.client_key, &token, "device-1", 1);
        client
            .exchange_enrollment(&fixture.peer, request)
            .await
            .unwrap();

        let new_key = Arc::new(NodeKeypair::from_secret_bytes([154; 32]));
        let reenroll_token = fixture
            .issue_token(
                TokenKind::SingleDevice,
                Some("device-1"),
                Some(fixture.client_key.node_id()),
                None,
            )
            .await;
        let new_client = IrohRemoteNodePort::new_with_transport(
            fixture.client_config.clone(),
            new_key.clone(),
            fixture.client_transport.clone(),
        );
        let reenroll_request = enrollment_request(&new_key, &reenroll_token, "device-1", 2);
        let pending = new_client
            .exchange_enrollment(&fixture.peer, reenroll_request)
            .await
            .unwrap();
        assert_eq!(pending.status, EnrollmentResponseStatus::Pending);
        assert_eq!(pending.replaces_node_id, Some(fixture.client_key.node_id()));
        fixture
            .service
            .accept_device(
                new_key.node_id(),
                Some("device-1".into()),
                None,
                &test_enrollment_operator(),
                now(),
            )
            .await
            .unwrap();

        // The replaced key is refused at handshake with enrollment.key_revoked.
        let error = match client.open_session(&fixture.peer).await {
            Ok(_) => panic!("revoked key handshake unexpectedly succeeded"),
            Err(error) => error,
        };
        assert!(
            matches!(error, NodError::Enrollment(EnrollmentError::KeyRevoked)),
            "{error:?}"
        );

        // An unknown peer without the optional feature is refused at
        // handshake even while enrollment is enabled.
        let raw_key = Arc::new(NodeKeypair::from_secret_bytes([155; 32]));
        let mut raw_config = iroh_config();
        raw_config.trust.trust_anchors = vec![fixture.coordinator_id.to_hex()];
        let raw_transport = IrohTransport::bind(&raw_config.transport.iroh, &raw_key)
            .await
            .unwrap();
        let ticket = fixture.peer.endpoint.as_deref().unwrap();
        let connection = raw_transport
            .connect(&TransportEndpoint::new(ticket.to_string()))
            .await
            .unwrap();
        let mut stream = connection.open_stream().await.unwrap();
        let hello = create_hello(
            &raw_key,
            vec![NODE_PROTOCOL_VERSION],
            Some("acme".into()),
            Some("default".into()),
            BTreeMap::new(),
            Vec::new(),
            vec!["capabilities-v1".into()],
            Default::default(),
            Nonce::from_bytes([77; 32]),
            now() + chrono::Duration::seconds(60),
        )
        .unwrap();
        send_message(&mut stream, Message::Hello(hello), None)
            .await
            .unwrap();
        let error = match recv_message(&mut stream).await.unwrap().unwrap() {
            Message::OperationError(error) => error,
            other => panic!("expected handshake refusal, got {other:?}"),
        };
        assert_eq!(error.operation_id, "handshake");
        assert_eq!(error.error.kind, ProtocolErrorKind::Auth);
        assert_ne!(error.error.code, "enrollment.session_limited");

        fixture.server.shutdown().await;
        let _ = fixture.coordinator_transport.close().await;
        let _ = fixture.client_transport.close().await;
        let _ = raw_transport.close().await;
    }

    #[tokio::test]
    async fn unknown_peer_is_refused_when_enrollment_is_disabled() {
        let fixture = enrollment_fixture(false).await;
        let client = fixture.client();
        let error = match client.open_session(&fixture.peer).await {
            Ok(_) => panic!("unknown peer unexpectedly admitted with enrollment disabled"),
            Err(error) => error,
        };
        assert!(matches!(error, NodError::Unauthorized { .. }), "{error:?}");
        fixture.server.shutdown().await;
        let _ = fixture.coordinator_transport.close().await;
        let _ = fixture.client_transport.close().await;
    }

    #[tokio::test]
    async fn customer_held_server_closed_gate_admits_delivery_peer_and_refuses_closed_rows() {
        use nod_domain::node_config::{
            AuthorityConfig, AuthorityKind, GitOpsConfig, GitOpsPullAction, GitOpsPullConfig,
        };
        use nod_protocol::messages::{
            AuditAck, BuildLeaseAck, CapabilitiesGet, DesiredStateAck, EventSubscribe, HealthProbe,
            LeaseAck, OperationAccepted, OperationCancel, OperationProgress, OperationResult,
            Presence, StoreClosurePageRequest, SubscriptionAccepted, SubscriptionClosed,
        };

        let server_key = Arc::new(NodeKeypair::from_secret_bytes([150; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([151; 32]));
        let auth_key = Arc::new(NodeKeypair::from_secret_bytes([152; 32]));
        let backup_key = Arc::new(NodeKeypair::from_secret_bytes([153; 32]));
        let mut server_config = iroh_config();
        server_config.identity.node_id = Some(server_key.node_id().to_hex());
        server_config.authority = Some(AuthorityConfig {
            kind: AuthorityKind::CustomerHeld,
            coordinator_node_id: Some(client_key.node_id().to_hex()),
            tenant: None,
            authorization_keys: vec![auth_key.node_id().to_hex(), backup_key.node_id().to_hex()],
            max_validity_days: Some(30),
        });
        server_config.gitops = Some(GitOpsConfig {
            pull: GitOpsPullConfig {
                enabled: true,
                actions: vec![GitOpsPullAction::Switch],
                local_rollback: Some(true),
            },
            ..Default::default()
        });
        server_config.capabilities.enabled = vec![
            NodeCapabilityId::parse(builtin::EXEC_STATUS).unwrap(),
            NodeCapabilityId::parse(builtin::EXEC_HEALTH).unwrap(),
        ];
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor,
            calls: Mutex::new(Vec::new()),
        });
        let (server, _state) = start_test_protocol_server(
            server_key.clone(),
            server_config,
            transport.clone(),
            &[],
            &[builtin::EXEC_STATUS],
            executor.clone(),
            Duration::from_secs(10),
        )
        .await;
        let mut client_config = iroh_config();
        client_config.trust.trust_anchors = vec![server_key.node_id().to_hex()];
        let client = IrohRemoteNodePort::new(client_config, client_key.clone());
        let peer = NodePeer {
            host: "target".into(),
            node_id: Some(server_key.node_id()),
            endpoint: Some(ticket),
            expected_capabilities: Vec::new(),
        };

        // A read-only operation request passes the closed gate and reaches policy.
        {
            let (mut stream, ack) = client.open_session(&peer).await.unwrap();
            assert!(ack
                .features
                .iter()
                .any(|feature| feature == RELEASE_AUTHORIZATION_FEATURE));
            let request = signed_operation(
                &client_key,
                builtin::EXEC_STATUS,
                vec![Principal::node(client_key.node_id(), Some("acme".into()))],
                200,
                None,
                None,
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let error = recv_operation_outcome(&mut stream).await.unwrap_err();
            assert_eq!(error.error.code, "policy.denied");
            assert_ne!(error.error.code, "authorization.remote_path_closed");
        }

        let now_ts = now();
        let node_id = client_key.node_id();
        let mut closed_messages: Vec<Message> = vec![
            Message::Heartbeat(Heartbeat {
                node_id,
                sequence: 1,
                sent_at: now_ts,
            }),
            Message::Presence(Presence {
                node_id,
                online: true,
                tenant: Some("acme".into()),
                sent_at: now_ts,
            }),
            Message::CapabilitiesGet(CapabilitiesGet {
                request_id: "caps-1".into(),
            }),
            Message::OperationCancel(OperationCancel {
                operation_id: "op-1".into(),
                requested_at: now_ts,
                reason: None,
            }),
            Message::EventSubscribe(EventSubscribe {
                subscription_id: "sub-1".into(),
                stream: "events".into(),
                after_cursor: None,
                kinds: Vec::new(),
            }),
            Message::SubscriptionAccepted(SubscriptionAccepted {
                subscription_id: "sub-1".into(),
                stream: "events".into(),
            }),
            Message::SubscriptionClosed(SubscriptionClosed {
                subscription_id: "sub-1".into(),
                reason: "done".into(),
            }),
            Message::AuditAck(AuditAck {
                batch_id: "batch-1".into(),
                through_sequence: 0,
                accepted: true,
                error: None,
            }),
            Message::DesiredStateAck(DesiredStateAck {
                version: 1,
                authority_epoch: 1,
                revision: "rev".into(),
                accepted: true,
                error: None,
            }),
            Message::LeaseAck(LeaseAck {
                lease_id: "lease-1".into(),
                authority_epoch: 1,
                accepted: true,
                error: None,
            }),
            Message::HealthProbe(HealthProbe {
                probe_id: "probe-1".into(),
                target: "web".into(),
                timeout_ms: 10,
            }),
            Message::OperationAccepted(OperationAccepted {
                operation_id: "op-1".into(),
                accepted_at: now_ts,
                deadline: now_ts + chrono::Duration::seconds(60),
            }),
            Message::OperationProgress(OperationProgress {
                operation_id: "op-1".into(),
                sequence: 1,
                step: "s".into(),
                host: None,
                message: None,
                percent: Some(1),
            }),
            Message::OperationResult(OperationResult {
                operation_id: "op-1".into(),
                idempotency_key: "key-1".into(),
                completed_at: now_ts,
                result: serde_json::json!({}),
                duration_ms: None,
            }),
            Message::GitOpsPermitAck(GitOpsPermitAck {
                permit_id: "p-ack".into(),
                accepted: true,
                queued: true,
                authority_epoch: 1,
                sequence: 1,
                code: None,
                message: None,
            }),
            Message::StoreClosurePageRequest(StoreClosurePageRequest {
                request_id: "req-1".into(),
                root: "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-root".into(),
                closure_digest: None,
                offset: 0,
                limit: None,
            }),
        ];
        // Build lease row.
        {
            use nod_domain::build::descriptor::{
                AuthorityId, BuildRequirements, CampaignId, LeaseId, StepId, VerificationMode,
            };
            use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
            use nod_domain::build::model::{BuildPlanHash, GraphDigest};
            let mut lease = BuildLease {
                schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
                lease_id: LeaseId::parse("lease-closed").unwrap(),
                campaign_id: CampaignId::parse("campaign-closed").unwrap(),
                plan_hash: BuildPlanHash::from_hex(&"a".repeat(64)).unwrap(),
                graph_digest: GraphDigest::from_hex(&"b".repeat(64)).unwrap(),
                steps: vec![BuildLeaseStep {
                    step_id: StepId::parse("leaf").unwrap(),
                    attempt: 1,
                    action_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"action"),
                    input_digests: Vec::new(),
                    requirements: BuildRequirements::default(),
                }],
                input_refs: Vec::new(),
                verification: VerificationMode::TrustedBuilder,
                coordinator_node_id: node_id,
                builder_node_id: server_key.node_id(),
                authority_id: AuthorityId::parse("authority-1").unwrap(),
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                nonce: Nonce::from_bytes([2; 32]),
                issued_at: now_ts,
                expires_at: now_ts + chrono::Duration::seconds(60),
                policy_constraints: Default::default(),
                tenant: Some("acme".into()),
                trust_domain: Some("default".into()),
                graph_ref: None,
                signature: None,
            };
            lease.sign(&client_key).unwrap();
            closed_messages.push(Message::BuildLease(Box::new(lease)));
        }
        // Build response row.
        closed_messages.push(Message::BuildLeaseAck(BuildLeaseAck {
            schema_version: nod_domain::build::BUILD_MESSAGE_SCHEMA_VERSION,
            campaign_id: nod_domain::build::descriptor::CampaignId::parse("c-1").unwrap(),
            lease_id: nod_domain::build::descriptor::LeaseId::parse("l-1").unwrap(),
            builder_node_id: server_key.node_id(),
            fencing_token: 1,
            authority_id: nod_domain::build::descriptor::AuthorityId::parse("a-1").unwrap(),
            authority_epoch: 1,
            authority_sequence: 1,
            accepted: true,
            queued: true,
            reason_code: None,
            reason: None,
            renewed_expires_at: None,
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            issued_at: now_ts,
            expires_at: now_ts + chrono::Duration::seconds(60),
            nonce: Nonce::from_bytes([3; 32]),
            signature: None,
        }));

        for message in closed_messages {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            send_message(&mut stream, message, None).await.unwrap();
            let reply = recv_message(&mut stream).await.unwrap().unwrap();
            match reply {
                Message::OperationError(error) => {
                    assert_eq!(
                        error.error.code, "authorization.remote_path_closed",
                        "unexpected error: {:?}",
                        error
                    );
                }
                other => panic!("expected remote_path_closed, got {other:?}"),
            }
            // The stream is closed after refusal.
            match recv_message(&mut stream).await {
                Ok(None) | Err(_) => {}
                Ok(Some(other)) => {
                    panic!("stream stayed open after closed-path refusal: {other:?}")
                }
            }
        }

        // Closed capability request is refused before policy evaluation.
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            let request = signed_operation(
                &client_key,
                "exec.activate",
                vec![Principal::node(node_id, Some("acme".into()))],
                201,
                None,
                None,
            );
            send_message(
                &mut stream,
                Message::OperationRequest(Box::new(request)),
                None,
            )
            .await
            .unwrap();
            let reply = recv_message(&mut stream).await.unwrap().unwrap();
            match reply {
                Message::OperationError(error) => {
                    assert_eq!(error.error.code, "authorization.remote_path_closed");
                }
                other => panic!("expected remote_path_closed, got {other:?}"),
            }
        }

        // Unknown/future message fails closed without invoking any capability.
        {
            let (mut stream, _) = client.open_session(&peer).await.unwrap();
            let unknown = serde_json::json!({
                "protocol_version": 1,
                "message_id": "future-1",
                "sent_at": now_ts,
                "message": { "type": "future_message", "data": {} },
            });
            let bytes = nod_domain::canonical::canonical_json(&unknown).unwrap();
            stream.send(&bytes).await.unwrap();
            let reply = recv_message(&mut stream).await;
            assert!(
                matches!(reply, Ok(None) | Err(_)),
                "unexpected reply: {reply:?}"
            );
        }
        assert!(executor.calls.lock().await.is_empty());

        server.shutdown().await;
        let _ = transport.close().await;
    }
}
