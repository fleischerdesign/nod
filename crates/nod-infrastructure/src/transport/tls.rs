//! Optional TLS gateway fallback transport implementing the transport ports.
//!
//! The fallback is an outbound-only mTLS transport over HTTPS/HTTP/2 (port
//! 443 by default). HTTP/2 was chosen over WebSocket because it natively
//! multiplexes independent bidirectional streams over one TLS connection and
//! matches the transport's one-connection-many-streams model. Each HTTP/2
//! stream carries the same length-prefixed frames as the Iroh and UDS
//! adapters; the node protocol handshake, identity proof, authorization and
//! conformance semantics are identical.
//!
//! The adapter is off by default and never listens on a TCP socket. Strict
//! Iroh-only deployments simply leave `[transport.tls_fallback]` disabled;
//! such deployments cannot traverse networks that block UDP/QUIC.

use std::collections::HashMap;
use std::future::poll_fn;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::{Request, StatusCode};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::RootCertStore;
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use url::Url;

use nod_domain::identity::NodeKeypair;
use nod_domain::node_config::TlsFallbackConfig;
use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
    DEFAULT_STREAM_BUFFER, MAX_TRANSPORT_FRAME_BYTES,
};

/// Default TLS fallback connect/operation timeout.
pub const DEFAULT_TLS_TIMEOUT_SECS: u64 = 10;
/// Default maximum concurrent HTTP/2 streams per connection.
pub const DEFAULT_TLS_MAX_STREAMS: usize = 128;

/// Options for constructing the outbound TLS fallback adapter.
#[derive(Debug, Clone)]
pub struct TlsFallbackOptions {
    /// HTTPS gateway endpoint URL (for example `https://gateway.example.org/nod`).
    pub endpoint: String,
    /// Expected TLS server name/SNI. Defaults to the URL host.
    pub server_name: String,
    /// DER-encoded root certificates trusted for the gateway. When empty,
    /// the Mozilla root set compiled into `webpki-roots` is used.
    pub trust_roots_der: Vec<Vec<u8>>,
    /// Connect/operation timeout.
    pub timeout: Duration,
}

/// Snapshot of the TLS fallback adapter state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFallbackStatus {
    /// Whether the client adapter is usable.
    pub ready: bool,
    /// Configured gateway URL.
    pub endpoint: String,
    /// Configured server name.
    pub server_name: String,
}

/// Outbound mTLS/HTTP/2 fallback transport.
pub struct TlsFallbackTransport {
    endpoint: String,
    request_uri: String,
    server_name: String,
    connector: TlsConnector,
    timeout: Duration,
    closed: Arc<AtomicBool>,
    connections: Mutex<HashMap<String, Weak<TlsConnectionInner>>>,
    active: Mutex<Vec<Weak<TlsConnectionInner>>>,
}

impl TlsFallbackTransport {
    /// Builds the fallback client from node configuration and the node keypair.
    ///
    /// The node Ed25519 keypair is used to mint a self-signed client
    /// certificate for the mTLS handshake; the node protocol handshake still
    /// performs the authoritative NodeId possession proof. `trust_anchor`
    /// must name a CA certificate file when present.
    pub fn from_node_config(
        config: &TlsFallbackConfig,
        keypair: &NodeKeypair,
    ) -> Result<Arc<Self>, TransportError> {
        config
            .validate()
            .map_err(|error| TransportError::Rejected(error.to_string()))?;
        if !config.enabled {
            return Err(TransportError::Unavailable(
                "transport.tls_fallback is not enabled".into(),
            ));
        }
        let endpoint = config.endpoint.clone().ok_or_else(|| {
            TransportError::Rejected("transport.tls_fallback.endpoint is required".into())
        })?;
        let url = parse_https_url(&endpoint)?;
        let server_name = config
            .server_name
            .clone()
            .or_else(|| url.host_str().map(ToOwned::to_owned))
            .ok_or_else(|| TransportError::Rejected("TLS endpoint has no host".into()))?;
        let trust_roots_der = match &config.trust_anchor {
            Some(anchor) => load_certificate_file(Path::new(anchor))?,
            None => Vec::new(),
        };
        let timeout = Duration::from_secs(
            config
                .timeout_secs
                .unwrap_or(DEFAULT_TLS_TIMEOUT_SECS)
                .max(1),
        );
        Self::new(
            TlsFallbackOptions {
                endpoint,
                server_name,
                trust_roots_der,
                timeout,
            },
            keypair,
        )
    }

    /// Builds the fallback client from explicit options.
    pub fn new(
        options: TlsFallbackOptions,
        keypair: &NodeKeypair,
    ) -> Result<Arc<Self>, TransportError> {
        let url = parse_https_url(&options.endpoint)?;
        let (client_certs, client_key) = client_certificate_from_keypair(keypair)?;
        let mut roots = RootCertStore::empty();
        if options.trust_roots_der.is_empty() {
            roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        } else {
            for der in &options.trust_roots_der {
                roots
                    .add(CertificateDer::from(der.clone()))
                    .map_err(|error| {
                        TransportError::Rejected(format!("invalid TLS trust root: {error}"))
                    })?;
            }
        }
        let provider = Arc::new(rustls_provider());
        let mut client_config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|error| TransportError::Rejected(format!("TLS versions: {error}")))?
            .with_root_certificates(roots)
            .with_client_auth_cert(client_certs, client_key)
            .map_err(|error| TransportError::Rejected(format!("TLS client config: {error}")))?;
        client_config.alpn_protocols = vec![b"h2".to_vec()];
        let connector = TlsConnector::from(Arc::new(client_config));
        Ok(Arc::new(Self {
            endpoint: options.endpoint,
            request_uri: url.to_string(),
            server_name: options.server_name,
            connector,
            timeout: options.timeout,
            closed: Arc::new(AtomicBool::new(false)),
            connections: Mutex::new(HashMap::new()),
            active: Mutex::new(Vec::new()),
        }))
    }

    /// Configured gateway URL.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Current runtime status.
    pub fn status(&self) -> TlsFallbackStatus {
        TlsFallbackStatus {
            ready: !self.closed.load(Ordering::SeqCst),
            endpoint: self.endpoint.clone(),
            server_name: self.server_name.clone(),
        }
    }

    async fn connect_url(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let (url, uri) = if endpoint.address.starts_with("https://") {
            let parsed = parse_https_url(&endpoint.address)?;
            (parsed.clone(), parsed.to_string())
        } else {
            (parse_https_url(&self.endpoint)?, self.request_uri.clone())
        };
        let key = url.to_string();
        if let Some(existing) = self.live_connection(&key) {
            return Ok(Box::new(TlsFallbackConnection { inner: existing }));
        }
        let host = url
            .host_str()
            .ok_or_else(|| TransportError::Rejected("TLS endpoint has no host".into()))?
            .to_string();
        let port = url.port().unwrap_or(443);
        let server_name = ServerName::try_from(self.server_name.clone())
            .map_err(|error| TransportError::Rejected(format!("invalid server name: {error}")))?;

        let tcp = tokio::time::timeout(self.timeout, TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|error| TransportError::Unavailable(format!("TLS TCP connect: {error}")))?;
        let tls = tokio::time::timeout(self.timeout, self.connector.connect(server_name, tcp))
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(|error| TransportError::Unavailable(format!("mTLS handshake: {error}")))?;

        let mut builder = h2::client::Builder::new();
        builder
            .max_concurrent_streams(DEFAULT_TLS_MAX_STREAMS as u32)
            .initial_window_size(256 * 1024)
            .initial_connection_window_size(2 * 1024 * 1024);
        let (send_request, connection) =
            tokio::time::timeout(self.timeout, builder.handshake::<_, Bytes>(tls))
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|error| {
                    TransportError::Unavailable(format!("HTTP/2 handshake: {error}"))
                })?;
        let driver = tokio::spawn(async move {
            let _ = connection.await;
        });
        let inner = Arc::new(TlsConnectionInner {
            uri,
            send_request: tokio::sync::Mutex::new(Some(send_request)),
            timeout: self.timeout,
            stream_slots: Arc::new(Semaphore::new(DEFAULT_TLS_MAX_STREAMS)),
            closed: AtomicBool::new(false),
            driver: Mutex::new(Some(driver)),
        });
        if let Some(existing) = self.live_connection(&key) {
            inner.close_sync();
            return Ok(Box::new(TlsFallbackConnection { inner: existing }));
        }
        if let Ok(mut cache) = self.connections.lock() {
            cache.insert(key, Arc::downgrade(&inner));
        }
        if let Ok(mut active) = self.active.lock() {
            active.retain(|weak| weak.upgrade().is_some());
            active.push(Arc::downgrade(&inner));
        }
        Ok(Box::new(TlsFallbackConnection { inner }))
    }

    fn live_connection(&self, key: &str) -> Option<Arc<TlsConnectionInner>> {
        let mut cache = self.connections.lock().ok()?;
        let inner = cache.get(key)?.upgrade()?;
        if inner.is_closed() {
            cache.remove(key);
            return None;
        }
        Some(inner)
    }
}

#[async_trait]
impl TransportPort for TlsFallbackTransport {
    async fn connect(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        self.connect_url(endpoint).await
    }

    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError> {
        Err(TransportError::Unavailable(
            "TLS fallback is outbound-only and opens no listener".into(),
        ))
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let active: Vec<Arc<TlsConnectionInner>> = self
            .active
            .lock()
            .map(|mut list| list.drain(..).filter_map(|weak| weak.upgrade()).collect())
            .unwrap_or_default();
        for inner in active {
            inner.close_sync();
        }
        if let Ok(mut cache) = self.connections.lock() {
            cache.clear();
        }
        Ok(())
    }
}

struct TlsConnectionInner {
    uri: String,
    send_request: tokio::sync::Mutex<Option<h2::client::SendRequest<Bytes>>>,
    timeout: Duration,
    stream_slots: Arc<Semaphore>,
    closed: AtomicBool,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl TlsConnectionInner {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn close_sync(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        if let Ok(mut driver) = self.driver.lock() {
            if let Some(handle) = driver.take() {
                handle.abort();
            }
        }
        if let Ok(mut send_request) = self.send_request.try_lock() {
            send_request.take();
        }
    }
}

impl Drop for TlsConnectionInner {
    fn drop(&mut self) {
        self.close_sync();
    }
}

struct TlsFallbackConnection {
    inner: Arc<TlsConnectionInner>,
}

#[async_trait]
impl ConnectionPort for TlsFallbackConnection {
    async fn open_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.inner.is_closed() {
            return Err(TransportError::Closed);
        }
        let permit = self
            .inner
            .stream_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                TransportError::Rejected(format!(
                    "stream limit reached (max {DEFAULT_TLS_MAX_STREAMS})"
                ))
            })?;
        let request = Request::builder()
            .method("POST")
            .uri(&self.inner.uri)
            .header("content-type", "application/octet-stream")
            .body(())
            .map_err(|error| TransportError::Rejected(format!("HTTP/2 request: {error}")))?;
        let mut guard = self.inner.send_request.lock().await;
        let sender = guard.as_mut().ok_or(TransportError::Closed)?;
        poll_fn(|cx| sender.poll_ready(cx))
            .await
            .map_err(map_h2_error)?;
        let (response_future, send_stream) =
            sender.send_request(request, false).map_err(map_h2_error)?;
        drop(guard);
        let response = tokio::time::timeout(self.inner.timeout, response_future)
            .await
            .map_err(|_| TransportError::Timeout)?
            .map_err(map_h2_error)?;
        if response.status() != StatusCode::OK {
            return Err(TransportError::Rejected(format!(
                "TLS gateway rejected stream with HTTP {}",
                response.status()
            )));
        }
        let recv_stream = response.into_body();
        Ok(Box::new(
            H2Stream::new(send_stream, recv_stream, Some(permit))
                .hold_connection(self.inner.clone()),
        ))
    }

    async fn accept_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        Err(TransportError::Unavailable(
            "TLS fallback client does not accept streams".into(),
        ))
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.inner.close_sync();
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn active_streams(&self) -> usize {
        DEFAULT_TLS_MAX_STREAMS.saturating_sub(self.inner.stream_slots.available_permits())
    }
}

/// One framed bidirectional stream over an HTTP/2 stream pair.
///
/// Public so the local in-repo TLS test gateway can reuse the identical
/// framing implementation without a second protocol stack.
pub struct H2Stream {
    outbound: Option<mpsc::Sender<StreamCommand>>,
    incoming: mpsc::Receiver<Result<Vec<u8>, TransportError>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    permit: Option<OwnedSemaphorePermit>,
    connection: Option<Arc<TlsConnectionInner>>,
    closed: bool,
}

enum StreamCommand {
    Frame(Vec<u8>),
    Close(oneshot::Sender<()>),
}

impl H2Stream {
    /// Starts a framed stream over an HTTP/2 send/receive pair.
    pub fn new(
        send: h2::SendStream<Bytes>,
        recv: h2::RecvStream,
        permit: Option<OwnedSemaphorePermit>,
    ) -> Self {
        let (outbound_tx, outbound_rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
        let (incoming_tx, incoming_rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
        let writer = tokio::spawn(h2_writer(send, outbound_rx));
        let reader = tokio::spawn(h2_reader(recv, incoming_tx));
        Self {
            outbound: Some(outbound_tx),
            incoming: incoming_rx,
            writer: Some(writer),
            reader: Some(reader),
            permit,
            connection: None,
            closed: false,
        }
    }

    fn hold_connection(mut self, connection: Arc<TlsConnectionInner>) -> Self {
        self.connection = Some(connection);
        self
    }
}

impl Drop for H2Stream {
    fn drop(&mut self) {
        if let Some(handle) = self.writer.take() {
            handle.abort();
        }
        if let Some(handle) = self.reader.take() {
            handle.abort();
        }
        self.permit.take();
    }
}

#[async_trait]
impl StreamPort for H2Stream {
    async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        if frame.len() > MAX_TRANSPORT_FRAME_BYTES {
            return Err(TransportError::FrameTooLarge {
                limit: MAX_TRANSPORT_FRAME_BYTES,
            });
        }
        let Some(sender) = &self.outbound else {
            return Err(TransportError::Closed);
        };
        sender
            .send(StreamCommand::Frame(frame.to_vec()))
            .await
            .map_err(|_| TransportError::Closed)
    }

    async fn recv(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        if self.closed {
            return Ok(None);
        }
        match self.incoming.recv().await {
            Some(Ok(frame)) => Ok(Some(frame)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if let Some(sender) = self.outbound.take() {
            let (ack_tx, ack_rx) = oneshot::channel();
            if sender.send(StreamCommand::Close(ack_tx)).await.is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(2), ack_rx).await;
            }
        }
        if let Some(handle) = self.reader.take() {
            handle.abort();
        }
        if let Some(handle) = self.writer.take() {
            handle.abort();
        }
        self.permit.take();
        Ok(())
    }
}

async fn h2_writer(mut send: h2::SendStream<Bytes>, mut receiver: mpsc::Receiver<StreamCommand>) {
    while let Some(command) = receiver.recv().await {
        match command {
            StreamCommand::Frame(payload) => {
                let mut frame = Vec::with_capacity(4 + payload.len());
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(&payload);
                if h2_write_all(&mut send, &frame, false).await.is_err() {
                    break;
                }
            }
            StreamCommand::Close(ack) => {
                let _ = send.send_data(Bytes::new(), true);
                let _ = ack.send(());
                return;
            }
        }
    }
    let _ = send.send_data(Bytes::new(), true);
}

async fn h2_write_all(
    send: &mut h2::SendStream<Bytes>,
    mut data: &[u8],
    end_stream: bool,
) -> Result<(), TransportError> {
    while !data.is_empty() {
        if send.capacity() == 0 {
            send.reserve_capacity(data.len());
            match poll_fn(|cx| send.poll_capacity(cx)).await {
                Some(Ok(capacity)) if capacity > 0 => {}
                Some(Ok(_)) => continue,
                Some(Err(error)) => return Err(map_h2_error(error)),
                None => return Err(TransportError::Closed),
            }
        }
        let available = send.capacity().min(data.len());
        if available == 0 {
            continue;
        }
        let last = available == data.len() && end_stream;
        send.send_data(Bytes::copy_from_slice(&data[..available]), last)
            .map_err(map_h2_error)?;
        data = &data[available..];
    }
    if data.is_empty() && end_stream {
        send.send_data(Bytes::new(), true).map_err(map_h2_error)?;
    }
    Ok(())
}

async fn h2_reader(
    mut recv: h2::RecvStream,
    sender: mpsc::Sender<Result<Vec<u8>, TransportError>>,
) {
    let mut buffer: Vec<u8> = Vec::new();
    loop {
        match recv.data().await {
            Some(Ok(chunk)) => {
                let chunk_len = chunk.len();
                buffer.extend_from_slice(&chunk);
                loop {
                    if buffer.len() < 4 {
                        break;
                    }
                    let len =
                        u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
                    if len > MAX_TRANSPORT_FRAME_BYTES {
                        let _ = sender
                            .send(Err(TransportError::FrameTooLarge {
                                limit: MAX_TRANSPORT_FRAME_BYTES,
                            }))
                            .await;
                        let _ = recv.flow_control().release_capacity(chunk_len);
                        return;
                    }
                    if buffer.len() < 4 + len {
                        break;
                    }
                    let payload = buffer[4..4 + len].to_vec();
                    buffer.drain(..4 + len);
                    if sender.send(Ok(payload)).await.is_err() {
                        return;
                    }
                }
                if recv.flow_control().release_capacity(chunk_len).is_err() {
                    break;
                }
            }
            Some(Err(_)) => {
                // A connection reset/close ends the stream; the peer observes
                // EOF, matching the other transport adapters.
                break;
            }
            None => {
                if !buffer.is_empty() {
                    let _ = sender
                        .send(Err(TransportError::Io("truncated frame".into())))
                        .await;
                }
                break;
            }
        }
    }
}

fn rustls_provider() -> rustls::crypto::CryptoProvider {
    #[allow(deprecated)]
    {
        rustls::crypto::ring::default_provider()
    }
}

fn map_h2_error(error: h2::Error) -> TransportError {
    if error.is_io() || error.reason().is_some() {
        TransportError::Io(error.to_string())
    } else {
        TransportError::Closed
    }
}

fn parse_https_url(raw: &str) -> Result<Url, TransportError> {
    let url = Url::parse(raw).map_err(|error| {
        TransportError::Rejected(format!("invalid TLS endpoint `{raw}`: {error}"))
    })?;
    if url.scheme() != "https" {
        return Err(TransportError::Rejected(
            "TLS fallback endpoint must use https://".into(),
        ));
    }
    if url.host_str().is_none() {
        return Err(TransportError::Rejected(
            "TLS fallback endpoint has no host".into(),
        ));
    }
    Ok(url)
}

pub fn load_certificate_file(path: &Path) -> Result<Vec<Vec<u8>>, TransportError> {
    let raw = std::fs::read(path).map_err(|error| {
        TransportError::Rejected(format!(
            "cannot read TLS trust anchor {}: {error}",
            path.display()
        ))
    })?;
    if let Ok(pems) = pem::parse_many(&raw) {
        let certs: Vec<Vec<u8>> = pems
            .into_iter()
            .filter(|pem| pem.tag() == "CERTIFICATE")
            .map(|pem| pem.into_contents())
            .collect();
        if !certs.is_empty() {
            return Ok(certs);
        }
    }
    // Also accept a raw DER certificate file.
    if !raw.is_empty() && raw[0] == 0x30 {
        return Ok(vec![raw]);
    }
    Err(TransportError::Rejected(format!(
        "TLS trust anchor {} contains no certificates",
        path.display()
    )))
}

fn client_certificate_from_keypair(
    keypair: &NodeKeypair,
) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>), TransportError> {
    // Ed25519 PKCS#8 v2 PrivateKeyInfo prefix for a 32-byte seed.
    const ED25519_PKCS8_PREFIX: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let mut secret = keypair.secret_bytes_for_store();
    let mut pkcs8 = Vec::with_capacity(48);
    pkcs8.extend_from_slice(&ED25519_PKCS8_PREFIX);
    pkcs8.extend_from_slice(&secret);
    secret.fill(0);
    let key_der = PrivatePkcs8KeyDer::from(pkcs8.clone());
    let signing_key = rcgen::KeyPair::from_pkcs8_der_and_sign_algo(&key_der, &rcgen::PKCS_ED25519)
        .map_err(|error| TransportError::Rejected(format!("client TLS key: {error}")))?;
    let mut params = rcgen::CertificateParams::new(Vec::<String>::new())
        .map_err(|error| TransportError::Rejected(format!("client TLS certificate: {error}")))?;
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, keypair.node_id().to_hex());
    params
        .key_usages
        .push(rcgen::KeyUsagePurpose::DigitalSignature);
    params
        .extended_key_usages
        .push(rcgen::ExtendedKeyUsagePurpose::ClientAuth);
    let cert = params
        .self_signed(&signing_key)
        .map_err(|error| TransportError::Rejected(format!("client TLS certificate: {error}")))?;
    Ok((
        vec![cert.der().clone()],
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der())),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_endpoint_validation_is_strict() {
        assert!(parse_https_url("http://gateway.example.org").is_err());
        assert!(parse_https_url("https://gateway.example.org/nod").is_ok());
    }

    #[test]
    fn node_keypair_generates_client_certificate() {
        let keypair = NodeKeypair::from_secret_bytes([5; 32]);
        let (certs, key) = client_certificate_from_keypair(&keypair).unwrap();
        assert_eq!(certs.len(), 1);
        assert!(!key.secret_der().is_empty());
    }

    #[test]
    fn tls_fallback_is_disabled_by_default_and_requires_trust_anchor_file_when_enabled() {
        let keypair = NodeKeypair::from_secret_bytes([6; 32]);
        let disabled = TlsFallbackConfig::default();
        assert!(matches!(
            TlsFallbackTransport::from_node_config(&disabled, &keypair),
            Err(TransportError::Unavailable(_))
        ));

        let dir = tempfile::tempdir().unwrap();
        let ca = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
        let ca_path = dir.path().join("ca.pem");
        std::fs::write(&ca_path, ca.cert.pem()).unwrap();
        let enabled = TlsFallbackConfig {
            enabled: true,
            endpoint: Some("https://127.0.0.1:443/nod-node/1".into()),
            server_name: Some("localhost".into()),
            trust_anchor: Some(ca_path.to_string_lossy().to_string()),
            timeout_secs: Some(5),
        };
        let transport = TlsFallbackTransport::from_node_config(&enabled, &keypair).unwrap();
        let status = transport.status();
        assert!(status.ready);
        assert_eq!(status.endpoint, "https://127.0.0.1:443/nod-node/1");
        assert_eq!(status.server_name, "localhost");

        let missing = TlsFallbackConfig {
            trust_anchor: Some(dir.path().join("missing.pem").to_string_lossy().to_string()),
            ..enabled
        };
        assert!(TlsFallbackTransport::from_node_config(&missing, &keypair).is_err());
    }
}
