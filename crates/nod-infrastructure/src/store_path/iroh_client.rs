//! Outbound Iroh-native `store-path-v1` client over the existing `nod-node/1`
//! node protocol (no new ALPN/listener).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;

use nod_domain::errors::NodError;
use nod_domain::identity::{NodeKeypair, TrustAnchors};
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::identity::IdentityStateStorePort;
use nod_domain::ports::store_path::{
    StorePathChunkStream, StorePathManifestStream, StorePathSourcePort,
};
use nod_domain::ports::transport::{StreamPort, TransportEndpoint, TransportPort};
use nod_domain::store_path::{
    path_hash_key, StoreClosurePage, StoreClosurePageRequest, StorePathChunkData,
    StorePathChunkRequest, StorePathError, StorePathLimits, StorePathManifestChunkPage,
    StorePathManifestHeader, StorePathManifestRequest, StorePathSource,
};
use nod_domain::time::now;
use nod_protocol::codec::NODE_PROTOCOL_VERSION;
use nod_protocol::error::ProtocolErrorBody;
use nod_protocol::handshake::{create_finish, create_hello, HandshakeError, HandshakeExpectation};
use nod_protocol::messages::{Message, StorePathChunkData as ProtocolChunkData};
use nod_protocol::STORE_PATH_FEATURE;

use crate::crypto::random_nonce;
use crate::node_protocol::{node_features, recv_message, send_message};
use crate::transport::{IrohEndpointTicket, IrohTransport};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT_SECS: i64 = 60;

/// Maps a protocol error body to a typed store-path error when it carries a
/// `store.*` code, falling back to a transport/capability error.
pub fn store_path_error_from_protocol(body: &ProtocolErrorBody) -> StorePathError {
    if body.code.starts_with("store.") {
        return StorePathError::from_code(&body.code, body.message.clone());
    }
    match body.kind {
        nod_protocol::ProtocolErrorKind::Capability => {
            if body.code == "capability.version_mismatch" {
                StorePathError::UnavailableFeature(body.message.clone())
            } else {
                StorePathError::Unavailable(body.message.clone())
            }
        }
        nod_protocol::ProtocolErrorKind::Auth => {
            StorePathError::TrustSignature(body.message.clone())
        }
        nod_protocol::ProtocolErrorKind::Timeout => StorePathError::Timeout(body.message.clone()),
        nod_protocol::ProtocolErrorKind::Conflict => StorePathError::Busy(body.message.clone()),
        nod_protocol::ProtocolErrorKind::Unavailable => {
            StorePathError::Unavailable(body.message.clone())
        }
        nod_protocol::ProtocolErrorKind::Transport => {
            StorePathError::Protocol(body.message.clone())
        }
        _ => StorePathError::Protocol(format!("{}: {}", body.code, body.message)),
    }
}

fn nod_to_store(error: NodError) -> StorePathError {
    match error {
        NodError::StorePath { code, detail } => StorePathError::from_code(&code, detail),
        NodError::Capability { code, detail } => {
            if code == "capability.version_mismatch" {
                StorePathError::UnavailableFeature(detail)
            } else {
                StorePathError::Unavailable(detail)
            }
        }
        NodError::Unauthorized { detail } | NodError::Auth { detail } => {
            StorePathError::TrustSignature(detail)
        }
        NodError::Timeout { detail } => StorePathError::Timeout(detail),
        NodError::Busy { detail } => StorePathError::Busy(detail),
        NodError::Unavailable { detail } => StorePathError::Unavailable(detail),
        NodError::Transport { code, detail } => {
            if code == "transport.protocol" {
                StorePathError::Protocol(detail)
            } else {
                StorePathError::Unavailable(detail)
            }
        }
        NodError::Conflict { detail } => StorePathError::Busy(detail),
        other => StorePathError::Unavailable(other.to_string()),
    }
}

fn handshake_error(error: HandshakeError) -> StorePathError {
    match error {
        HandshakeError::InvalidSignature | HandshakeError::UnknownAnchor => {
            StorePathError::TrustSignature(error.to_string())
        }
        HandshakeError::Expired => StorePathError::Timeout(error.to_string()),
        HandshakeError::UnsupportedVersion | HandshakeError::MissingFeature(_) => {
            StorePathError::UnavailableFeature(error.to_string())
        }
        HandshakeError::TenantMismatch | HandshakeError::TrustDomainMismatch => {
            StorePathError::Unavailable(error.to_string())
        }
        other => StorePathError::Protocol(other.to_string()),
    }
}

/// Iroh store-path source client bound to the node's endpoint identity.
pub struct StorePathIrohClient {
    config: NodeConfig,
    keypair: Arc<NodeKeypair>,
    transport: Arc<IrohTransport>,
    timeout: Duration,
}

impl std::fmt::Debug for StorePathIrohClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorePathIrohClient")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl StorePathIrohClient {
    /// Builds the client over an existing Iroh endpoint.
    pub fn new(
        config: NodeConfig,
        keypair: Arc<NodeKeypair>,
        transport: Arc<IrohTransport>,
        timeout: Duration,
    ) -> Self {
        Self {
            config,
            keypair,
            transport,
            timeout,
        }
    }

    fn verify_source_identity(
        &self,
        source: nod_domain::identity::NodeId,
    ) -> Result<(), StorePathError> {
        let store =
            crate::identity_store::FileIdentityStateStore::for_state(&self.config.state.root);
        let state = store.load().map_err(|error| {
            StorePathError::TrustNode(format!(
                "cannot load local identity revocation/rotation state: {error}"
            ))
        })?;
        state
            .check_store_source_lifecycle(source, now())
            .map_err(|error| {
                StorePathError::TrustNode(format!(
                    "source node {source} rejected by local identity lifecycle: {error}"
                ))
            })
    }

    fn should_retry_reused_handshake(error: &StorePathError) -> bool {
        matches!(
            error,
            StorePathError::Protocol(_)
                | StorePathError::Timeout(_)
                | StorePathError::Unavailable(_)
        )
    }

    async fn open_session(
        &self,
        source: &StorePathSource,
    ) -> Result<Box<dyn StreamPort>, StorePathError> {
        source.validate()?;
        let ticket = IrohEndpointTicket::parse(&source.ticket).map_err(|error| {
            StorePathError::Invalid(format!("invalid source endpoint ticket: {error}"))
        })?;
        let ticket_node = ticket.node_id().map_err(|error| {
            StorePathError::Invalid(format!("invalid source ticket node id: {error}"))
        })?;
        if ticket_node != source.node_id {
            return Err(StorePathError::TrustNode(
                "source ticket node id does not match the pinned node id".into(),
            ));
        }
        self.verify_source_identity(source.node_id)?;
        let encoded = ticket
            .encode()
            .map_err(|error| StorePathError::Unavailable(error.to_string()))?;
        let mut gave_up = None;
        for attempt in 0..2 {
            let reused = self
                .transport
                .has_live_connection_to(ticket.endpoint_addr());
            let result: Result<Box<dyn StreamPort>, StorePathError> = async {
                let connection = tokio::time::timeout(
                    CONNECT_TIMEOUT,
                    self.transport
                        .connect(&TransportEndpoint::new(encoded.clone())),
                )
                .await
                .map_err(|_| {
                    StorePathError::Timeout("timed out connecting to store source".into())
                })?
                .map_err(|error| StorePathError::Unavailable(error.to_string()))?;
                let mut stream = connection
                    .open_stream()
                    .await
                    .map_err(|error| StorePathError::Unavailable(error.to_string()))?;
                let handshake = async {
                    let features = node_features();
                    let hello = create_hello(
                        &self.keypair,
                        vec![NODE_PROTOCOL_VERSION],
                        self.config.trust.tenant.clone(),
                        self.config.trust.trust_domain.clone(),
                        BTreeMap::new(),
                        Vec::new(),
                        features.clone(),
                        Default::default(),
                        random_nonce()
                            .map_err(|error| StorePathError::Protocol(error.to_string()))?,
                        now() + chrono::Duration::seconds(HANDSHAKE_TIMEOUT_SECS),
                    )
                    .map_err(handshake_error)?;
                    send_message(&mut stream, Message::Hello(hello.clone()), None)
                        .await
                        .map_err(nod_to_store)?;
                    let ack = match recv_message(&mut stream).await.map_err(nod_to_store)? {
                        Some(Message::HelloAck(ack)) => ack,
                        Some(Message::OperationError(error)) => {
                            return Err(store_path_error_from_protocol(&error.error))
                        }
                        _ => {
                            return Err(StorePathError::Protocol(
                                "expected NodeHelloAck from store source".into(),
                            ))
                        }
                    };
                    let expectation = HandshakeExpectation {
                        anchors: TrustAnchors::new([source.node_id]),
                        tenant: self.config.trust.tenant.clone(),
                        trust_domain: self.config.trust.trust_domain.clone(),
                        required_features: vec![
                            "capabilities-v1".to_string(),
                            STORE_PATH_FEATURE.to_string(),
                        ],
                    };
                    ack.verify(&hello, &expectation, now())
                        .map_err(handshake_error)?;
                    // Recheck local revocation/rotation state after the
                    // handshake so a revocation applied while connecting wins.
                    self.verify_source_identity(source.node_id)?;
                    let finish =
                        create_finish(&self.keypair, &hello, &ack).map_err(handshake_error)?;
                    send_message(&mut stream, Message::HandshakeFinish(finish), None)
                        .await
                        .map_err(nod_to_store)?;
                    Ok::<(), StorePathError>(())
                };
                if reused {
                    tokio::time::timeout(HANDSHAKE_ATTEMPT_TIMEOUT, handshake)
                        .await
                        .map_err(|_| {
                            StorePathError::Timeout("store-path source handshake timed out".into())
                        })??;
                } else {
                    handshake.await?;
                }
                Ok(stream)
            }
            .await;
            match result {
                Ok(stream) => return Ok(stream),
                Err(error)
                    if attempt == 0 && reused && Self::should_retry_reused_handshake(&error) =>
                {
                    self.transport.evict_connection_to(ticket.endpoint_addr());
                    gave_up = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(gave_up.unwrap_or_else(|| {
            StorePathError::Unavailable("store source connection retry failed".into())
        }))
    }

    async fn timed<F, T>(&self, future: F) -> Result<T, StorePathError>
    where
        F: std::future::Future<Output = Result<T, StorePathError>>,
    {
        tokio::time::timeout(self.timeout, future)
            .await
            .map_err(|_| StorePathError::Timeout("store-path request timed out".into()))?
    }
}

#[async_trait]
impl StorePathSourcePort for StorePathIrohClient {
    async fn fetch_closure_page(
        &self,
        source: &StorePathSource,
        request: &StoreClosurePageRequest,
    ) -> Result<StoreClosurePage, StorePathError> {
        self.timed(async {
            let mut stream = self.open_session(source).await?;
            send_message(
                &mut stream,
                Message::StoreClosurePageRequest(request.clone()),
                Some(request.request_id.clone()),
            )
            .await
            .map_err(nod_to_store)?;
            let message = recv_message(&mut stream)
                .await
                .map_err(nod_to_store)?
                .ok_or_else(|| {
                    StorePathError::Unavailable(
                        "store source closed the stream before closure page response".into(),
                    )
                })?;
            let result = match message {
                Message::StoreClosurePage(page) => {
                    if page.request_id != request.request_id || page.root != request.root {
                        Err(StorePathError::Protocol(
                            "closure page response request id/root mismatch".into(),
                        ))
                    } else {
                        Ok(page)
                    }
                }
                Message::OperationError(error)
                    if error.operation_id == request.request_id
                        || error.operation_id == "handshake" =>
                {
                    Err(store_path_error_from_protocol(&error.error))
                }
                _ => Err(StorePathError::Protocol(
                    "unexpected store source message during closure page request".into(),
                )),
            };
            let _ = stream.close().await;
            result
        })
        .await
    }

    async fn open_manifest_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathManifestRequest,
        limits: &StorePathLimits,
    ) -> Result<Box<dyn StorePathManifestStream>, StorePathError> {
        self.timed(async {
            let mut stream = self.open_session(source).await?;
            send_message(
                &mut stream,
                Message::StorePathManifestRequest(request.clone()),
                Some(request.request_id.clone()),
            )
            .await
            .map_err(nod_to_store)?;
            let message = recv_message(&mut stream)
                .await
                .map_err(nod_to_store)?
                .ok_or_else(|| {
                    StorePathError::Unavailable(
                        "store source closed the stream before manifest header".into(),
                    )
                })?;
            let header = match message {
                Message::StorePathManifestHeader(header) => header,
                Message::OperationError(error)
                    if error.operation_id == request.request_id
                        || error.operation_id == "handshake" =>
                {
                    let _ = stream.close().await;
                    return Err(store_path_error_from_protocol(&error.error));
                }
                _ => {
                    let _ = stream.close().await;
                    return Err(StorePathError::Protocol(
                        "unexpected store source message during manifest request".into(),
                    ));
                }
            };
            if header.request_id != request.request_id
                || header.scope != request.scope
                || header.store_path != request.store_path
            {
                let _ = stream.close().await;
                return Err(StorePathError::Protocol(
                    "manifest header request/scope/path mismatch".into(),
                ));
            }
            if let Err(error) = header.validate(limits) {
                let _ = stream.close().await;
                return Err(error);
            }
            Ok(Box::new(IrohStorePathManifestStream {
                stream,
                header,
                request_id: request.request_id.clone(),
                limits: limits.clone(),
                timeout: self.timeout,
                done: false,
                closed: false,
            }) as Box<dyn StorePathManifestStream>)
        })
        .await
    }

    async fn open_chunk_stream(
        &self,
        source: &StorePathSource,
        request: &StorePathChunkRequest,
    ) -> Result<Box<dyn StorePathChunkStream>, StorePathError> {
        self.timed(async {
            let mut stream = self.open_session(source).await?;
            send_message(
                &mut stream,
                Message::StorePathChunkRequest(request.clone()),
                Some(request.request_id.clone()),
            )
            .await
            .map_err(nod_to_store)?;
            Ok(Box::new(IrohStorePathChunkStream {
                stream,
                request: request.clone(),
                timeout: self.timeout,
                done: false,
                closed: false,
                chunks_received: 0,
                bytes_received: 0,
            }) as Box<dyn StorePathChunkStream>)
        })
        .await
    }
}

struct IrohStorePathManifestStream {
    stream: Box<dyn StreamPort>,
    header: StorePathManifestHeader,
    request_id: String,
    limits: StorePathLimits,
    timeout: Duration,
    done: bool,
    closed: bool,
}

#[async_trait]
impl StorePathManifestStream for IrohStorePathManifestStream {
    fn header(&self) -> &StorePathManifestHeader {
        &self.header
    }

    async fn next_page(&mut self) -> Result<Option<StorePathManifestChunkPage>, StorePathError> {
        if self.done || self.closed {
            return Ok(None);
        }
        let received = tokio::time::timeout(self.timeout, recv_message(&mut self.stream))
            .await
            .map_err(|_| {
                StorePathError::Timeout("store-path manifest page receive timed out".into())
            })?
            .map_err(nod_to_store)?;
        let Some(message) = received else {
            self.done = true;
            return Err(StorePathError::Unavailable(
                "store source closed the stream before manifest descriptor pages completed".into(),
            ));
        };
        match message {
            Message::StorePathManifestChunkPage(page) => {
                if page.request_id != self.request_id {
                    self.done = true;
                    return Err(StorePathError::Protocol(
                        "manifest chunk page request id mismatch".into(),
                    ));
                }
                page.validate(&self.limits, &self.header)?;
                if page.complete {
                    self.done = true;
                }
                Ok(Some(page))
            }
            Message::OperationError(error)
                if error.operation_id == self.request_id || error.operation_id == "handshake" =>
            {
                self.done = true;
                Err(store_path_error_from_protocol(&error.error))
            }
            _ => {
                self.done = true;
                Err(StorePathError::Protocol(
                    "unexpected store source message during manifest stream".into(),
                ))
            }
        }
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let _ = self.stream.close().await;
        Ok(())
    }
}

struct IrohStorePathChunkStream {
    stream: Box<dyn StreamPort>,
    request: StorePathChunkRequest,
    timeout: Duration,
    done: bool,
    closed: bool,
    chunks_received: u32,
    bytes_received: u64,
}

#[async_trait]
impl StorePathChunkStream for IrohStorePathChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<StorePathChunkData>, StorePathError> {
        if self.done || self.closed {
            return Ok(None);
        }
        let received = tokio::time::timeout(self.timeout, recv_message(&mut self.stream))
            .await
            .map_err(|_| StorePathError::Timeout("store-path chunk receive timed out".into()))?
            .map_err(nod_to_store)?;
        let Some(message) = received else {
            self.done = true;
            return Err(StorePathError::Unavailable(
                "store source closed the stream before chunk end".into(),
            ));
        };
        match message {
            Message::StorePathChunkData(data) => {
                let ProtocolChunkData {
                    request_id,
                    scope,
                    store_path,
                    manifest_hash,
                    chunk_index,
                    content_hash,
                    raw_len,
                    data_base64,
                } = data;
                if request_id != self.request.request_id
                    || scope != self.request.scope
                    || store_path != self.request.store_path
                    || manifest_hash != self.request.manifest_hash
                {
                    self.done = true;
                    return Err(StorePathError::Protocol(
                        "store-path chunk response binding mismatch".into(),
                    ));
                }
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&data_base64)
                    .map_err(|_| StorePathError::Chunk("chunk is not valid base64".into()))?;
                if bytes.len() as u64 != raw_len {
                    self.done = true;
                    return Err(StorePathError::HashMismatch {
                        expected: format!("{raw_len} bytes"),
                        actual: format!("{} bytes", bytes.len()),
                    });
                }
                self.chunks_received = self.chunks_received.saturating_add(1);
                self.bytes_received = self.bytes_received.saturating_add(raw_len);
                Ok(Some(StorePathChunkData {
                    request_id,
                    scope,
                    store_path,
                    manifest_hash,
                    chunk_index,
                    content_hash,
                    raw_len,
                    data: bytes,
                }))
            }
            Message::StorePathChunkEnd(end) => {
                if end.request_id != self.request.request_id {
                    self.done = true;
                    return Err(StorePathError::Protocol(
                        "store-path chunk end request id mismatch".into(),
                    ));
                }
                if end.chunks_sent != self.chunks_received || end.bytes_sent != self.bytes_received
                {
                    self.done = true;
                    return Err(StorePathError::Protocol(
                        "store-path chunk end counts do not match received stream".into(),
                    ));
                }
                self.done = true;
                Ok(None)
            }
            Message::OperationError(error)
                if error.operation_id == self.request.request_id
                    || error.operation_id == "handshake" =>
            {
                self.done = true;
                Err(store_path_error_from_protocol(&error.error))
            }
            _ => {
                self.done = true;
                Err(StorePathError::Protocol(
                    "unexpected store source message during chunk stream".into(),
                ))
            }
        }
    }

    async fn close(&mut self) -> Result<(), StorePathError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let _ = self.stream.close().await;
        Ok(())
    }
}

/// Helper retaining the key-hash function import for diagnostics/tests.
pub fn lock_key_for(path: &str) -> Result<String, StorePathError> {
    path_hash_key(path)
}
