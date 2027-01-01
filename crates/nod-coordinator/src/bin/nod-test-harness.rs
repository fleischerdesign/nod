//! In-repo VM test harness for coordinator/gateway and TLS-fallback paths.
//! This is test infrastructure, not a product command.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nod_application::contract::ApiError;
use nod_application::coordinator::CoordinatorControlPort;
use nod_application::execution::ExecutionRouter;
use nod_coordinator::harness::{
    allow_policy, client_config, coordinator_authority, direct_iroh_config, node_descriptor,
    start_tls_node, HarnessExecutor, TestCoordinator, TestCoordinatorSpec, TestNodeSpec,
};
use nod_coordinator::{CoordinatorNodeRegistration, CoordinatorWorker, CoordinatorWorkerConfig};
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::governance::PolicyDocument;
use nod_domain::host::NodePeer;
use nod_domain::identity::{
    EnrollmentToken, NodeId, NodeKeypair, RevocationList, Signature, TrustAnchors,
};
use nod_domain::node_config::{
    GitOpsPullAction, IrohRelayMode, IrohTransportConfig, NodeConfig, TransportConfig, TrustConfig,
};
use nod_domain::permit::{GitOpsPermit, StoreClosureSource};
use nod_domain::ports::capability_executor::{CapabilityRequest, RemoteNodePort};
use nod_domain::ports::transport::{StreamPort, TransportEndpoint, TransportPort};
use nod_domain::release_authorization::parse_authorization_bytes;
use nod_domain::time::now;
use nod_domain::trust::Principal;
use nod_infrastructure::crypto::random_nonce;
use nod_infrastructure::node_protocol::IrohRemoteNodePort;
use nod_infrastructure::transport::{IrohBindOptions, IrohEndpointTicket, IrohTransport};
use nod_protocol::codec::{decode_payload, encode_payload, NODE_PROTOCOL_VERSION};
use nod_protocol::handshake::{create_finish, create_hello, HandshakeExpectation};
use nod_protocol::messages::{Envelope, Heartbeat, Message, PolicyUpdate, TrustUpdate};
use nod_protocol::{
    BUILD_GRAPH_FEATURE, GIT_OPS_PERMIT_FEATURE, RELEASE_AUTHORIZATION_FEATURE,
    REMOTE_ENROLLMENT_FEATURE, STORE_PATH_FEATURE,
};

struct Args {
    mode: String,
    values: BTreeMap<String, Vec<String>>,
}

impl Args {
    fn parse() -> Result<Self, NodError> {
        let mut args = std::env::args().skip(1);
        let mode = args.next().ok_or_else(|| {
            NodError::config(
                "usage: nod-test-harness <coordinate|tls|enrollment-probe|legacy-token|capability-probe|authority-probe|closure-digest> [flags]",
            )
        })?;
        let mut values: BTreeMap<String, Vec<String>> = BTreeMap::new();
        while let Some(flag) = args.next() {
            if !flag.starts_with("--") {
                return Err(NodError::config(format!("unexpected argument `{flag}`")));
            }
            let value = args
                .next()
                .ok_or_else(|| NodError::config(format!("missing value for `{flag}`")))?;
            values.entry(flag).or_default().push(value);
        }
        Ok(Self { mode, values })
    }

    fn one(&self, flag: &str) -> Option<&str> {
        self.values
            .get(flag)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    fn required(&self, flag: &str) -> Result<&str, NodError> {
        self.one(flag)
            .ok_or_else(|| NodError::config(format!("missing required flag `{flag}`")))
    }

    fn many(&self, flag: &str) -> Vec<String> {
        self.values.get(flag).cloned().unwrap_or_default()
    }

    fn seed(&self, flag: &str, default: u8) -> Result<u8, NodError> {
        match self.one(flag) {
            Some(raw) => raw
                .parse::<u8>()
                .map_err(|_| NodError::config(format!("invalid `{flag}` seed `{raw}`"))),
            None => Ok(default),
        }
    }
}

fn transport_from_args(args: &Args) -> Result<TransportConfig, NodError> {
    let bind_addr = args.one("--bind").map(ToOwned::to_owned);
    let relay_urls = args.many("--relay-url");
    let relay_tls_roots = args
        .many("--relay-tls-root")
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    let relay_mode = match args.one("--relay-mode").unwrap_or("direct_only") {
        "direct_only" => IrohRelayMode::DirectOnly,
        "configured" => IrohRelayMode::Configured,
        other => {
            return Err(NodError::config(format!(
                "unsupported relay mode `{other}`"
            )))
        }
    };
    let iroh = IrohTransportConfig {
        enabled: true,
        relay_mode,
        relay_urls,
        relay_tls_roots,
        bind_addr,
        ipv4: true,
        ipv6: false,
        port: 0,
        ..Default::default()
    };
    iroh.validate()?;
    Ok(TransportConfig {
        iroh,
        tls_fallback: None,
    })
}

async fn coordinate(args: &Args) -> Result<serde_json::Value, NodError> {
    let target_id = NodeId::parse_hex(args.required("--target-node-id")?)
        .map_err(|error| NodError::config(error.to_string()))?;
    let target_ticket = args.required("--target-ticket")?.to_string();
    let revision = args.required("--revision")?.to_string();
    let tenant = args.one("--tenant").unwrap_or("acme").to_string();
    let trust_domain = args.one("--trust-domain").unwrap_or("default").to_string();
    let gateway_seed = args.seed("--seed", 201)?;
    let platform_seed = args.seed("--platform-seed", 203)?;
    let transport = transport_from_args(args)?;
    let gateway_id = NodeKeypair::from_secret_bytes([gateway_seed; 32]).node_id();
    let platform_key = Arc::new(NodeKeypair::from_secret_bytes([platform_seed; 32]));

    let mut spec = TestCoordinatorSpec::new(gateway_seed);
    spec.tenant = Some(tenant.clone());
    spec.trust_domain = Some(trust_domain.clone());
    spec.node_anchors = vec![platform_key.node_id(), target_id];
    spec.policy = Some(allow_policy(
        &[format!("platform:{tenant}/*")],
        &["coordinate.apply".into()],
    ));
    spec.capabilities = vec!["coordinate.apply".into()];
    spec.transport = Some(transport);
    let gateway = TestCoordinator::start(spec, true).await?;
    gateway
        .worker
        .register_node(CoordinatorNodeRegistration::new(
            target_id,
            "vm-target",
            target_ticket,
            Some(tenant.clone()),
            Some(trust_domain.clone()),
        ))?;
    gateway.worker.refresh_node(target_id, now()).await?;

    let mut platform_config = client_config(
        Some(tenant.clone()),
        Some(trust_domain.clone()),
        &[gateway_id],
    );
    platform_config.transport = direct_iroh_config();
    let platform_client = IrohRemoteNodePort::new(platform_config, platform_key);
    let gateway_peer = NodePeer {
        host: "gateway".into(),
        node_id: Some(gateway_id),
        endpoint: Some(gateway.ticket.clone()),
        expected_capabilities: vec![NodeCapabilityId::parse("coordinate.apply").unwrap()],
    };
    let request = CapabilityRequest::new(
        NodeCapabilityId::parse("coordinate.apply").unwrap(),
        "gateway",
        serde_json::json!({
            "targets": [target_id],
            "desired_state": {"resources": [{"kind": "vm-coordinator", "id": revision}]},
            "revision": revision,
            "authority_epoch": 1
        }),
    )
    .with_actor_chain(vec![Principal::platform(
        tenant.clone(),
        "operator",
        vec!["operator".into()],
    )]);
    let result = platform_client
        .execute_capability(&gateway_peer, request, None)
        .await?;
    let report = serde_json::json!({
        "ok": true,
        "gateway_node_id": gateway_id.to_hex(),
        "target_node_id": target_id.to_hex(),
        "revision": revision,
        "result": result.result,
    });
    gateway.stop().await;
    Ok(report)
}

async fn tls(args: &Args) -> Result<serde_json::Value, NodError> {
    let client_seed = args.seed("--client-seed", 211)?;
    let node_seed = args.seed("--node-seed", 212)?;
    let client_key = Arc::new(NodeKeypair::from_secret_bytes([client_seed; 32]));
    let client_id = client_key.node_id();
    let node_id = NodeKeypair::from_secret_bytes([node_seed; 32]).node_id();
    let spec = TestNodeSpec::new("tls-node", node_seed)
        .with_trust_anchors([client_id])
        .with_capabilities(vec!["exec.probe".into()])
        .with_authority(coordinator_authority(client_id, Some("acme".into())))
        .with_policy(allow_policy(
            &[format!("node:{client_id}")],
            &["exec.probe".into()],
        ));
    let (gateway, server, client, _, _holder) =
        start_tls_node(spec, client_key.clone(), &[node_id]).await?;
    let local_executor = Arc::new(HarnessExecutor::new(
        node_descriptor(
            &client_config(Some("acme".into()), Some("default".into()), &[node_id]),
            &client_key,
        ),
        Arc::new(Mutex::new(Vec::new())),
    ));
    let client = Arc::new(client);
    let remote_tls: Arc<dyn RemoteNodePort> = client.clone();
    let control_tls: Arc<dyn CoordinatorControlPort> = client.clone();
    let router = Arc::new(ExecutionRouter::new(local_executor, remote_tls.clone()));
    let worker = CoordinatorWorker::new(
        CoordinatorWorkerConfig::new(
            client_key.clone(),
            Some("acme".into()),
            Some("default".into()),
        ),
        remote_tls,
        control_tls,
        router,
    );
    worker.register_node(CoordinatorNodeRegistration::new(
        node_id,
        "tls-node",
        gateway.url(),
        Some("acme".into()),
        Some("default".into()),
    ))?;
    worker.refresh_node(node_id, now()).await?;
    let result = worker
        .execute_capability(
            node_id,
            "exec.probe",
            serde_json::json!({"tls": true}),
            None,
            None,
            None,
            None,
            None,
        )
        .await?;
    let delivered = worker
        .set_desired_state(
            node_id,
            serde_json::json!({"resources": []}),
            "tls-rev-1",
            Some(1),
            now(),
        )
        .await?;
    let report = serde_json::json!({
        "ok": true,
        "transport": "tls_fallback",
        "node_id": node_id.to_hex(),
        "echo": result["echo"],
        "desired_state": delivered.state,
    });
    server.shutdown().await;
    let _ = gateway.close().await;
    Ok(report)
}

fn keypair_from_args(args: &Args, default_seed: u8) -> Result<Arc<NodeKeypair>, NodError> {
    if let Some(path) = args.one("--key-file") {
        let raw = std::fs::read(path)
            .map_err(|_| NodError::config(format!("cannot read key file `{path}`")))?;
        let bytes: [u8; 32] = raw
            .try_into()
            .map_err(|_| NodError::config(format!("key file `{path}` must contain 32 bytes")))?;
        return Ok(Arc::new(NodeKeypair::from_secret_bytes(bytes)));
    }
    let seed = args.seed("--seed", default_seed)?;
    Ok(Arc::new(NodeKeypair::from_secret_bytes([seed; 32])))
}

fn target_from_args(args: &Args) -> Result<(String, NodeId), NodError> {
    let ticket = args.required("--target-ticket")?.to_string();
    let parsed = IrohEndpointTicket::parse(&ticket)
        .map_err(|error| NodError::config(format!("invalid target ticket: {error}")))?;
    let target_id = match args.one("--target-node-id") {
        Some(raw) => NodeId::parse_hex(raw)
            .map_err(|error| NodError::config(format!("invalid target node id: {error}")))?,
        None => parsed
            .node_id()
            .map_err(|error| NodError::config(format!("invalid ticket node id: {error}")))?,
    };
    Ok((ticket, target_id))
}

fn probe_transport_config(
    args: &Args,
    tenant: &str,
    domain: &str,
    target_id: NodeId,
) -> Result<NodeConfig, NodError> {
    Ok(NodeConfig {
        trust: TrustConfig {
            tenant: Some(tenant.to_string()),
            trust_domain: Some(domain.to_string()),
            trust_anchors: vec![target_id.to_hex()],
            ..Default::default()
        },
        transport: transport_from_args(args)?,
        ..Default::default()
    })
}

fn legacy_token(args: &Args) -> Result<serde_json::Value, NodError> {
    let keypair = keypair_from_args(args, 101)?;
    let token_id = args
        .one("--token-id")
        .unwrap_or("legacy-vm-enrollment-token")
        .to_string();
    let tenant = args.one("--tenant").unwrap_or("acme").to_string();
    let trust_domain = args.one("--trust-domain").unwrap_or("default").to_string();
    let ttl_secs = args
        .one("--ttl-secs")
        .map(|value| value.parse::<i64>())
        .transpose()
        .map_err(|_| NodError::config("invalid `--ttl-secs`"))?
        .unwrap_or(3_600);
    let issued_at = now();
    let mut token = EnrollmentToken {
        token_id,
        tenant,
        trust_domain,
        coordinator_node_id: keypair.node_id(),
        issued_at,
        expires_at: issued_at + chrono::Duration::seconds(ttl_secs),
        nonce: random_nonce()?,
        signature: Signature::from_bytes([0; 64]),
    };
    token.sign(&keypair).map_err(NodError::from)?;
    serde_json::to_value(&token)
        .map_err(|error| NodError::internal(format!("cannot serialize legacy token: {error}")))
}

async fn send_probe_message(
    stream: &mut Box<dyn StreamPort>,
    message: Message,
) -> Result<(), NodError> {
    let message_id = format!(
        "probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    );
    let envelope = Envelope {
        protocol_version: NODE_PROTOCOL_VERSION,
        message_id,
        correlation_id: None,
        sent_at: now(),
        message,
    };
    let bytes = encode_payload(&envelope)
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    stream
        .send(&bytes)
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))
}

async fn recv_probe_message(stream: &mut Box<dyn StreamPort>) -> Result<Option<Message>, NodError> {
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

async fn enrollment_probe(args: &Args) -> Result<serde_json::Value, NodError> {
    let keypair = keypair_from_args(args, 99)?;
    let (ticket, target_id) = target_from_args(args)?;
    let tenant = args.one("--tenant").unwrap_or("acme").to_string();
    let domain = args.one("--trust-domain").unwrap_or("default").to_string();
    let message_kind = args.one("--message").unwrap_or("heartbeat").to_string();
    let config = probe_transport_config(args, &tenant, &domain, target_id)?;
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &keypair,
        IrohBindOptions::default(),
    )
    .await
    .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let connection = transport
        .connect(&TransportEndpoint::new(ticket.clone()))
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let mut stream = connection
        .open_stream()
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let features = vec![
        "capabilities-v1".to_string(),
        GIT_OPS_PERMIT_FEATURE.to_string(),
        BUILD_GRAPH_FEATURE.to_string(),
        STORE_PATH_FEATURE.to_string(),
        REMOTE_ENROLLMENT_FEATURE.to_string(),
    ];
    let hello = create_hello(
        &keypair,
        vec![NODE_PROTOCOL_VERSION],
        Some(tenant.clone()),
        Some(domain.clone()),
        BTreeMap::new(),
        Vec::new(),
        features,
        Default::default(),
        random_nonce()?,
        now() + chrono::Duration::seconds(60),
    )
    .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    send_probe_message(&mut stream, Message::Hello(hello.clone())).await?;
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        recv_probe_message(&mut stream),
    )
    .await
    .map_err(|_| NodError::timeout("enrollment probe handshake reply timed out"))??;
    let ack = match reply {
        Some(Message::HelloAck(ack)) => ack,
        Some(Message::OperationError(error)) => {
            let report = serde_json::json!({
                "ok": true,
                "handshake": "refused",
                "message": message_kind,
                "error_code": error.error.code,
                "error_kind": format!("{:?}", error.error.kind),
                "operation_id": error.operation_id,
                "retryable": error.error.retryable,
            });
            let _ = transport.close().await;
            return Ok(report);
        }
        Some(other) => {
            let _ = transport.close().await;
            return Err(NodError::transport(
                "transport.protocol",
                format!("expected NodeHelloAck, got {other:?}"),
            ));
        }
        None => {
            let _ = transport.close().await;
            return Err(NodError::transport(
                "transport.unavailable",
                "coordinator closed before handshake acknowledgement",
            ));
        }
    };
    let expectation = HandshakeExpectation {
        anchors: TrustAnchors::new([target_id]),
        tenant: Some(tenant.clone()),
        trust_domain: Some(domain.clone()),
        required_features: vec!["capabilities-v1".into()],
    };
    ack.verify(&hello, &expectation, now())
        .map_err(|error| NodError::unauthorized(error.to_string()))?;
    let finish = create_finish(&keypair, &hello, &ack)
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    send_probe_message(&mut stream, Message::HandshakeFinish(finish)).await?;
    let message = match message_kind.as_str() {
        "heartbeat" => Message::Heartbeat(Heartbeat {
            node_id: keypair.node_id(),
            sequence: 1,
            sent_at: now(),
        }),
        other => {
            let _ = transport.close().await;
            return Err(NodError::config(format!(
                "unsupported enrollment probe message `{other}`"
            )));
        }
    };
    send_probe_message(&mut stream, message).await?;
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        recv_probe_message(&mut stream),
    )
    .await
    .map_err(|_| NodError::timeout("enrollment probe reply timed out"))??;
    let (error_code, error_kind, operation_id, unexpected) = match reply {
        Some(Message::OperationError(error)) => (
            Some(error.error.code),
            Some(format!("{:?}", error.error.kind)),
            Some(error.operation_id),
            None,
        ),
        Some(other) => (None, None, None, Some(format!("{other:?}"))),
        None => (
            None,
            None,
            None,
            Some("coordinator closed without OperationError".into()),
        ),
    };
    let stream_closed = if error_code.is_some() {
        matches!(
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                recv_probe_message(&mut stream)
            )
            .await,
            Ok(Ok(None))
        )
    } else {
        false
    };
    let _ = transport.close().await;
    Ok(serde_json::json!({
        "ok": unexpected.is_none(),
        "handshake": "completed",
        "message": message_kind,
        "error_code": error_code,
        "error_kind": error_kind,
        "operation_id": operation_id,
        "stream_closed": stream_closed,
        "unexpected": unexpected,
    }))
}

async fn capability_probe(args: &Args) -> Result<serde_json::Value, NodError> {
    let keypair = keypair_from_args(args, 101)?;
    let (ticket, target_id) = target_from_args(args)?;
    let tenant = args.one("--tenant").unwrap_or("acme").to_string();
    let domain = args.one("--trust-domain").unwrap_or("default").to_string();
    let config = probe_transport_config(args, &tenant, &domain, target_id)?;
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &keypair,
        IrohBindOptions::default(),
    )
    .await
    .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let client = IrohRemoteNodePort::new_with_transport(config, keypair.clone(), transport.clone());
    let peer = NodePeer {
        host: "coordinator".into(),
        node_id: Some(target_id),
        endpoint: Some(ticket),
        expected_capabilities: Vec::new(),
    };
    let capability_name = args.one("--capability").unwrap_or("exec.probe");
    let capability = NodeCapabilityId::parse(capability_name)
        .map_err(|error| NodError::config(format!("invalid capability: {error}")))?;
    let arguments = match args.one("--arguments") {
        Some(raw) => serde_json::from_str(raw)
            .map_err(|error| NodError::config(format!("invalid --arguments JSON: {error}")))?,
        None => serde_json::json!({"probe": true}),
    };
    let request = CapabilityRequest::new(capability, "coordinator", arguments)
        .with_actor_chain(vec![Principal::node(keypair.node_id(), Some(tenant))]);
    let report = match client.execute_capability(&peer, request, None).await {
        Ok(result) => serde_json::json!({
            "ok": true,
            "allowed": true,
            "capability": capability_name,
            "result": result.result,
        }),
        Err(error) => {
            let api = ApiError::from(error);
            serde_json::json!({
                "ok": true,
                "allowed": false,
                "capability": capability_name,
                "error_code": api.body.code,
                "error_kind": format!("{:?}", api.body.kind),
                "error_message": api.body.message,
                "retryable": api.body.retryable,
            })
        }
    };
    let _ = transport.close().await;
    Ok(report)
}

async fn recv_reply_report(
    stream: &mut Box<dyn StreamPort>,
    kind: &str,
) -> Result<serde_json::Value, NodError> {
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        recv_probe_message(stream),
    )
    .await
    .map_err(|_| NodError::timeout(format!("authority probe `{kind}` reply timed out")))??;
    let mut report = serde_json::json!({ "ok": true, "kind": kind });
    match reply {
        Some(Message::GitOpsPermitAck(ack)) => {
            report["reply"] = serde_json::json!("permit_ack");
            report["accepted"] = serde_json::json!(ack.accepted);
            report["queued"] = serde_json::json!(ack.queued);
            report["code"] = serde_json::json!(ack.code);
            report["message"] = serde_json::json!(ack.message);
        }
        Some(Message::OperationError(error)) => {
            report["reply"] = serde_json::json!("operation_error");
            report["code"] = serde_json::json!(error.error.code);
            report["message"] = serde_json::json!(error.error.message);
            report["operation_id"] = serde_json::json!(error.operation_id);
        }
        Some(other) => {
            report["reply"] = serde_json::json!("unexpected");
            report["detail"] = serde_json::json!(format!("{other:?}"));
        }
        None => {
            report["reply"] = serde_json::json!("closed");
        }
    }
    let stream_closed = matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            recv_probe_message(stream)
        )
        .await,
        Ok(Ok(None)) | Ok(Err(_)) | Err(_)
    );
    report["stream_closed"] = serde_json::json!(stream_closed);
    Ok(report)
}

async fn authority_probe(args: &Args) -> Result<serde_json::Value, NodError> {
    use nod_domain::build::descriptor::{
        AuthorityId, BuildRequirements, CampaignId, LeaseId, StepId, VerificationMode,
    };
    use nod_domain::build::lease::{BuildLease, BuildLeaseStep};
    use nod_domain::build::model::{BuildPlanHash, GraphDigest};

    let kind = args.one("--kind").unwrap_or("permit").to_string();
    let keypair = keypair_from_args(args, 201)?;
    let (ticket, target_id) = target_from_args(args)?;
    let tenant = args.one("--tenant").unwrap_or("acme").to_string();
    let domain = args.one("--trust-domain").unwrap_or("default").to_string();
    let config = probe_transport_config(args, &tenant, &domain, target_id)?;
    let transport = IrohTransport::bind_with_options(
        &config.transport.iroh,
        &keypair,
        IrohBindOptions::default(),
    )
    .await
    .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let connection = transport
        .connect(&TransportEndpoint::new(ticket.clone()))
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let mut stream = connection
        .open_stream()
        .await
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
    let include_release_feature = args.one("--omit-release-feature").is_none();
    let mut features = vec![
        "capabilities-v1".to_string(),
        GIT_OPS_PERMIT_FEATURE.to_string(),
        BUILD_GRAPH_FEATURE.to_string(),
        STORE_PATH_FEATURE.to_string(),
        REMOTE_ENROLLMENT_FEATURE.to_string(),
    ];
    if include_release_feature {
        features.push(RELEASE_AUTHORIZATION_FEATURE.to_string());
    }
    let hello = create_hello(
        &keypair,
        vec![NODE_PROTOCOL_VERSION],
        Some(tenant.clone()),
        Some(domain.clone()),
        BTreeMap::new(),
        Vec::new(),
        features,
        Default::default(),
        random_nonce()?,
        now() + chrono::Duration::seconds(60),
    )
    .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    send_probe_message(&mut stream, Message::Hello(hello.clone())).await?;
    let reply = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        recv_probe_message(&mut stream),
    )
    .await
    .map_err(|_| NodError::timeout("authority probe handshake reply timed out"))??;
    let ack = match reply {
        Some(Message::HelloAck(ack)) => ack,
        Some(Message::OperationError(error)) => {
            let report = serde_json::json!({
                "ok": true,
                "kind": kind,
                "handshake": "refused",
                "code": error.error.code,
                "message": error.error.message,
            });
            let _ = transport.close().await;
            return Ok(report);
        }
        other => {
            let _ = transport.close().await;
            return Err(NodError::transport(
                "transport.protocol",
                format!("expected NodeHelloAck, got {other:?}"),
            ));
        }
    };
    let expectation = HandshakeExpectation {
        anchors: TrustAnchors::new([target_id]),
        tenant: Some(tenant.clone()),
        trust_domain: Some(domain.clone()),
        required_features: vec!["capabilities-v1".into()],
    };
    ack.verify(&hello, &expectation, now())
        .map_err(|error| NodError::unauthorized(error.to_string()))?;
    let finish = create_finish(&keypair, &hello, &ack)
        .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?;
    send_probe_message(&mut stream, Message::HandshakeFinish(finish)).await?;

    let report = match kind.as_str() {
        "permit" => {
            let authorization = match args.one("--authorization") {
                Some(path) => {
                    let bytes = std::fs::read(path).map_err(|error| {
                        NodError::config(format!("cannot read authorization `{path}`: {error}"))
                    })?;
                    let parsed = parse_authorization_bytes(&bytes).map_err(|error| {
                        NodError::config(format!("invalid authorization: {error}"))
                    })?;
                    Some(parsed)
                }
                None => None,
            };
            let target_host = args.one("--target-host").unwrap_or("target").to_string();
            let permit_target = args
                .one("--permit-target")
                .unwrap_or(&target_host)
                .to_string();
            let action = match args.one("--action").unwrap_or("switch") {
                "switch" => GitOpsPullAction::Switch,
                "test" => GitOpsPullAction::Test,
                "boot" => GitOpsPullAction::Boot,
                "rollback" => GitOpsPullAction::Rollback,
                other => {
                    return Err(NodError::config(format!(
                        "unsupported permit action `{other}`"
                    )))
                }
            };
            let closure = args
                .one("--closure")
                .unwrap_or("/nix/store/0123456789abcdfghijklmnpqrsvwxyz-target")
                .to_string();
            let digest = args.one("--digest").unwrap_or(&"a".repeat(64)).to_string();
            let permit_id = args
                .one("--permit-id")
                .unwrap_or("probe-permit-1")
                .to_string();
            let sequence = args
                .one("--sequence")
                .map(|value| value.parse::<u64>())
                .transpose()
                .map_err(|_| NodError::config("invalid --sequence"))?
                .unwrap_or(1);
            let epoch = args
                .one("--epoch")
                .map(|value| value.parse::<u64>())
                .transpose()
                .map_err(|_| NodError::config("invalid --epoch"))?
                .unwrap_or(1);
            let expires_secs = args
                .one("--expires-secs")
                .map(|value| value.parse::<i64>())
                .transpose()
                .map_err(|_| NodError::config("invalid --expires-secs"))?
                .unwrap_or(300);
            let issued_at = now();
            let mut permit = GitOpsPermit {
                permit_id,
                plan_hash: format!("sha256:{}", "a".repeat(64)),
                revision: "probe".into(),
                target_host: permit_target,
                action,
                expected_closure: if action == GitOpsPullAction::Rollback
                    && args.one("--closure").is_none()
                {
                    String::new()
                } else {
                    closure.clone()
                },
                expected_closure_digest: if action == GitOpsPullAction::Rollback
                    && args.one("--digest").is_none()
                {
                    String::new()
                } else {
                    digest
                },
                store_sources: if action == GitOpsPullAction::Rollback {
                    Vec::new()
                } else {
                    vec![StoreClosureSource {
                        node_id: target_id,
                        source_ticket: "nod-iroh:v1:probe".into(),
                    }]
                },
                release_authorization: authorization,
                authority_epoch: epoch,
                sequence,
                tenant: Some(tenant.clone()),
                trust_domain: Some(domain.clone()),
                issued_at,
                expires_at: issued_at + chrono::Duration::seconds(expires_secs),
                nonce: random_nonce()?,
                signer: keypair.node_id(),
                signature: Signature::from_bytes([0; 64]),
            };
            permit
                .sign(&keypair)
                .map_err(|error| NodError::config(format!("cannot sign probe permit: {error}")))?;
            send_probe_message(&mut stream, Message::GitOpsPermit(Box::new(permit))).await?;
            recv_reply_report(&mut stream, "permit").await?
        }
        "policy-update" => {
            let policy = PolicyDocument::from_toml_str("version = 1\ndefault = \"deny\"\n")
                .map_err(|error| NodError::config(error.to_string()))?;
            let issued_at = now();
            let mut update = PolicyUpdate {
                version: 1,
                policy,
                tenant: Some(tenant.clone()),
                trust_domain: Some(domain.clone()),
                issued_at,
                expires_at: issued_at + chrono::Duration::seconds(300),
                nonce: random_nonce()?,
                signer: keypair.node_id(),
                signature: Signature::from_bytes([0; 64]),
            };
            update
                .sign(&keypair)
                .map_err(|error| NodError::config(format!("cannot sign policy update: {error}")))?;
            send_probe_message(&mut stream, Message::PolicyUpdate(update)).await?;
            recv_reply_report(&mut stream, "policy-update").await?
        }
        "trust-update" => {
            let anchors: Vec<NodeId> = args
                .many("--anchor")
                .iter()
                .map(|raw| {
                    NodeId::parse_hex(raw)
                        .map_err(|error| NodError::config(format!("invalid --anchor: {error}")))
                })
                .collect::<Result<_, _>>()?;
            let issued_at = now();
            let mut update = TrustUpdate {
                version: 1,
                trust_anchors: if anchors.is_empty() {
                    vec![keypair.node_id()]
                } else {
                    anchors
                },
                revocation_list_version: None,
                revocation_digest: None,
                tenant: Some(tenant.clone()),
                trust_domain: Some(domain.clone()),
                issued_at,
                expires_at: issued_at + chrono::Duration::seconds(300),
                nonce: random_nonce()?,
                signer: keypair.node_id(),
                signature: Signature::from_bytes([0; 64]),
            };
            update
                .sign(&keypair)
                .map_err(|error| NodError::config(format!("cannot sign trust update: {error}")))?;
            send_probe_message(&mut stream, Message::TrustUpdate(update)).await?;
            recv_reply_report(&mut stream, "trust-update").await?
        }
        "revocation" => {
            let issued_at = now();
            let mut list = RevocationList {
                version: 1,
                tenant: Some(tenant.clone()),
                trust_domain: Some(domain.clone()),
                issuer: keypair.node_id(),
                issued_at,
                expires_at: issued_at + chrono::Duration::seconds(300),
                entries: Vec::new(),
                signature: Signature::from_bytes([0; 64]),
            };
            list.sign(&keypair)
                .map_err(|error| NodError::config(format!("cannot sign revocation: {error}")))?;
            send_probe_message(&mut stream, Message::KeyRevocation(list)).await?;
            recv_reply_report(&mut stream, "revocation").await?
        }
        "build-lease" => {
            let issued_at = now();
            let mut lease = BuildLease {
                schema_version: nod_domain::build::BUILD_LEASE_SCHEMA_VERSION,
                lease_id: LeaseId::parse("lease-probe")
                    .map_err(|error| NodError::config(error.to_string()))?,
                campaign_id: CampaignId::parse("campaign-probe")
                    .map_err(|error| NodError::config(error.to_string()))?,
                plan_hash: BuildPlanHash::from_hex(&"a".repeat(64))
                    .map_err(|error| NodError::config(error.to_string()))?,
                graph_digest: GraphDigest::from_hex(&"b".repeat(64))
                    .map_err(|error| NodError::config(error.to_string()))?,
                steps: vec![BuildLeaseStep {
                    step_id: StepId::parse("leaf")
                        .map_err(|error| NodError::config(error.to_string()))?,
                    attempt: 1,
                    action_digest: nod_domain::artifact::ArtifactHash::of_bytes(b"action"),
                    input_digests: Vec::new(),
                    requirements: BuildRequirements::default(),
                }],
                input_refs: Vec::new(),
                verification: VerificationMode::TrustedBuilder,
                coordinator_node_id: keypair.node_id(),
                builder_node_id: target_id,
                authority_id: AuthorityId::parse("authority-probe")
                    .map_err(|error| NodError::config(error.to_string()))?,
                authority_epoch: 1,
                authority_sequence: 1,
                fencing_token: 1,
                nonce: random_nonce()?,
                issued_at,
                expires_at: issued_at + chrono::Duration::seconds(300),
                policy_constraints: Default::default(),
                tenant: Some(tenant.clone()),
                trust_domain: Some(domain.clone()),
                graph_ref: None,
                signature: None,
            };
            lease
                .sign(&keypair)
                .map_err(|error| NodError::config(format!("cannot sign build lease: {error}")))?;
            send_probe_message(&mut stream, Message::BuildLease(Box::new(lease))).await?;
            recv_reply_report(&mut stream, "build-lease").await?
        }
        "unknown-message" => {
            let unknown = serde_json::json!({
                "protocol_version": NODE_PROTOCOL_VERSION,
                "message_id": "probe-unknown-1",
                "sent_at": now(),
                "message": { "type": "future_message", "data": {} },
            });
            let bytes = nod_domain::canonical::canonical_json(&unknown)
                .map_err(|error| NodError::config(error.to_string()))?;
            stream
                .send(&bytes)
                .await
                .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
            recv_reply_report(&mut stream, "unknown-message").await?
        }
        other => {
            let _ = transport.close().await;
            return Err(NodError::config(format!(
                "unsupported authority probe kind `{other}`"
            )));
        }
    };
    let _ = transport.close().await;
    Ok(report)
}

async fn closure_digest(args: &Args) -> Result<serde_json::Value, NodError> {
    use nod_domain::ports::store_path::StorePathNixPort;
    use nod_domain::store_path::{closure_digest, StorePathLimits};
    use nod_infrastructure::store_path::LocalStorePathNix;

    let root = args.required("--root")?.to_string();
    let temp = tempfile::tempdir().map_err(|error| NodError::internal(error.to_string()))?;
    for dir in ["leases", "roots", "temp"] {
        std::fs::create_dir_all(temp.path().join(dir))
            .map_err(|error| NodError::internal(error.to_string()))?;
    }
    let nix = LocalStorePathNix::new(
        None,
        temp.path().join("leases"),
        temp.path().join("roots"),
        temp.path().join("temp"),
    );
    let limits = StorePathLimits::default();
    let mut stream = nix
        .query_closure(&root, &limits)
        .await
        .map_err(|error| NodError::config(format!("cannot query closure: {error}")))?;
    let mut entries = Vec::new();
    loop {
        match stream.next_batch(1024).await {
            Ok(Some(batch)) => entries.extend(batch),
            Ok(None) => break,
            Err(error) => {
                let _ = stream.close().await;
                return Err(NodError::config(format!("cannot read closure: {error}")));
            }
        }
    }
    let _ = stream.close().await;
    let digest = closure_digest(&root, &entries, &limits)
        .map_err(|error| NodError::config(format!("cannot compute closure digest: {error}")))?;
    Ok(serde_json::json!({
        "ok": true,
        "root": root,
        "closure_digest": digest.to_hex(),
        "paths": entries.len(),
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = async {
        let args = Args::parse()?;
        match args.mode.as_str() {
            "coordinate" => coordinate(&args).await,
            "tls" => tls(&args).await,
            "enrollment-probe" => enrollment_probe(&args).await,
            "legacy-token" => legacy_token(&args),
            "capability-probe" => capability_probe(&args).await,
            "authority-probe" => authority_probe(&args).await,
            "closure-digest" => closure_digest(&args).await,
            other => Err(NodError::config(format!("unknown harness mode `{other}`"))),
        }
    }
    .await;
    match result {
        Ok(value) => {
            println!("{}", serde_json::to_string(&value).unwrap_or_default());
        }
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
