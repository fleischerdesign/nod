//! Outbound Iroh-native cache peer client.
//!
//! Reuses the node Iroh endpoint and `nod-node/1` handshake/stream framing.
//! Manifest/chunk requests are authorization-gated by the remote peer and
//! carry namespace + store path + manifest hash (never a hash-only oracle).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;

use nod_domain::cache::model::CacheNamespace;
use nod_domain::cache::peer::{
    CachePeerChunkData, CachePeerChunkEndData, CachePeerChunkQuery, CachePeerManifestData,
};
use nod_domain::errors::NodError;
use nod_domain::identity::{NodeKeypair, TrustAnchors};
use nod_domain::node_config::NodeConfig;
use nod_domain::ports::cache::CachePeerCandidate;
use nod_domain::ports::cache_peer::{CachePeerChunkStream, CachePeerClientPort};
use nod_domain::ports::transport::{StreamPort, TransportEndpoint, TransportPort};
use nod_domain::time::now;
use nod_protocol::codec::NODE_PROTOCOL_VERSION;
use nod_protocol::handshake::{create_finish, create_hello, HandshakeExpectation};
use nod_protocol::messages::{CacheChunkRequest, CacheManifestRequest, Message};

use crate::crypto::random_nonce;
use crate::node_protocol::{
    handshake_error_to_nod, node_features, protocol_error_to_nod, recv_message, send_message,
};
use crate::transport::{IrohEndpointTicket, IrohTransport};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT_SECS: i64 = 60;

/// Iroh cache peer client bound to the node's endpoint identity.
pub struct IrohCachePeerClient {
    config: NodeConfig,
    keypair: Arc<NodeKeypair>,
    transport: Arc<IrohTransport>,
    timeout: Duration,
}

impl std::fmt::Debug for IrohCachePeerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohCachePeerClient")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl IrohCachePeerClient {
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

    async fn open_session(
        &self,
        candidate: &CachePeerCandidate,
    ) -> Result<Box<dyn StreamPort>, NodError> {
        let ticket = IrohEndpointTicket::parse(&candidate.endpoint).map_err(|error| {
            NodError::artifact(
                "cache.peer.invalid",
                format!("invalid peer endpoint ticket: {error}"),
            )
        })?;
        let ticket_node = ticket.node_id().map_err(|error| {
            NodError::artifact(
                "cache.peer.invalid",
                format!("invalid peer endpoint node id: {error}"),
            )
        })?;
        if ticket_node != candidate.node_id {
            return Err(NodError::unauthorized(
                "peer endpoint ticket node id does not match the configured grant",
            ));
        }
        let connection = tokio::time::timeout(
            CONNECT_TIMEOUT,
            self.transport
                .connect(&TransportEndpoint::new(ticket.encode().map_err(
                    |error| NodError::transport("transport.unavailable", error.to_string()),
                )?)),
        )
        .await
        .map_err(|_| NodError::timeout("timed out connecting to cache peer"))?
        .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
        let mut stream = connection
            .open_stream()
            .await
            .map_err(|error| NodError::transport("transport.unavailable", error.to_string()))?;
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
                .map_err(|error| NodError::transport("transport.protocol", error.to_string()))?,
            now() + chrono::Duration::seconds(HANDSHAKE_TIMEOUT_SECS),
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
                    "expected NodeHelloAck from cache peer",
                ))
            }
        };
        let expectation = HandshakeExpectation {
            anchors: TrustAnchors::new([candidate.node_id]),
            tenant: self.config.trust.tenant.clone(),
            trust_domain: self.config.trust.trust_domain.clone(),
            required_features: vec![
                "capabilities-v1".to_string(),
                crate::node_protocol::CACHE_PEER_FEATURE.to_string(),
            ],
        };
        ack.verify(&hello, &expectation, now())
            .map_err(handshake_error_to_nod)?;
        let finish = create_finish(&self.keypair, &hello, &ack).map_err(handshake_error_to_nod)?;
        send_message(&mut stream, Message::HandshakeFinish(finish), None).await?;
        Ok(stream)
    }

    async fn fetch_manifest_inner(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
        deriver: Option<&str>,
    ) -> Result<CachePeerManifestData, NodError> {
        let mut stream = self.open_session(candidate).await?;
        let request_id = uuid::Uuid::new_v4().to_string();
        send_message(
            &mut stream,
            Message::CacheManifestRequest(CacheManifestRequest {
                request_id: request_id.clone(),
                namespace: namespace.clone(),
                store_path: store_path.to_string(),
                deriver: deriver.map(ToOwned::to_owned),
            }),
            Some(request_id.clone()),
        )
        .await?;
        let message = recv_message(&mut stream).await?;
        let Some(message) = message else {
            let _ = stream.close().await;
            return Err(NodError::transport(
                "transport.unavailable",
                "cache peer closed the stream before manifest response",
            ));
        };
        match message {
            Message::CacheManifestResponse(response) => {
                if response.request_id != request_id {
                    let _ = stream.close().await;
                    return Err(NodError::transport(
                        "transport.protocol",
                        "cache peer manifest response id mismatch",
                    ));
                }
                let _ = stream.close().await;
                Ok(CachePeerManifestData {
                    request_id: response.request_id,
                    namespace: response.namespace,
                    store_path: response.store_path,
                    manifest: response.manifest,
                    manifest_hash: response.manifest_hash,
                    tier: response.tier,
                })
            }
            Message::OperationError(error)
                if error.operation_id == request_id || error.operation_id == "handshake" =>
            {
                let _ = stream.close().await;
                Err(protocol_error_to_nod(&error.error))
            }
            _ => {
                let _ = stream.close().await;
                Err(NodError::transport(
                    "transport.protocol",
                    "unexpected cache peer message during manifest request",
                ))
            }
        }
    }

    async fn open_chunk_stream_inner(
        &self,
        candidate: &CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        let mut stream = self.open_session(candidate).await?;
        let request_id = query.request_id.clone();
        send_message(
            &mut stream,
            Message::CacheChunkRequest(CacheChunkRequest {
                request_id: request_id.clone(),
                namespace: query.namespace,
                store_path: query.store_path,
                manifest_hash: query.manifest_hash,
                chunks: query.chunks,
            }),
            Some(request_id.clone()),
        )
        .await?;
        Ok(Box::new(IrohCachePeerChunkStream {
            stream,
            request_id,
            timeout: self.timeout,
            ended: false,
            closed: false,
        }))
    }
}

#[async_trait]
impl CachePeerClientPort for IrohCachePeerClient {
    async fn fetch_manifest(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
    ) -> Result<CachePeerManifestData, NodError> {
        self.fetch_manifest_with_hint(candidate, namespace, store_path, None)
            .await
    }

    async fn fetch_manifest_with_hint(
        &self,
        candidate: &CachePeerCandidate,
        namespace: &CacheNamespace,
        store_path: &str,
        deriver: Option<&str>,
    ) -> Result<CachePeerManifestData, NodError> {
        tokio::time::timeout(
            self.timeout,
            self.fetch_manifest_inner(candidate, namespace, store_path, deriver),
        )
        .await
        .map_err(|_| NodError::timeout("cache peer manifest request timed out"))?
    }

    async fn open_chunk_stream(
        &self,
        candidate: &CachePeerCandidate,
        query: CachePeerChunkQuery,
    ) -> Result<Box<dyn CachePeerChunkStream>, NodError> {
        tokio::time::timeout(self.timeout, self.open_chunk_stream_inner(candidate, query))
            .await
            .map_err(|_| NodError::timeout("cache peer chunk stream request timed out"))?
    }
}

struct IrohCachePeerChunkStream {
    stream: Box<dyn StreamPort>,
    request_id: String,
    timeout: Duration,
    ended: bool,
    closed: bool,
}

#[async_trait]
impl CachePeerChunkStream for IrohCachePeerChunkStream {
    async fn next_chunk(&mut self) -> Result<Option<CachePeerChunkData>, NodError> {
        if self.ended || self.closed {
            return Ok(None);
        }
        let received = tokio::time::timeout(self.timeout, recv_message(&mut self.stream))
            .await
            .map_err(|_| NodError::timeout("cache peer chunk receive timed out"))?;
        let Some(message) = received? else {
            self.ended = true;
            return Err(NodError::transport(
                "transport.unavailable",
                "cache peer closed the stream before chunk end",
            ));
        };
        match message {
            Message::CacheChunkData(data) => {
                if data.request_id != self.request_id {
                    return Err(NodError::transport(
                        "transport.protocol",
                        "cache peer chunk request id mismatch",
                    ));
                }
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(&data.data_base64)
                    .map_err(|_| {
                        NodError::artifact(
                            "cache.peer.invalid",
                            "cache peer chunk is not valid base64",
                        )
                    })?;
                Ok(Some(CachePeerChunkData {
                    request_id: data.request_id,
                    namespace: data.namespace,
                    store_path: data.store_path,
                    manifest_hash: data.manifest_hash,
                    chunk_index: data.chunk_index,
                    content_hash: data.content_hash,
                    raw_len: data.raw_len,
                    data: decoded,
                }))
            }
            Message::CacheChunkEnd(end) => {
                if end.request_id != self.request_id {
                    return Err(NodError::transport(
                        "transport.protocol",
                        "cache peer chunk end request id mismatch",
                    ));
                }
                let _ = CachePeerChunkEndData {
                    request_id: end.request_id,
                    chunks_sent: end.chunks_sent,
                    bytes_sent: end.bytes_sent,
                };
                self.ended = true;
                Ok(None)
            }
            Message::OperationError(error)
                if error.operation_id == self.request_id || error.operation_id == "handshake" =>
            {
                self.ended = true;
                Err(protocol_error_to_nod(&error.error))
            }
            _ => {
                self.ended = true;
                Err(NodError::transport(
                    "transport.protocol",
                    "unexpected cache peer message during chunk stream",
                ))
            }
        }
    }

    async fn close(&mut self) -> Result<(), NodError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let _ = self.stream.close().await;
        Ok(())
    }
}
