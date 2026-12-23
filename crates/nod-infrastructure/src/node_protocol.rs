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
use nod_application::contract::ApiError;
use nod_application::protocol_error::protocol_error_from_api;
use nod_domain::capability::{
    CapabilityDescriptor, EffectiveCapability, NodeCapabilitySet, NodeDescriptor, NodeLimits,
};
use nod_domain::errors::NodError;
use nod_domain::host::NodePeer;
use nod_domain::identity::{NodeId, NodeKeypair, TrustAnchors};
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
    RemoteNodePort,
};
use nod_domain::ports::transport::{StreamPort, TransportEndpoint, TransportPort};
use nod_domain::time::now;
use nod_domain::trust::Principal;
use nod_protocol::codec::{decode_payload, encode_payload, NODE_PROTOCOL_VERSION};
use nod_protocol::error::{ProtocolErrorBody, ProtocolErrorKind};
use nod_protocol::handshake::{
    create_ack, create_finish, create_hello, HandshakeError, HandshakeExpectation, NodeHelloAck,
    SessionParameters,
};
use nod_protocol::messages::{
    Envelope, Message, OperationAccepted, OperationError, OperationProgress, OperationRequest,
    OperationResult,
};
use tokio::sync::{mpsc, watch, Mutex};
use tokio::task::{JoinHandle, JoinSet};

use crate::capabilities::detect_runtime_environment;
use crate::crypto::random_nonce;
use crate::transport::{IrohBindOptions, IrohEndpointTicket, IrohTransport};

const NODE_FEATURES: &[&str] = &["capabilities-v1"];
const HANDSHAKE_TIMEOUT_SECS: u64 = 60;
const OPERATION_DEADLINE_SECS: u64 = 300;

fn node_features() -> Vec<String> {
    NODE_FEATURES
        .iter()
        .map(|feature| (*feature).to_string())
        .collect()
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

async fn send_message(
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

async fn recv_message(stream: &mut Box<dyn StreamPort>) -> Result<Option<Message>, NodError> {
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

fn protocol_error_to_nod(body: &ProtocolErrorBody) -> NodError {
    let message = body.message.clone();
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

fn handshake_error_to_nod(error: HandshakeError) -> NodError {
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
        transport: Arc<IrohTransport>,
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        mut descriptor: NodeDescriptor,
        executor: Arc<dyn CapabilityExecutorPort>,
    ) -> Result<Self, NodError> {
        if descriptor.node_id.is_empty() {
            descriptor.node_id = keypair.node_id().to_hex();
        }
        let expectation = HandshakeExpectation {
            anchors: config.peer_trust_anchors()?,
            tenant: config.trust.tenant.clone(),
            trust_domain: config.trust.trust_domain.clone(),
            required_features: node_features(),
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
                            let mut conn_shutdown = shutdown_rx.clone();
                            connections.spawn(async move {
                                let mut streams = JoinSet::new();
                                loop {
                                    tokio::select! {
                                        biased;
                                        changed = conn_shutdown.changed() => {
                                            if changed.is_err() || *conn_shutdown.borrow() {
                                                break;
                                            }
                                        }
                                        stream = connection.accept_stream() => match stream {
                                            Ok(stream) => {
                                                let keypair = keypair.clone();
                                                let expectation = expectation.clone();
                                                let capabilities = capabilities.clone();
                                                let limits = limits.clone();
                                                let labels = labels.clone();
                                                let executor = executor.clone();
                                                streams.spawn(async move {
                                                    if let Err(error) = handle_server_stream(
                                                        stream,
                                                        keypair,
                                                        expectation,
                                                        capabilities,
                                                        limits,
                                                        labels,
                                                        executor,
                                                    )
                                                    .await
                                                    {
                                                        tracing::debug!(%error, "node protocol stream ended");
                                                    }
                                                });
                                            }
                                            Err(_) => break,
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
    if !expectation.anchors.contains(&hello.node_id) {
        let body = ProtocolErrorBody::new(
            ProtocolErrorKind::Auth,
            "handshake.unauthorized",
            "peer node id is not a configured trust anchor or explicit peer",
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
    if hello.tenant != expectation.tenant || hello.trust_domain != expectation.trust_domain {
        let body = ProtocolErrorBody::new(
            ProtocolErrorKind::Auth,
            "handshake.unauthorized",
            "tenant or trust-domain binding mismatch",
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

    loop {
        let Some(message) = recv_message(&mut stream).await? else {
            break;
        };
        let Message::OperationRequest(request) = message else {
            let body = ProtocolErrorBody::new(
                ProtocolErrorKind::Transport,
                "protocol.invalid",
                "expected OperationRequest",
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
        };
        handle_server_operation(
            &mut stream,
            *request,
            session.peer_node_id,
            executor.clone(),
        )
        .await?;
    }
    Ok(())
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
}

impl IrohRemoteNodePort {
    /// Builds a remote node client for the local node identity/config.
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
        let transport = IrohTransport::bind_with_options(
            &self.config.transport.iroh,
            &self.keypair,
            IrohBindOptions::default(),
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
            required_features: node_features(),
        }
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
        let ticket = IrohEndpointTicket::parse(endpoint).map_err(|error| {
            NodError::transport(
                "transport.unavailable",
                format!("invalid peer endpoint for `{}`: {error}", peer.host),
            )
        })?;
        let ticket_node_id = ticket
            .node_id()
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let configured_node_id = peer.node_id.or_else(|| {
            named_peer
                .and_then(|configured| configured.node_id().ok())
                .or_else(|| pinned_peer.and_then(|configured| configured.node_id().ok()))
        });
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
        let connection = tokio::time::timeout(
            Duration::from_secs(10),
            transport.connect(&TransportEndpoint::new(ticket.encode().map_err(
                |error| NodError::transport("transport.unavailable", error.to_string()),
            )?)),
        )
        .await
        .map_err(|_| NodError::transport("transport.unavailable", "connect timed out"))?
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let mut stream = connection
            .open_stream()
            .await
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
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
            vec![Principal::local_user("local", None, Vec::new())]
        } else {
            request.actor_chain.clone()
        };
        let deadline = request
            .deadline
            .unwrap_or_else(|| now() + chrono::Duration::seconds(OPERATION_DEADLINE_SECS as i64));
        let operation = OperationRequest {
            operation_id: request.operation_id.clone(),
            idempotency_key: request.idempotency_key.clone(),
            capability: request.capability.clone(),
            capability_version: request.capability_version.clone(),
            target: request.target.clone(),
            arguments: request.arguments.clone(),
            actor_chain,
            delegation_grant: None,
            plan_hash: request.plan_hash.clone(),
            approval_assertion: None,
            authority_epoch: None,
            deadline,
        };
        operation
            .validate()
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
}

/// Converts a peer's protocol error body into the shared domain error.
pub fn node_error_from_protocol(body: &ProtocolErrorBody) -> NodError {
    protocol_error_to_nod(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nod_domain::capability::{
        builtin, CapabilityEnvironment, NodeCapabilityId, NodeCapabilitySet,
    };
    use nod_domain::node_config::{
        CapabilitiesConfig, IrohTransportConfig, NodeConfig, TransportConfig, TrustConfig,
    };
    use nod_domain::ports::capability_executor::CapabilityResult;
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
            "3.0.0",
            vec!["nod-node/1".into()],
            &NodeCapabilitySet::builtin(),
            &env,
        );
        descriptor.node_id = keypair.node_id().to_hex();
        descriptor
    }

    #[tokio::test]
    async fn iroh_client_and_server_execute_capability_with_typed_errors() {
        let server_key = Arc::new(NodeKeypair::from_secret_bytes([71; 32]));
        let client_key = Arc::new(NodeKeypair::from_secret_bytes([72; 32]));
        let mut server_config = iroh_config();
        server_config.trust = TrustConfig {
            trust_anchors: vec![client_key.node_id().to_hex()],
            ..Default::default()
        };
        let mut client_config = iroh_config();
        client_config.trust = TrustConfig {
            trust_anchors: vec![server_key.node_id().to_hex()],
            ..Default::default()
        };
        let transport = IrohTransport::bind(&server_config.transport.iroh, &server_key)
            .await
            .unwrap();
        let ticket = transport.ticket().unwrap().encode().unwrap();
        let server_descriptor = descriptor(&server_config, &server_key);
        let executor = Arc::new(EchoExecutor {
            descriptor: server_descriptor.clone(),
            calls: Mutex::new(Vec::new()),
        });
        let server = NodeProtocolServer::start(
            transport.clone(),
            server_config,
            server_key.clone(),
            server_descriptor,
            executor.clone(),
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
}
