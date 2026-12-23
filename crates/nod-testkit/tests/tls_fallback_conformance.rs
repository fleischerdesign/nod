//! TLS gateway fallback conformance test with an in-repo loopback mTLS/HTTP2
//! test gateway. No public gateway, relay or network is used.

use std::time::Duration;

use async_trait::async_trait;
use nod_domain::identity::NodeKeypair;
use nod_domain::ports::transport::{TransportEndpoint, TransportError};
use nod_infrastructure::transport::{TlsFallbackOptions, TlsFallbackTransport};
use nod_testkit::conformance::{run_transport_conformance, TransportFixture, TransportPair};
use nod_testkit::tls_gateway::TlsTestGateway;

struct TlsFallbackFixture {
    seed: u8,
}

#[async_trait]
impl TransportFixture for TlsFallbackFixture {
    async fn pair(&self) -> Result<TransportPair, TransportError> {
        let gateway = TlsTestGateway::bind().await?;
        let keypair = NodeKeypair::from_secret_bytes([self.seed; 32]);
        let client = TlsFallbackTransport::new(
            TlsFallbackOptions {
                endpoint: gateway.url().to_string(),
                server_name: "localhost".to_string(),
                trust_roots_der: vec![gateway.ca_der()],
                timeout: Duration::from_secs(5),
            },
            &keypair,
        )?;
        Ok(TransportPair {
            client,
            server: gateway.clone(),
            endpoint: TransportEndpoint::new(gateway.url().to_string()),
        })
    }
}

#[tokio::test]
async fn tls_fallback_transport_passes_conformance_suite() {
    let fixture = TlsFallbackFixture { seed: 71 };
    run_transport_conformance(&fixture)
        .await
        .expect("TLS fallback transport conformance");
}
