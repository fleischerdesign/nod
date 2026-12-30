//! One-shot CLI graceful shutdown regression for a lazily bound Iroh client
//! endpoint. The real `nod` binary opens a lazy outbound endpoint for a remote
//! host probe and must close it before exit so iroh does not log an ungraceful
//! endpoint-drop error to stderr.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use nod::application::remote_security::RemoteSecurityService;
use nod::domain::capability::NodeDescriptor;
use nod::domain::errors::NodError;
use nod::domain::identity::{IdentityState, NodeKeypair, TrustAnchors, TrustState};
use nod::domain::node_config::{
    CapabilitiesConfig, IrohTransportConfig, NodeConfig, TransportConfig, TrustConfig,
};
use nod::domain::ports::capability_executor::{
    CapabilityExecutorPort, CapabilityProgressCallback, CapabilityRequest, CapabilityResult,
};
use nod::domain::ports::identity::IdentityStateStorePort;
use nod::domain::ports::transport::TransportPort;
use nod::infrastructure::identity_store::FileIdentityStateStore;
use nod::infrastructure::node_protocol::NodeProtocolServer;
use nod::infrastructure::state::{
    PrivateApprovalStore, PrivateAuthorityStore, PrivatePlatformPolicyStore,
};
use nod::infrastructure::transport::IrohTransport;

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
            "not configured for shutdown regression test",
        ))
    }

    fn descriptor(&self) -> NodeDescriptor {
        self.descriptor.clone()
    }
}

fn server_config(trusted: &NodeKeypair) -> NodeConfig {
    NodeConfig {
        trust: TrustConfig {
            tenant: Some("acme".into()),
            trust_domain: Some("default".into()),
            trust_anchors: vec![trusted.node_id().to_hex()],
            ..Default::default()
        },
        capabilities: CapabilitiesConfig {
            enabled: Vec::new(),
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

async fn start_rejecting_server() -> (
    Arc<IrohTransport>,
    NodeProtocolServer,
    String,
    tempfile::TempDir,
) {
    let server_key = Arc::new(NodeKeypair::from_secret_bytes([201; 32]));
    let untrusted = NodeKeypair::from_secret_bytes([202; 32]);
    let config = server_config(&untrusted);
    let transport = IrohTransport::bind(&config.transport.iroh, &server_key)
        .await
        .unwrap();
    let ticket = transport.ticket().unwrap().encode().unwrap();
    let state = tempfile::tempdir().unwrap();
    let identity_store = Arc::new(FileIdentityStateStore::for_state(state.path()));
    identity_store
        .save(&IdentityState {
            trust: TrustState::new(
                Some("acme".into()),
                Some("default".into()),
                &TrustAnchors::new([untrusted.node_id()]),
            ),
            ..Default::default()
        })
        .unwrap();
    let remote = Arc::new(
        RemoteSecurityService::new(
            identity_store,
            Arc::new(PrivateAuthorityStore::new(state.path())),
            Arc::new(PrivateApprovalStore::new(state.path())),
            Arc::new(PrivatePlatformPolicyStore::new(state.path())),
            None,
            &config,
        )
        .unwrap(),
    );
    let security =
        RemoteSecurityService::protocol_context(remote, Arc::new(RwLock::new(None)), None, None);
    let descriptor = NodeDescriptor {
        node_id: server_key.node_id().to_hex(),
        capabilities: Vec::new(),
        ..Default::default()
    };
    let executor = Arc::new(NoopExecutor {
        descriptor: descriptor.clone(),
    });
    let server = NodeProtocolServer::start(
        transport.clone(),
        config,
        server_key,
        descriptor,
        executor,
        security,
        None,
    )
    .await
    .unwrap();
    (transport, server, ticket, state)
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).unwrap();
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(path, permissions).unwrap();
}

fn init_git_repo(dir: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "nod-test@example.invalid"],
        vec!["config", "user.name", "nod test"],
        vec!["commit", "-q", "--allow-empty", "-m", "init"],
    ] {
        let status = StdCommand::new("git")
            .args(&args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
}

#[tokio::test]
async fn sync_status_closes_lazy_client_endpoint_without_iroh_drop_warning() {
    let dir = tempfile::tempdir().unwrap();
    let flake = dir.path().join("flake");
    std::fs::create_dir_all(&flake).unwrap();
    init_git_repo(&flake);

    let (server_transport, server, ticket, _server_state) = start_rejecting_server().await;

    let bin = dir.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fleet = serde_json::json!({
        "remote-host": {
            "peerEndpoint": ticket,
            "roles": ["server"],
            "tags": [],
            "expectedCapabilities": ["exec.probe"],
            "closureAttr": "#nixosConfigurations.remote-host.config.system.build.toplevel",
            "nod": null
        }
    })
    .to_string();
    let fake_nix = bin.join("nix");
    write_executable(
        &fake_nix,
        &format!(
            "#!/bin/sh\ncase \"$*\" in\n  *'#nodTargets'*) echo '{{}}' ;;\n  *'#nixosConfigurations'*) printf '%s' '{}' ;;\n  *) echo '{{}}' ;;\nesac\n",
            fleet.replace('\'', "'\\''")
        ),
    );
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let state = dir.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let node_config = dir.path().join("node.toml");
    std::fs::write(
        &node_config,
        format!(
            "[state]\nroot = \"{}\"\n\n[trust]\ntenant = \"acme\"\ntrust_domain = \"default\"\n\n[transport.iroh]\nenabled = true\nrelay_mode = \"direct_only\"\nbind_addr = \"127.0.0.1\"\nipv4 = true\nipv6 = false\nport = 0\n",
            state.display()
        ),
    )
    .unwrap();

    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_nod"))
        .args([
            "--json",
            "sync",
            "--flake",
            flake.to_str().unwrap(),
            "--node-config",
            node_config.to_str().unwrap(),
            "status",
            "--all",
            "--drift",
            "--offline",
        ])
        .current_dir(dir.path())
        .env("PATH", &path)
        .env("NOD_STATE_DIR", &state)
        .env_remove("NOD_POLICY")
        .env_remove("NOD_AGENT_TOKEN")
        .env_remove("RUST_LOG")
        .output()
        .await
        .unwrap();

    server.shutdown().await;
    let _ = server_transport.close().await;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    let envelope: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("invalid JSON stdout: {error}\n{stdout}\n{stderr}"));
    assert_eq!(envelope["ok"], true, "envelope: {envelope}");
    assert_eq!(envelope["operation"], "sync_status");
    assert_eq!(envelope["data"]["hosts"][0]["host"], "remote-host");
    assert_eq!(envelope["data"]["hosts"][0]["unreachable"], true);
    assert!(
        !stderr.contains("Endpoint dropped without calling"),
        "lazy client endpoint was dropped ungracefully:\n{stderr}"
    );
    assert!(
        !stderr.contains("Aborting ungracefully"),
        "lazy client endpoint was dropped ungracefully:\n{stderr}"
    );
}
