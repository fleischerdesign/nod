//! Transport-neutral connection and stream abstraction.
//!
//! Adapters (in-process, UDS, Iroh, TLS fallback) implement these ports.
//! Domain and application code never depend on a concrete transport.

use async_trait::async_trait;
use thiserror::Error;

use crate::identity::NodeId;
use crate::node_config::PortRange;

/// Maximum payload size of one transport frame in bytes.
pub const MAX_TRANSPORT_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// Bounded stream/channel capacities used by adapters.
pub const DEFAULT_STREAM_BUFFER: usize = 16;
/// Default connection-level outbound queue capacity.
pub const DEFAULT_CONNECTION_BUFFER: usize = 64;

/// Transport address (UDS path, memory endpoint name, Iroh NodeAddr later).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TransportEndpoint {
    /// Opaque transport-specific address string.
    pub address: String,
}

impl TransportEndpoint {
    /// Creates an endpoint from an address string.
    pub fn new(address: impl Into<String>) -> Self {
        Self {
            address: address.into(),
        }
    }
}

/// Transport failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TransportError {
    /// Connection/stream closed.
    #[error("transport closed")]
    Closed,
    /// Endpoint or transport unavailable.
    #[error("transport unavailable: {0}")]
    Unavailable(String),
    /// A configured local bind address is already owned by another process
    /// (typically the local `nod-daemon` or a one-shot CLI serving runtime).
    #[error("bind address {address} is already in use; the local nod-daemon or another process (such as a one-shot CLI runtime) owns it. Use the daemon control/rollout path instead of starting a standalone CLI runtime, stop the conflicting process, or change transport.iroh.bind_addr/port in the node configuration; standalone CLI serving runtimes can configure transport.iroh.standalone_port_range with a bounded range opened in the firewall")]
    AddressInUse {
        /// Configured bind address(es), including the port.
        address: String,
    },
    /// Every candidate port in the configured standalone serving range is
    /// already owned by another process.
    #[error("standalone serving Iroh ports are exhausted on {bind_address} in configured range {range}; tried ports {tried:?}. Stop the conflicting process, widen transport.iroh.standalone_port_range (at most 16 ports), or change transport.iroh.bind_addr/port and open the bounded UDP range in the firewall")]
    StandalonePortsExhausted {
        /// Configured bind IP or wildcard address/family description.
        bind_address: String,
        /// Configured inclusive port range.
        range: PortRange,
        /// Candidate ports tried in ascending order.
        tried: Vec<u16>,
    },
    /// Underlying I/O failure.
    #[error("transport I/O error: {0}")]
    Io(String),
    /// Frame exceeds the transport frame limit.
    #[error("transport frame exceeds {limit} bytes")]
    FrameTooLarge {
        /// Limit in bytes.
        limit: usize,
    },
    /// Timeout while accepting/connecting/reading.
    #[error("transport timeout")]
    Timeout,
    /// Transport rejected the operation.
    #[error("transport rejected: {0}")]
    Rejected(String),
}

/// Transport endpoint factory (listener/client side).
#[async_trait]
pub trait TransportPort: Send + Sync {
    /// Connects to a remote endpoint and returns a multiplexed connection.
    async fn connect(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError>;

    /// Accepts the next inbound connection.
    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError>;

    /// Enables server-side acceptance of peer-initiated streams on outbound
    /// connections (bidirectional connection reuse for node protocol servers).
    fn enable_bidirectional_accept(&self) {}

    /// Closes the transport (listener stops accepting; socket cleaned up).
    async fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}

/// One multiplexed bidirectional connection.
#[async_trait]
pub trait ConnectionPort: Send + Sync {
    /// Opens a new bidirectional stream.
    async fn open_stream(&self) -> Result<Box<dyn StreamPort>, TransportError>;

    /// Accepts the next peer-opened stream.
    async fn accept_stream(&self) -> Result<Box<dyn StreamPort>, TransportError>;

    /// Gracefully closes the connection and all streams.
    async fn close(&self) -> Result<(), TransportError>;

    /// Whether the connection is closed.
    fn is_closed(&self) -> bool;

    /// Number of streams currently active on this connection in either
    /// direction, when the transport tracks it.
    ///
    /// Servers use this for idle accounting so an open stream initiated by
    /// the local side (for example a long-running operation request) keeps the
    /// connection accept loop alive. Transports that cannot report it return
    /// `0`.
    fn active_streams(&self) -> usize {
        0
    }

    /// Authenticated peer node id, when the transport provides one.
    fn peer_identity(&self) -> Option<NodeId> {
        None
    }
}

/// One bidirectional framed stream.
///
/// Frame boundaries are preserved by adapters; a frame is an opaque byte
/// payload (normally a protocol frame from `nod-protocol`).
#[async_trait]
pub trait StreamPort: Send {
    /// Sends one frame, applying backpressure when the bounded queue is full.
    async fn send(&mut self, frame: &[u8]) -> Result<(), TransportError>;

    /// Receives one frame, or `None` when the peer closed the stream.
    async fn recv(&mut self) -> Result<Option<Vec<u8>>, TransportError>;

    /// Closes the stream.
    async fn close(&mut self) -> Result<(), TransportError>;
}
