//! TLS gateway fallback conformance test with an in-repo loopback mTLS/HTTP2
//! test gateway. No public gateway, relay or network is used.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use http::Response;
use rustls::client::danger::HandshakeSignatureValid;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;

use nod_domain::identity::NodeKeypair;
use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
};
use nod_infrastructure::transport::{H2Stream, TlsFallbackOptions, TlsFallbackTransport};
use nod_testkit::conformance::{run_transport_conformance, TransportFixture, TransportPair};

fn rustls_provider() -> Arc<rustls::crypto::CryptoProvider> {
    #[allow(deprecated)]
    {
        Arc::new(rustls::crypto::ring::default_provider())
    }
}

struct GatewayIdentity {
    ca_cert: CertificateDer<'static>,
    server_cert: CertificateDer<'static>,
    server_key: PrivateKeyDer<'static>,
}

fn generate_gateway_identity() -> Result<GatewayIdentity, TransportError> {
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new())
        .map_err(|error| TransportError::Io(format!("CA params: {error}")))?;
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "nod-test-gateway-ca");
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|error| TransportError::Io(format!("CA key: {error}")))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|error| TransportError::Io(format!("CA certificate: {error}")))?;
    let issuer = rcgen::Issuer::new(ca_params, ca_key);

    let mut server_params = rcgen::CertificateParams::new(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ])
    .map_err(|error| TransportError::Io(format!("server params: {error}")))?;
    server_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "localhost");
    server_params
        .key_usages
        .push(rcgen::KeyUsagePurpose::DigitalSignature);
    server_params
        .extended_key_usages
        .push(rcgen::ExtendedKeyUsagePurpose::ServerAuth);
    let server_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
        .map_err(|error| TransportError::Io(format!("server key: {error}")))?;
    let server_cert = server_params
        .signed_by(&server_key, &issuer)
        .map_err(|error| TransportError::Io(format!("server certificate: {error}")))?;
    Ok(GatewayIdentity {
        ca_cert: ca_cert.der().clone(),
        server_cert: server_cert.der().clone(),
        server_key: PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
    })
}

struct AnyClientCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl std::fmt::Debug for AnyClientCertVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnyClientCertVerifier").finish()
    }
}

impl AnyClientCertVerifier {
    fn new() -> Self {
        Self {
            provider: rustls_provider(),
        }
    }
}

impl ClientCertVerifier for AnyClientCertVerifier {
    fn offer_client_auth(&self) -> bool {
        true
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        // The test gateway requires a client certificate (mTLS) and relies on
        // the node protocol handshake for the authoritative NodeId proof.
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Loopback-only mTLS/HTTP2 test gateway.
struct TlsTestGateway {
    url: String,
    ca_der: Vec<u8>,
    incoming: tokio::sync::Mutex<mpsc::Receiver<Box<dyn ConnectionPort>>>,
    closed: Arc<AtomicBool>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl TlsTestGateway {
    async fn bind() -> Result<Arc<Self>, TransportError> {
        let identity = generate_gateway_identity()?;
        let provider = rustls_provider();
        let mut server_config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| TransportError::Io(format!("TLS versions: {error}")))?
            .with_client_cert_verifier(Arc::new(AnyClientCertVerifier::new()))
            .with_single_cert(
                vec![identity.server_cert, identity.ca_cert.clone()],
                identity.server_key,
            )
            .map_err(|error| TransportError::Io(format!("TLS server config: {error}")))?;
        server_config.alpn_protocols = vec![b"h2".to_vec()];
        let acceptor = TlsAcceptor::from(Arc::new(server_config));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| TransportError::Io(format!("gateway bind: {error}")))?;
        let port = listener
            .local_addr()
            .map_err(|error| TransportError::Io(format!("gateway addr: {error}")))?
            .port();
        let url = format!("https://127.0.0.1:{port}/nod-node/1");
        let (incoming_tx, incoming_rx) = mpsc::channel::<Box<dyn ConnectionPort>>(64);
        let closed = Arc::new(AtomicBool::new(false));
        let accept_task = tokio::spawn(accept_gateway_loop(
            listener,
            acceptor,
            incoming_tx,
            closed.clone(),
        ));
        Ok(Arc::new(Self {
            url,
            ca_der: identity.ca_cert.to_vec(),
            incoming: tokio::sync::Mutex::new(incoming_rx),
            closed,
            accept_task: Mutex::new(Some(accept_task)),
        }))
    }

    fn ca_der(&self) -> Vec<u8> {
        self.ca_der.clone()
    }

    fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for TlsTestGateway {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut task) = self.accept_task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
    }
}

async fn accept_gateway_loop(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    incoming: mpsc::Sender<Box<dyn ConnectionPort>>,
    closed: Arc<AtomicBool>,
) {
    loop {
        if closed.load(Ordering::SeqCst) {
            break;
        }
        let (tcp, _) = match listener.accept().await {
            Ok(value) => value,
            Err(_) => break,
        };
        let acceptor = acceptor.clone();
        let incoming = incoming.clone();
        let closed = closed.clone();
        tokio::spawn(async move {
            let tls = match acceptor.accept(tcp).await {
                Ok(tls) => tls,
                Err(_) => return,
            };
            let mut h2_builder = h2::server::Builder::new();
            h2_builder
                .initial_window_size(256 * 1024)
                .initial_connection_window_size(2 * 1024 * 1024);
            let mut connection = match h2_builder.handshake::<_, bytes::Bytes>(tls).await {
                Ok(connection) => connection,
                Err(_) => return,
            };
            let (stream_tx, stream_rx) = mpsc::channel::<Box<dyn StreamPort>>(64);
            let connection_closed = Arc::new(AtomicBool::new(false));
            let driver = tokio::spawn({
                let closed = connection_closed.clone();
                async move {
                    while let Some(result) = connection.accept().await {
                        let (request, mut respond) = match result {
                            Ok(value) => value,
                            Err(_) => break,
                        };
                        let response = Response::builder()
                            .status(http::StatusCode::OK)
                            .body(())
                            .expect("valid response");
                        let send = match respond.send_response(response, false) {
                            Ok(send) => send,
                            Err(_) => break,
                        };
                        let recv = request.into_body();
                        let stream: Box<dyn StreamPort> = Box::new(H2Stream::new(send, recv, None));
                        if stream_tx.send(stream).await.is_err() {
                            break;
                        }
                    }
                    closed.store(true, Ordering::SeqCst);
                }
            });
            let connection_port = TlsGatewayConnection {
                incoming_streams: tokio::sync::Mutex::new(stream_rx),
                closed: connection_closed,
                driver: Mutex::new(Some(driver)),
            };
            if closed.load(Ordering::SeqCst) {
                return;
            }
            if incoming.send(Box::new(connection_port)).await.is_err() {
                // Connection queue closed; stop accepting for this client.
            }
        });
    }
}

struct TlsGatewayConnection {
    incoming_streams: tokio::sync::Mutex<mpsc::Receiver<Box<dyn StreamPort>>>,
    closed: Arc<AtomicBool>,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for TlsGatewayConnection {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut driver) = self.driver.lock() {
            if let Some(handle) = driver.take() {
                handle.abort();
            }
        }
    }
}

#[async_trait]
impl ConnectionPort for TlsGatewayConnection {
    async fn open_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        Err(TransportError::Unavailable(
            "test gateway does not open client streams".into(),
        ))
    }

    async fn accept_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let mut streams = self.incoming_streams.lock().await;
        streams.recv().await.ok_or(TransportError::Closed)
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut driver) = self.driver.lock() {
            if let Some(handle) = driver.take() {
                handle.abort();
            }
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TransportPort for TlsTestGateway {
    async fn connect(
        &self,
        _endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        Err(TransportError::Unavailable(
            "test gateway does not dial clients".into(),
        ))
    }

    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let mut incoming = self.incoming.lock().await;
        incoming.recv().await.ok_or(TransportError::Closed)
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Ok(mut task) = self.accept_task.lock() {
            if let Some(handle) = task.take() {
                handle.abort();
            }
        }
        Ok(())
    }
}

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
