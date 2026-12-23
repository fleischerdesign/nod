//! In-repo VM test harness for coordinator/gateway and TLS-fallback paths.
//! This is test infrastructure, not a product command.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nod_application::coordinator::CoordinatorControlPort;
use nod_application::execution::ExecutionRouter;
use nod_coordinator::harness::{
    allow_policy, client_config, coordinator_authority, direct_iroh_config, node_descriptor,
    start_tls_node, HarnessExecutor, TestCoordinator, TestCoordinatorSpec, TestNodeSpec,
};
use nod_coordinator::{CoordinatorNodeRegistration, CoordinatorWorker, CoordinatorWorkerConfig};
use nod_domain::capability::NodeCapabilityId;
use nod_domain::errors::NodError;
use nod_domain::host::NodePeer;
use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, TransportConfig};
use nod_domain::ports::capability_executor::{CapabilityRequest, RemoteNodePort};
use nod_domain::ports::transport::TransportPort;
use nod_domain::time::now;
use nod_domain::trust::Principal;
use nod_infrastructure::node_protocol::IrohRemoteNodePort;

struct Args {
    mode: String,
    values: BTreeMap<String, Vec<String>>,
}

impl Args {
    fn parse() -> Result<Self, NodError> {
        let mut args = std::env::args().skip(1);
        let mode = args
            .next()
            .ok_or_else(|| NodError::config("usage: nod-test-harness <coordinate|tls> [flags]"))?;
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

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = async {
        let args = Args::parse()?;
        match args.mode.as_str() {
            "coordinate" => coordinate(&args).await,
            "tls" => tls(&args).await,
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
