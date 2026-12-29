//! In-process paired transport implementing the multiplexed transport port.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
    DEFAULT_CONNECTION_BUFFER, DEFAULT_STREAM_BUFFER, MAX_TRANSPORT_FRAME_BYTES,
};

enum WireKind {
    Open,
    Data,
    Close,
}

struct WireFrame {
    stream_id: u32,
    kind: WireKind,
    payload: Vec<u8>,
}

impl WireFrame {
    fn open(stream_id: u32) -> Self {
        Self {
            stream_id,
            kind: WireKind::Open,
            payload: Vec::new(),
        }
    }

    fn data(stream_id: u32, payload: Vec<u8>) -> Self {
        Self {
            stream_id,
            kind: WireKind::Data,
            payload,
        }
    }

    fn close(stream_id: u32) -> Self {
        Self {
            stream_id,
            kind: WireKind::Close,
            payload: Vec::new(),
        }
    }
}

struct MemInner {
    outbound: Mutex<Option<mpsc::Sender<WireFrame>>>,
    streams: Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>,
    closed: AtomicBool,
    next_id: AtomicU32,
    step: u32,
}

impl MemInner {
    fn send_sync(&self, frame: WireFrame) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let sender = self
            .outbound
            .lock()
            .unwrap()
            .clone()
            .ok_or(TransportError::Closed)?;
        sender.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => {
                TransportError::Rejected("outbound queue full".into())
            }
            mpsc::error::TrySendError::Closed(_) => TransportError::Closed,
        })
    }

    async fn send(&self, frame: WireFrame) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let sender = self
            .outbound
            .lock()
            .unwrap()
            .clone()
            .ok_or(TransportError::Closed)?;
        sender.send(frame).await.map_err(|_| TransportError::Closed)
    }

    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let sender = self.outbound.lock().unwrap().take();
        drop(sender);
        self.streams.lock().unwrap().clear();
    }
}

/// Shared in-process endpoint registry.
pub struct InProcessNetwork {
    endpoints: Mutex<HashMap<String, mpsc::Sender<MemConnection>>>,
}

impl InProcessNetwork {
    /// Creates an empty network.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            endpoints: Mutex::new(HashMap::new()),
        })
    }

    /// Registers an endpoint address and returns its transport.
    pub fn endpoint(self: &Arc<Self>, address: impl Into<String>) -> Arc<InProcessTransport> {
        let address = address.into();
        let (sender, receiver) = mpsc::channel(DEFAULT_CONNECTION_BUFFER);
        self.endpoints
            .lock()
            .unwrap()
            .insert(address.clone(), sender);
        Arc::new(InProcessTransport {
            network: self.clone(),
            address,
            incoming: tokio::sync::Mutex::new(receiver),
            closed: AtomicBool::new(false),
        })
    }

    fn sender(&self, address: &str) -> Option<mpsc::Sender<MemConnection>> {
        self.endpoints.lock().unwrap().get(address).cloned()
    }

    fn remove(&self, address: &str) {
        self.endpoints.lock().unwrap().remove(address);
    }
}

/// In-process transport endpoint.
pub struct InProcessTransport {
    network: Arc<InProcessNetwork>,
    address: String,
    incoming: tokio::sync::Mutex<mpsc::Receiver<MemConnection>>,
    closed: AtomicBool,
}

#[async_trait]
impl TransportPort for InProcessTransport {
    async fn connect(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let sender = self.network.sender(&endpoint.address).ok_or_else(|| {
            TransportError::Unavailable(format!("unknown endpoint {}", endpoint.address))
        })?;
        let (client_tx, server_rx) = mpsc::channel(DEFAULT_CONNECTION_BUFFER);
        let (server_tx, client_rx) = mpsc::channel(DEFAULT_CONNECTION_BUFFER);
        let (client_incoming_tx, client_incoming_rx) =
            mpsc::channel::<Box<dyn StreamPort>>(DEFAULT_CONNECTION_BUFFER);
        let (server_incoming_tx, server_incoming_rx) =
            mpsc::channel::<Box<dyn StreamPort>>(DEFAULT_CONNECTION_BUFFER);
        let client_inner = Arc::new(MemInner {
            outbound: Mutex::new(Some(client_tx)),
            streams: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicU32::new(1),
            step: 2,
        });
        let server_inner = Arc::new(MemInner {
            outbound: Mutex::new(Some(server_tx)),
            streams: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicU32::new(2),
            step: 2,
        });
        let client_router = tokio::spawn(route_frames(
            client_rx,
            client_inner.clone(),
            client_incoming_tx,
        ));
        let server_router = tokio::spawn(route_frames(
            server_rx,
            server_inner.clone(),
            server_incoming_tx,
        ));
        let server_connection = MemConnection {
            inner: server_inner,
            incoming: tokio::sync::Mutex::new(server_incoming_rx),
            router: Mutex::new(Some(server_router)),
        };
        sender.send(server_connection).await.map_err(|_| {
            client_inner.close();
            TransportError::Unavailable("endpoint closed".into())
        })?;
        Ok(Box::new(MemConnection {
            inner: client_inner,
            incoming: tokio::sync::Mutex::new(client_incoming_rx),
            router: Mutex::new(Some(client_router)),
        }))
    }

    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let mut incoming = self.incoming.lock().await;
        let connection = incoming.recv().await.ok_or(TransportError::Closed)?;
        Ok(Box::new(connection))
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        self.network.remove(&self.address);
        self.incoming.lock().await.close();
        Ok(())
    }
}

async fn route_frames(
    mut receiver: mpsc::Receiver<WireFrame>,
    inner: Arc<MemInner>,
    incoming: mpsc::Sender<Box<dyn StreamPort>>,
) {
    while let Some(frame) = receiver.recv().await {
        if inner.closed.load(Ordering::SeqCst) {
            break;
        }
        match frame.kind {
            WireKind::Open => {
                let (tx, rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
                inner.streams.lock().unwrap().insert(frame.stream_id, tx);
                let stream = MemStream {
                    inner: inner.clone(),
                    stream_id: frame.stream_id,
                    rx,
                    closed: false,
                };
                if incoming.send(Box::new(stream)).await.is_err() {
                    break;
                }
            }
            WireKind::Data => {
                let tx = inner.streams.lock().unwrap().get(&frame.stream_id).cloned();
                if let Some(tx) = tx {
                    let _ = tx.send(frame.payload).await;
                }
            }
            WireKind::Close => {
                inner.streams.lock().unwrap().remove(&frame.stream_id);
            }
        }
    }
    inner.closed.store(true, Ordering::SeqCst);
    inner.streams.lock().unwrap().clear();
}

struct MemConnection {
    inner: Arc<MemInner>,
    incoming: tokio::sync::Mutex<mpsc::Receiver<Box<dyn StreamPort>>>,
    router: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for MemConnection {
    fn drop(&mut self) {
        self.inner.close();
        if let Some(handle) = self.router.lock().unwrap().take() {
            handle.abort();
        }
    }
}

#[async_trait]
impl ConnectionPort for MemConnection {
    async fn open_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let stream_id = self
            .inner
            .next_id
            .fetch_add(self.inner.step, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
        self.inner.streams.lock().unwrap().insert(stream_id, tx);
        if let Err(error) = self.inner.send(WireFrame::open(stream_id)).await {
            self.inner.streams.lock().unwrap().remove(&stream_id);
            return Err(error);
        }
        Ok(Box::new(MemStream {
            inner: self.inner.clone(),
            stream_id,
            rx,
            closed: false,
        }))
    }

    async fn accept_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.inner.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let mut incoming = self.incoming.lock().await;
        incoming.recv().await.ok_or(TransportError::Closed)
    }

    async fn close(&self) -> Result<(), TransportError> {
        self.inner.close();
        if let Some(handle) = self.router.lock().unwrap().take() {
            handle.abort();
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    fn active_streams(&self) -> usize {
        self.inner
            .streams
            .lock()
            .map(|streams| streams.len())
            .unwrap_or(0)
    }
}

struct MemStream {
    inner: Arc<MemInner>,
    stream_id: u32,
    rx: mpsc::Receiver<Vec<u8>>,
    closed: bool,
}

impl Drop for MemStream {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            self.inner.streams.lock().unwrap().remove(&self.stream_id);
            let _ = self.inner.send_sync(WireFrame::close(self.stream_id));
        }
    }
}

#[async_trait]
impl StreamPort for MemStream {
    async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError> {
        if self.closed {
            return Err(TransportError::Closed);
        }
        if frame.len() > MAX_TRANSPORT_FRAME_BYTES {
            return Err(TransportError::FrameTooLarge {
                limit: MAX_TRANSPORT_FRAME_BYTES,
            });
        }
        self.inner
            .send(WireFrame::data(self.stream_id, frame.to_vec()))
            .await
    }

    async fn recv(&mut self) -> Result<Option<Vec<u8>>, TransportError> {
        Ok(self.rx.recv().await)
    }

    async fn close(&mut self) -> Result<(), TransportError> {
        if !self.closed {
            self.closed = true;
            self.inner.streams.lock().unwrap().remove(&self.stream_id);
            let _ = self.inner.send(WireFrame::close(self.stream_id)).await;
            self.rx.close();
        }
        Ok(())
    }
}
