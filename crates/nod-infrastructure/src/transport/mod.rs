//! Transport adapters implementing the transport-neutral ports.
//!
//! Provides the in-process and Unix-domain-socket adapters plus the Iroh QUIC
//! adapter and the optional outbound mTLS/HTTP2 TLS gateway fallback behind
//! the same ports.

pub mod iroh;
pub mod memory;
pub mod tls;
pub mod uds;

pub use iroh::{
    bind_standalone_serving_transport, endpoint_id_from_node_id, endpoint_id_from_node_keypair,
    node_id_from_endpoint_id, standalone_serving_port_policy, IrohBindOptions, IrohEndpointTicket,
    IrohPortPolicy, IrohProtocolHandler, IrohRelayState, IrohTransport, IrohTransportEvent,
    IrohTransportStatus, ProtocolHandlerAdapter, DEFAULT_ALPN,
};
pub use memory::{InProcessNetwork, InProcessTransport};
pub use tls::{
    load_certificate_file, H2Stream, TlsFallbackOptions, TlsFallbackStatus, TlsFallbackTransport,
    DEFAULT_TLS_MAX_STREAMS, DEFAULT_TLS_TIMEOUT_SECS,
};
pub use uds::UdsTransport;
