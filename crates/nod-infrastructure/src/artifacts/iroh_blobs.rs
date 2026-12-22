//! `iroh-blobs` artifact data plane mounted on the node's Iroh endpoint.
//!
//! Blobs are stored in the local content-addressed cache and served through
//! `BlobsProtocol` on the shared node endpoint (no extra listener). Serving is
//! default-deny: only blobs explicitly added to the persisted allowlist are
//! served, only to configured trusted node ids, and push/observe requests are
//! disabled. Pulls use BLAKE3-verified `iroh-blobs` streaming with bounded
//! parallel chunk fetches; partial data stays in the filesystem store so a
//! retry resumes.

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Duration;

use ::iroh_blobs::provider::events::{
    AbortReason, ConnectMode, EventMask, EventSender, ObserveMode, ProviderMessage, RequestMode,
    ThrottleMode,
};
use ::iroh_blobs::BlobsProtocol;
use async_trait::async_trait;
use iroh::Endpoint;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

use nod_domain::artifact::{
    ArtifactCancellation, ArtifactError, ArtifactFetchOutcome, ArtifactFetchReport, ArtifactHash,
    ArtifactProgress, ArtifactProgressCallback, ArtifactSource,
};
use nod_domain::errors::NodError;
use nod_domain::identity::NodeId;
use nod_domain::ports::artifact::{ArtifactCachePort, ArtifactSourcePort};

use crate::artifacts::cache::LocalArtifactCache;
use crate::transport::{
    node_id_from_endpoint_id, IrohEndpointTicket, IrohProtocolHandler, IrohTransport,
    ProtocolHandlerAdapter,
};

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Iroh blobs data plane attached to one node endpoint and local cache.
pub struct IrohArtifactDataPlane {
    local: Arc<LocalArtifactCache>,
    endpoint: Endpoint,
    events: EventSender,
    handler_task: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for IrohArtifactDataPlane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IrohArtifactDataPlane")
            .field("endpoint_id", &self.endpoint.id())
            .finish()
    }
}

impl IrohArtifactDataPlane {
    /// Creates the data plane and starts the serving access-control task.
    pub fn new(
        local: Arc<LocalArtifactCache>,
        endpoint: Endpoint,
        trusted_peers: Vec<NodeId>,
    ) -> Arc<Self> {
        let mask = EventMask {
            connected: ConnectMode::Intercept,
            get: RequestMode::Intercept,
            get_many: RequestMode::Intercept,
            push: RequestMode::Disabled,
            observe: ObserveMode::Disabled,
            throttle: ThrottleMode::None,
        };
        let (events, mut receiver) = EventSender::channel(128, mask);
        let local_for_task = local.clone();
        let trusted: HashSet<NodeId> = trusted_peers.into_iter().collect();
        let task = tokio::spawn(async move {
            while let Some(message) = receiver.recv().await {
                match message {
                    ProviderMessage::ClientConnected(msg) => {
                        let allowed = msg
                            .inner
                            .endpoint_id
                            .and_then(|id| node_id_from_endpoint_id(&id).ok())
                            .is_some_and(|node_id| trusted.contains(&node_id));
                        let decision = if allowed {
                            Ok(())
                        } else {
                            Err(AbortReason::Permission)
                        };
                        let _ = msg.tx.send(decision).await;
                    }
                    ProviderMessage::GetRequestReceived(msg) => {
                        let request = &msg.inner.request;
                        let hash = ArtifactHash::from_bytes(*request.hash.as_bytes());
                        let decision =
                            if request.ranges.is_blob() && local_for_task.is_servable(&hash) {
                                Ok(())
                            } else {
                                Err(AbortReason::Permission)
                            };
                        let _ = msg.tx.send(decision).await;
                    }
                    ProviderMessage::GetManyRequestReceived(msg) => {
                        let request = &msg.inner.request;
                        let allowed = request.ranges.is_blob()
                            && request.hashes.iter().all(|hash| {
                                local_for_task
                                    .is_servable(&ArtifactHash::from_bytes(*hash.as_bytes()))
                            });
                        let decision = if allowed {
                            Ok(())
                        } else {
                            Err(AbortReason::Permission)
                        };
                        let _ = msg.tx.send(decision).await;
                    }
                    ProviderMessage::ConnectionClosed(_) => {}
                    _ => {}
                }
            }
        });
        Arc::new(Self {
            local,
            endpoint,
            events,
            handler_task: Mutex::new(Some(task)),
        })
    }

    /// Mounts the `iroh-blobs` protocol handler on `transport` (the endpoint
    /// must have advertised `iroh_blobs::ALPN` at bind time).
    pub fn attach(self: &Arc<Self>, transport: &IrohTransport) -> Result<(), NodError> {
        let blobs = BlobsProtocol::new(self.local.fs_store().as_ref(), Some(self.events.clone()));
        let handler: Arc<dyn IrohProtocolHandler> = Arc::new(ProtocolHandlerAdapter(blobs));
        transport
            .register_protocol(::iroh_blobs::ALPN.to_vec(), handler)
            .map_err(|error| {
                NodError::artifact(
                    "artifact.unavailable.transport",
                    format!("cannot mount iroh-blobs protocol: {error}"),
                )
            })
    }

    /// Local cache backing this data plane.
    pub fn local(&self) -> &Arc<LocalArtifactCache> {
        &self.local
    }

    /// Shuts down the access-control task (the blob store is shut down by the
    /// owning cache/runtime).
    pub async fn shutdown(&self) {
        if let Some(task) = self.handler_task.lock().await.take() {
            task.abort();
        }
    }

    fn parse_source(source: &ArtifactSource) -> Result<IrohEndpointTicket, NodError> {
        source.validate()?;
        if source.transport != "iroh" {
            return Err(ArtifactError::InvalidInput(format!(
                "iroh artifact source cannot use transport `{}`",
                source.transport
            ))
            .into());
        }
        IrohEndpointTicket::parse(&source.address).map_err(|error| {
            ArtifactError::InvalidInput(format!("invalid Iroh endpoint ticket: {error}")).into()
        })
    }

    async fn fetch_into_store(
        &self,
        conn: iroh::endpoint::Connection,
        hash: ArtifactHash,
    ) -> Result<(), NodError> {
        let hash_i = ::iroh_blobs::Hash::from_bytes(*hash.as_bytes());
        self.local
            .fs_store()
            .remote()
            .fetch(conn, hash_i)
            .await
            .map_err(|error| {
                NodError::artifact(
                    "artifact.transfer",
                    format!("iroh-blobs transfer of {hash} failed: {error}"),
                )
            })?;
        Ok(())
    }

    async fn ensure_in_cache(
        &self,
        cache: &Arc<dyn ArtifactCachePort>,
        hash: &ArtifactHash,
        max_bytes: u64,
    ) -> Result<u64, NodError> {
        if cache.has(hash).await? {
            return Ok(0);
        }
        let bytes = self.local.get_bytes(hash, max_bytes).await?;
        cache.put_bytes(hash, &bytes).await?;
        Ok(bytes.len() as u64)
    }
}

impl Drop for IrohArtifactDataPlane {
    fn drop(&mut self) {
        if let Ok(mut task) = self.handler_task.try_lock() {
            if let Some(task) = task.take() {
                task.abort();
            }
        }
    }
}

#[async_trait]
impl ArtifactSourcePort for IrohArtifactDataPlane {
    fn transport(&self) -> &'static str {
        "iroh"
    }

    fn source_node_id(&self, source: &ArtifactSource) -> Result<Option<NodeId>, NodError> {
        let ticket = Self::parse_source(source)?;
        Ok(Some(ticket.node_id().map_err(|error| {
            ArtifactError::InvalidInput(format!("invalid ticket node id: {error}"))
        })?))
    }

    async fn fetch_blob(
        &self,
        source: &ArtifactSource,
        hash: &ArtifactHash,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
    ) -> Result<ArtifactFetchOutcome, NodError> {
        if cache.has(hash).await? {
            return Ok(ArtifactFetchOutcome {
                downloaded: false,
                bytes: 0,
            });
        }
        let ticket = Self::parse_source(source)?;
        let connection = tokio::time::timeout(
            DEFAULT_CONNECT_TIMEOUT,
            self.endpoint
                .connect(ticket.endpoint_addr().clone(), ::iroh_blobs::ALPN),
        )
        .await
        .map_err(|_| {
            NodError::artifact(
                "artifact.unavailable.timeout",
                format!(
                    "timed out connecting to Iroh peer {}",
                    ticket.endpoint_addr().id
                ),
            )
        })?
        .map_err(|error| {
            NodError::artifact(
                "artifact.unavailable",
                format!(
                    "cannot connect to Iroh peer {}: {error}",
                    ticket.endpoint_addr().id
                ),
            )
        })?;
        self.fetch_into_store(connection, *hash).await?;
        if !self.local.has(hash).await? {
            return Err(NodError::artifact(
                "artifact.transfer",
                format!("blob {hash} missing after transfer"),
            ));
        }
        let bytes = self.ensure_in_cache(cache, hash, max_bytes).await?;
        if bytes == 0 {
            let size = self.local.get_bytes(hash, max_bytes).await?.len() as u64;
            return Ok(ArtifactFetchOutcome {
                downloaded: true,
                bytes: size,
            });
        }
        Ok(ArtifactFetchOutcome {
            downloaded: true,
            bytes,
        })
    }

    async fn fetch_blobs(
        &self,
        source: &ArtifactSource,
        hashes: &[ArtifactHash],
        concurrency: usize,
        max_bytes: u64,
        cache: &Arc<dyn ArtifactCachePort>,
        cancel: &ArtifactCancellation,
        progress: Option<ArtifactProgressCallback>,
    ) -> Result<ArtifactFetchReport, NodError> {
        cancel.check()?;
        let unique: BTreeSet<ArtifactHash> = hashes.iter().copied().collect();
        let mut missing = Vec::new();
        let mut deduplicated = 0u32;
        for hash in unique {
            if cache.has(&hash).await? {
                deduplicated += 1;
            } else {
                missing.push(hash);
            }
        }
        if missing.is_empty() {
            return Ok(ArtifactFetchReport {
                downloaded: 0,
                deduplicated,
                bytes: 0,
            });
        }
        let ticket = Self::parse_source(source)?;
        let connection = tokio::time::timeout(
            DEFAULT_CONNECT_TIMEOUT,
            self.endpoint
                .connect(ticket.endpoint_addr().clone(), ::iroh_blobs::ALPN),
        )
        .await
        .map_err(|_| {
            NodError::artifact(
                "artifact.unavailable.timeout",
                format!(
                    "timed out connecting to Iroh peer {}",
                    ticket.endpoint_addr().id
                ),
            )
        })?
        .map_err(|error| {
            NodError::artifact(
                "artifact.unavailable",
                format!(
                    "cannot connect to Iroh peer {}: {error}",
                    ticket.endpoint_addr().id
                ),
            )
        })?;
        let semaphore = Arc::new(Semaphore::new(concurrency.max(1)));
        let mut tasks = JoinSet::new();
        let mut downloaded = 0u32;
        let mut bytes = 0u64;
        let total = missing.len() as u32;
        for hash in missing {
            cancel.check()?;
            let permit =
                semaphore.clone().acquire_owned().await.map_err(|_| {
                    NodError::artifact("artifact.transfer", "fetch semaphore closed")
                })?;
            let connection = connection.clone();
            let local = self.local.clone();
            let cache = cache.clone();
            let progress = progress.clone();
            let cancel = cancel.clone();
            tasks.spawn(async move {
                let _permit = permit;
                if cancel.is_cancelled() {
                    return Err(ArtifactError::Cancelled.into());
                }
                let hash_i = ::iroh_blobs::Hash::from_bytes(*hash.as_bytes());
                local
                    .fs_store()
                    .remote()
                    .fetch(connection, hash_i)
                    .await
                    .map_err(|error| {
                        NodError::artifact(
                            "artifact.transfer",
                            format!("iroh-blobs transfer of {hash} failed: {error}"),
                        )
                    })?;
                if !local.has(&hash).await? {
                    return Err(NodError::artifact(
                        "artifact.transfer",
                        format!("blob {hash} missing after transfer"),
                    ));
                }
                let size = if cache.has(&hash).await? {
                    local.get_bytes(&hash, max_bytes).await?.len() as u64
                } else {
                    let bytes = local.get_bytes(&hash, max_bytes).await?;
                    let size = bytes.len() as u64;
                    cache.put_bytes(&hash, &bytes).await?;
                    size
                };
                if let Some(callback) = &progress {
                    callback(ArtifactProgress {
                        phase: "fetch".into(),
                        chunk_index: None,
                        chunks_total: total,
                        bytes_done: size,
                        bytes_total: 0,
                        message: Some(hash.to_hex()),
                    });
                }
                Ok::<(ArtifactHash, u64), NodError>((hash, size))
            });
        }
        while let Some(result) = tasks.join_next().await {
            match result {
                Ok(Ok((_hash, size))) => {
                    downloaded = downloaded.saturating_add(1);
                    bytes = bytes.saturating_add(size);
                }
                Ok(Err(error)) => {
                    tasks.abort_all();
                    return Err(error);
                }
                Err(error) => {
                    tasks.abort_all();
                    return Err(NodError::artifact(
                        "artifact.transfer",
                        format!("fetch task failed: {error}"),
                    ));
                }
            }
        }
        Ok(ArtifactFetchReport {
            downloaded,
            deduplicated,
            bytes,
        })
    }
}
