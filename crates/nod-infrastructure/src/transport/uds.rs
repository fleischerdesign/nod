//! Unix-domain-socket transport implementing the multiplexed transport port.
//!
//! Each connection is one UDS stream carrying length-prefixed frames with a
//! stream id and kind (open/data/close). Per-stream and outbound queues are
//! bounded so slow readers apply backpressure to writers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
    DEFAULT_CONNECTION_BUFFER, DEFAULT_STREAM_BUFFER, MAX_TRANSPORT_FRAME_BYTES,
};

const HEADER_BYTES: usize = 9;

#[derive(Debug, Clone, Copy)]
#[repr(u8)]
enum WireKind {
    Data = 0,
    Open = 1,
    Close = 2,
}

impl WireKind {
    fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(WireKind::Data),
            1 => Some(WireKind::Open),
            2 => Some(WireKind::Close),
            _ => None,
        }
    }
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

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_BYTES + self.payload.len());
        out.extend_from_slice(&self.stream_id.to_be_bytes());
        out.push(self.kind as u8);
        out.extend_from_slice(&(self.payload.len() as u32).to_be_bytes());
        out.extend_from_slice(&self.payload);
        out
    }
}

async fn read_frame(
    reader: &mut tokio::io::ReadHalf<UnixStream>,
) -> Result<Option<WireFrame>, TransportError> {
    let mut header = [0u8; HEADER_BYTES];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return Ok(None),
        Err(error) => return Err(TransportError::Io(error.to_string())),
    }
    let stream_id = u32::from_be_bytes([header[0], header[1], header[2], header[3]]);
    let kind = WireKind::from_byte(header[4])
        .ok_or_else(|| TransportError::Rejected("invalid wire frame kind".into()))?;
    let len = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
    if len > MAX_TRANSPORT_FRAME_BYTES {
        return Err(TransportError::FrameTooLarge {
            limit: MAX_TRANSPORT_FRAME_BYTES,
        });
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .map_err(|error| TransportError::Io(error.to_string()))?;
    }
    Ok(Some(WireFrame {
        stream_id,
        kind,
        payload,
    }))
}

struct UdsInner {
    outbound: Mutex<Option<mpsc::Sender<WireFrame>>>,
    streams: Mutex<HashMap<u32, mpsc::Sender<Vec<u8>>>>,
    closed: AtomicBool,
    next_id: AtomicU32,
    step: u32,
}

impl UdsInner {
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

/// UDS transport (listener or client mode).
pub struct UdsTransport {
    listener: Option<Arc<UnixListener>>,
    path: Option<PathBuf>,
    closed: AtomicBool,
}

impl UdsTransport {
    /// Binds a server transport on `path`.
    pub async fn bind(path: impl AsRef<Path>) -> Result<Arc<Self>, TransportError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|error| TransportError::Io(error.to_string()))?;
            }
        }
        if path.exists() {
            std::fs::remove_file(&path).map_err(|error| TransportError::Io(error.to_string()))?;
        }
        let listener =
            UnixListener::bind(&path).map_err(|error| TransportError::Io(error.to_string()))?;
        Ok(Arc::new(Self {
            listener: Some(Arc::new(listener)),
            path: Some(path),
            closed: AtomicBool::new(false),
        }))
    }

    /// Creates a client transport (connect uses the endpoint address path).
    pub fn new_client() -> Arc<Self> {
        Arc::new(Self {
            listener: None,
            path: None,
            closed: AtomicBool::new(false),
        })
    }

    /// Socket path bound by this server transport, when any.
    pub fn socket_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }
}

#[async_trait]
impl TransportPort for UdsTransport {
    async fn connect(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let stream = UnixStream::connect(&endpoint.address)
            .await
            .map_err(|error| TransportError::Unavailable(error.to_string()))?;
        Ok(Box::new(UdsConnection::new(stream, 1, 2)?))
    }

    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(TransportError::Closed);
        }
        let listener = self
            .listener
            .as_ref()
            .ok_or_else(|| TransportError::Unavailable("transport is not a listener".into()))?;
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|error| TransportError::Io(error.to_string()))?;
        Ok(Box::new(UdsConnection::new(stream, 2, 2)?))
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        if let Some(path) = &self.path {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(TransportError::Io(error.to_string())),
            }
        }
        Ok(())
    }
}

struct UdsConnection {
    inner: Arc<UdsInner>,
    incoming: tokio::sync::Mutex<mpsc::Receiver<Box<dyn StreamPort>>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl UdsConnection {
    fn new(stream: UnixStream, next_id: u32, step: u32) -> Result<Self, TransportError> {
        let (read_half, write_half) = tokio::io::split(stream);
        let (outbound_tx, outbound_rx) = mpsc::channel(DEFAULT_CONNECTION_BUFFER);
        let (incoming_tx, incoming_rx) =
            mpsc::channel::<Box<dyn StreamPort>>(DEFAULT_CONNECTION_BUFFER);
        let inner = Arc::new(UdsInner {
            outbound: Mutex::new(Some(outbound_tx)),
            streams: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            next_id: AtomicU32::new(next_id),
            step,
        });
        let writer = tokio::spawn(writer_loop(write_half, outbound_rx));
        let reader = tokio::spawn(reader_loop(read_half, inner.clone(), incoming_tx));
        Ok(Self {
            inner,
            incoming: tokio::sync::Mutex::new(incoming_rx),
            reader: Mutex::new(Some(reader)),
            writer: Mutex::new(Some(writer)),
        })
    }
}

impl Drop for UdsConnection {
    fn drop(&mut self) {
        self.inner.close();
        if let Some(handle) = self.reader.lock().unwrap().take() {
            handle.abort();
        }
        if let Some(handle) = self.writer.lock().unwrap().take() {
            handle.abort();
        }
    }
}

async fn writer_loop(
    mut writer: tokio::io::WriteHalf<UnixStream>,
    mut receiver: mpsc::Receiver<WireFrame>,
) {
    while let Some(frame) = receiver.recv().await {
        let bytes = frame.encode();
        if writer.write_all(&bytes).await.is_err() {
            break;
        }
    }
    let _ = writer.shutdown().await;
}

async fn reader_loop(
    mut reader: tokio::io::ReadHalf<UnixStream>,
    inner: Arc<UdsInner>,
    incoming: mpsc::Sender<Box<dyn StreamPort>>,
) {
    loop {
        match read_frame(&mut reader).await {
            Ok(Some(frame)) => {
                if inner.closed.load(Ordering::SeqCst) {
                    break;
                }
                match frame.kind {
                    WireKind::Open => {
                        let (tx, rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
                        inner.streams.lock().unwrap().insert(frame.stream_id, tx);
                        let stream = UdsStream {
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
            Ok(None) => break,
            Err(_) => break,
        }
    }
    inner.closed.store(true, Ordering::SeqCst);
    inner.streams.lock().unwrap().clear();
}

#[async_trait]
impl ConnectionPort for UdsConnection {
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
        Ok(Box::new(UdsStream {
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
        if let Some(handle) = self.reader.lock().unwrap().take() {
            handle.abort();
        }
        // Let the writer flush queued frames and shut down the socket.
        if let Some(handle) = self.writer.lock().unwrap().take() {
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

struct UdsStream {
    inner: Arc<UdsInner>,
    stream_id: u32,
    rx: mpsc::Receiver<Vec<u8>>,
    closed: bool,
}

impl Drop for UdsStream {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            self.inner.streams.lock().unwrap().remove(&self.stream_id);
            let _ = self.inner.send_sync(WireFrame::close(self.stream_id));
        }
    }
}

#[async_trait]
impl StreamPort for UdsStream {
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
