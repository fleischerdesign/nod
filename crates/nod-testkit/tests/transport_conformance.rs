//! Transport conformance tests run identically against in-process, UDS,
//! Iroh direct/relay and TLS fallback transports.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use iroh::{EndpointAddr, RelayUrl, TransportAddr};
use iroh_relay::server::{
    CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig, TlsConfig,
};
use tempfile::TempDir;

use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig};
use nod_domain::ports::transport::{TransportEndpoint, TransportError};
use nod_infrastructure::transport::{
    endpoint_id_from_node_keypair, InProcessNetwork, IrohBindOptions, IrohEndpointTicket,
    IrohTransport, UdsTransport,
};
use nod_testkit::conformance::{run_transport_conformance, TransportFixture, TransportPair};

struct MemoryFixture;

#[async_trait]
impl TransportFixture for MemoryFixture {
    async fn pair(&self) -> Result<TransportPair, TransportError> {
        let network = InProcessNetwork::new();
        let server = network.endpoint("server");
        let client = network.endpoint("client");
        Ok(TransportPair {
            client,
            server,
            endpoint: TransportEndpoint::new("server"),
        })
    }
}

#[derive(Default)]
struct UdsFixture {
    dirs: Mutex<Vec<TempDir>>,
}

#[async_trait]
impl TransportFixture for UdsFixture {
    async fn pair(&self) -> Result<TransportPair, TransportError> {
        let dir = tempfile::tempdir().map_err(|error| TransportError::Io(error.to_string()))?;
        let path: PathBuf = dir.path().join("nod-transport.sock");
        let server = UdsTransport::bind(&path).await?;
        let client = UdsTransport::new_client();
        self.dirs.lock().unwrap().push(dir);
        Ok(TransportPair {
            client,
            server,
            endpoint: TransportEndpoint::new(path.to_string_lossy().to_string()),
        })
    }
}

struct IrohDirectFixture {
    seed: u8,
}

impl IrohDirectFixture {
    fn new(seed: u8) -> Self {
        Self { seed }
    }

    fn config() -> IrohTransportConfig {
        IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".to_string()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        }
    }
}

#[async_trait]
impl TransportFixture for IrohDirectFixture {
    async fn pair(&self) -> Result<TransportPair, TransportError> {
        let server_key = NodeKeypair::from_secret_bytes([self.seed; 32]);
        let client_key = NodeKeypair::from_secret_bytes([self.seed.wrapping_add(1); 32]);
        let options = IrohBindOptions {
            connect_timeout: Some(Duration::from_secs(1)),
            ..Default::default()
        };
        let server =
            IrohTransport::bind_with_options(&Self::config(), &server_key, options.clone()).await?;
        let client =
            IrohTransport::bind_with_options(&Self::config(), &client_key, options).await?;
        let endpoint = server.transport_endpoint()?;
        Ok(TransportPair {
            client,
            server,
            endpoint,
        })
    }
}

#[tokio::test]
async fn in_process_transport_passes_conformance_suite() {
    run_transport_conformance(&MemoryFixture)
        .await
        .expect("in-process transport conformance");
}

#[tokio::test]
async fn uds_transport_passes_conformance_suite() {
    let fixture = UdsFixture::default();
    run_transport_conformance(&fixture)
        .await
        .expect("UDS transport conformance");
}

#[tokio::test]
async fn iroh_direct_loopback_transport_passes_conformance_suite() {
    let fixture = IrohDirectFixture::new(31);
    run_transport_conformance(&fixture)
        .await
        .expect("Iroh direct loopback transport conformance");
}

struct LocalRelay {
    server: Option<RelayServer>,
    url: RelayUrl,
    cert_der: Vec<u8>,
}

impl LocalRelay {
    async fn spawn() -> Result<Self, TransportError> {
        let (certs, server_config) =
            iroh_relay::server::testing::self_signed_tls_certs_and_config();
        let cert_der = certs
            .first()
            .ok_or_else(|| TransportError::Io("local relay certificate missing".into()))?
            .to_vec();
        let tls = TlsConfig::new(
            (std::net::Ipv4Addr::LOCALHOST, 0),
            CertConfig::Manual { server_config },
        );
        let mut relay = RelayServerConfig::new((std::net::Ipv4Addr::LOCALHOST, 0));
        relay.tls = Some(tls);
        relay.key_cache_capacity = Some(1024);
        let mut config = ServerConfig::default();
        config.relay = Some(relay);
        config.quic = None;
        let server = RelayServer::spawn(config)
            .await
            .map_err(|error| TransportError::Unavailable(format!("local relay: {error}")))?;
        let url = server
            .https_url()
            .ok_or_else(|| TransportError::Unavailable("local relay has no https url".into()))?;
        Ok(Self {
            server: Some(server),
            url,
            cert_der,
        })
    }

    async fn shutdown(&mut self) {
        if let Some(server) = self.server.take() {
            let _ = server.shutdown().await;
        }
    }
}

impl Drop for LocalRelay {
    fn drop(&mut self) {
        // Server shutdown is async; dropping the server aborts its supervisor.
        let _ = &self.server;
    }
}

struct IrohRelayFixture {
    relay: LocalRelay,
    seed: u8,
}

impl IrohRelayFixture {
    async fn new(seed: u8) -> Result<Self, TransportError> {
        Ok(Self {
            relay: LocalRelay::spawn().await?,
            seed,
        })
    }

    fn config(&self) -> IrohTransportConfig {
        IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::Configured,
            relay_urls: vec![self.relay.url.to_string()],
            bind_addr: Some("127.0.0.1".to_string()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        }
    }
}

#[async_trait]
impl TransportFixture for IrohRelayFixture {
    async fn pair(&self) -> Result<TransportPair, TransportError> {
        let server_key = NodeKeypair::from_secret_bytes([self.seed; 32]);
        let client_key = NodeKeypair::from_secret_bytes([self.seed.wrapping_add(1); 32]);
        let options = IrohBindOptions {
            extra_tls_roots: vec![self.relay.cert_der.clone()],
            relay_only: true,
            connect_timeout: Some(Duration::from_secs(1)),
            additional_alpns: Vec::new(),
            ..Default::default()
        };
        let server =
            IrohTransport::bind_with_options(&self.config(), &server_key, options.clone()).await?;
        let client = IrohTransport::bind_with_options(&self.config(), &client_key, options).await?;
        server.wait_online(Duration::from_secs(5)).await?;
        client.wait_online(Duration::from_secs(5)).await?;
        let server_id = endpoint_id_from_node_keypair(&server_key)?;
        let address =
            EndpointAddr::from_parts(server_id, [TransportAddr::Relay(self.relay.url.clone())]);
        let endpoint = TransportEndpoint::new(IrohEndpointTicket::new(address).encode()?);
        Ok(TransportPair {
            client,
            server,
            endpoint,
        })
    }
}

#[tokio::test]
async fn iroh_local_relay_transport_passes_conformance_suite() {
    let mut fixture = IrohRelayFixture::new(61)
        .await
        .expect("spawn local relay fixture");
    run_transport_conformance(&fixture)
        .await
        .expect("Iroh local relay transport conformance");
    fixture.relay.shutdown().await;
}
