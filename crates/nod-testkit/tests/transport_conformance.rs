//! Transport conformance tests run identically against in-process and UDS
//! transports. I3 adds Iroh direct/relay and TLS fallback fixtures here.

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use tempfile::TempDir;

use nod_domain::ports::transport::{TransportEndpoint, TransportError};
use nod_infrastructure::transport::{InProcessNetwork, UdsTransport};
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
