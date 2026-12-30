//! Iroh QUIC transport adapter implementing the transport-neutral ports.
//!
//! One endpoint is bound per node runtime and uses the node's Ed25519 keypair
//! as its Iroh identity, so the Iroh `EndpointId` and the nod `NodeId` are the
//! same public key. Each peer connection is a single QUIC connection carrying
//! independent bidirectional streams. Frames are length-prefixed and bounded
//! by [`MAX_TRANSPORT_FRAME_BYTES`]; per-stream queues are bounded so a slow
//! consumer applies backpressure to the sender.
//!
//! Network/firewall model: Iroh opens UDP sockets only (no inbound TCP
//! listener). Outbound UDP/QUIC to configured relays and peers is required;
//! inbound UDP is optional and only improves direct connectivity. A relay
//! outage degrades to direct paths when reachable, otherwise connections fail
//! with typed [`TransportError`] values and relay status events. Public n0
//! relays are never selected unless `relay_mode = "default"` is explicitly
//! configured; discovery is disabled by default.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use tokio::sync::{broadcast, mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

use nod_domain::identity::{NodeId, NodeKeypair};
use nod_domain::node_config::{IrohRelayMode, IrohTransportConfig, NodeConfig, PortRange};
use nod_domain::ports::transport::{
    ConnectionPort, StreamPort, TransportEndpoint, TransportError, TransportPort,
    DEFAULT_CONNECTION_BUFFER, DEFAULT_STREAM_BUFFER, MAX_TRANSPORT_FRAME_BYTES,
};

use ::iroh::endpoint::presets;
use ::iroh::endpoint::{
    Connection as IrohConnectionHandle, ConnectionError as IrohConnectionError, IdleTimeout,
    QuicTransportConfig, ReadError as IrohReadError, ReadExactError as IrohReadExactError,
    RecvStream as IrohRecvStream, SendStream as IrohSendStream, VarInt,
};
use ::iroh::protocol::{AcceptError, ProtocolHandler};
use ::iroh::{
    address_lookup::PkarrResolver, Endpoint, EndpointAddr, EndpointId, RelayConfig, RelayMap,
    RelayMode, RelayUrl, SecretKey, TransportAddr, Watcher,
};

use crate::transport::tls::load_certificate_file;

/// Default ALPN when the node configuration does not override it.
pub const DEFAULT_ALPN: &str = "nod-node/1";
/// Default maximum concurrent connections per endpoint.
pub const DEFAULT_MAX_CONNECTIONS: u32 = 64;
/// Default maximum concurrent streams per connection.
pub const DEFAULT_MAX_STREAMS: u32 = 128;
/// Default idle timeout applied when the configuration leaves it unset.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;

/// Default QUIC keepalive interval derived from the effective idle timeout.
///
/// Keeping this below the idle timeout means an established connection with
/// no application traffic (for example a coordinator waiting on a long
/// `store.pull` stream) is kept alive rather than idle-closed. One third of
/// the idle timeout leaves margin for scheduling and relay latency; the
/// interval is clamped to at least one second.
pub fn default_keepalive_interval_secs(idle_timeout_secs: u64) -> u64 {
    (idle_timeout_secs.max(1) / 3).max(1)
}

/// Effective keepalive interval for a transport configuration: an explicit
/// `keepalive_interval_secs` always wins, otherwise it is derived from the
/// effective idle timeout.
pub fn effective_keepalive_interval_secs(config: &IrohTransportConfig) -> u64 {
    match config.keepalive_interval_secs {
        Some(secs) => secs.max(1),
        None => default_keepalive_interval_secs(
            config
                .idle_timeout_secs
                .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS),
        ),
    }
}
/// Timeout for establishing a connection or opening a stream.
pub const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Bound on writing one stream frame to a peer; a stalled reader times out
/// and closes the stream so server resources are released.
const STREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

const TICKET_PREFIX: &str = "nod-iroh:v1:";
const STREAM_PREFACE: &[u8] = b"NODIROH1";

/// A portable Iroh endpoint ticket (versioned base64url JSON).
///
/// The ticket contains the public endpoint id and addressing information
/// (direct IP addresses and/or relay URL). It never contains private key
/// material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrohEndpointTicket {
    address: EndpointAddr,
}

impl IrohEndpointTicket {
    /// Wraps an endpoint address.
    pub fn new(address: EndpointAddr) -> Self {
        Self { address }
    }

    /// The underlying Iroh endpoint address.
    pub fn endpoint_addr(&self) -> &EndpointAddr {
        &self.address
    }

    /// The node identity encoded by the ticket.
    pub fn node_id(&self) -> Result<NodeId, TransportError> {
        NodeId::from_bytes(*self.address.id.as_bytes())
            .map_err(|error| TransportError::Rejected(format!("invalid endpoint id: {error}")))
    }

    /// Encodes the ticket as a portable string.
    pub fn encode(&self) -> Result<String, TransportError> {
        let json = serde_json::to_vec(&self.address).map_err(|error| {
            TransportError::Io(format!("cannot encode endpoint ticket: {error}"))
        })?;
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        Ok(format!("{TICKET_PREFIX}{encoded}"))
    }

    /// Parses a ticket string.
    pub fn parse(value: &str) -> Result<Self, TransportError> {
        let value = value.trim();
        if value.is_empty() {
            return Err(TransportError::Rejected(
                "empty Iroh endpoint ticket".into(),
            ));
        }
        let json = if let Some(encoded) = value.strip_prefix(TICKET_PREFIX) {
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded.as_bytes())
                .map_err(|error| {
                    TransportError::Rejected(format!("invalid Iroh endpoint ticket: {error}"))
                })?
        } else if value.starts_with('{') {
            value.as_bytes().to_vec()
        } else if let Ok(node_id) = NodeId::parse_hex(value) {
            let public = ::iroh::PublicKey::from_bytes(node_id.as_bytes()).map_err(|error| {
                TransportError::Rejected(format!("invalid Iroh endpoint id: {error}"))
            })?;
            return Ok(Self::new(EndpointAddr::new(public)));
        } else {
            return Err(TransportError::Rejected(
                "unsupported Iroh endpoint ticket format".into(),
            ));
        };
        let address: EndpointAddr = serde_json::from_slice(&json).map_err(|error| {
            TransportError::Rejected(format!("invalid Iroh endpoint ticket payload: {error}"))
        })?;
        Ok(Self::new(address))
    }
}

impl fmt::Display for IrohEndpointTicket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.encode() {
            Ok(encoded) => f.write_str(&encoded),
            Err(_) => Err(fmt::Error),
        }
    }
}

impl FromStr for IrohEndpointTicket {
    type Err = TransportError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse(value)
    }
}

/// One configured relay's current connection state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrohRelayState {
    /// Relay URL.
    pub url: String,
    /// Whether the endpoint currently has an established relay connection.
    pub connected: bool,
    /// Most recent failure, when disconnected.
    pub error: Option<String>,
}

/// Transport-level events emitted by the Iroh adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrohTransportEvent {
    /// A relay connection was established.
    RelayConnected {
        /// Relay URL.
        url: String,
    },
    /// A relay connection failed or was lost.
    RelayDegraded {
        /// Relay URL.
        url: String,
        /// Failure description.
        error: String,
    },
    /// A previously failed relay connection recovered.
    RelayRecovered {
        /// Relay URL.
        url: String,
    },
    /// All configured relays are unavailable; direct connectivity may still
    /// work, or a configured TLS fallback may be used by the runtime.
    FallbackSuggested {
        /// Why fallback is suggested.
        reason: String,
    },
}

/// Snapshot of the adapter's runtime state for status reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrohTransportStatus {
    /// Whether the endpoint is bound and accepting traffic.
    pub ready: bool,
    /// Local node identity (equal to the Iroh endpoint id).
    pub node_id: NodeId,
    /// Current portable endpoint ticket.
    pub ticket: String,
    /// Configured relay mode.
    pub relay_mode: IrohRelayMode,
    /// Configured relay URLs.
    pub relay_urls: Vec<String>,
    /// Current relay connection states.
    pub relays: Vec<IrohRelayState>,
    /// Number of live connections currently tracked by the endpoint.
    pub active_connections: usize,
}

/// Converts a nod node keypair into the Iroh secret key.
///
/// The public key produced by Iroh must match [`NodeKeypair::node_id`].
pub(crate) fn secret_key_from_node_keypair(keypair: &NodeKeypair) -> SecretKey {
    let mut secret = keypair.secret_bytes_for_store();
    let key = SecretKey::from_bytes(&secret);
    secret.fill(0);
    key
}

/// Maps a node keypair to its Iroh endpoint id and verifies byte equality.
pub fn endpoint_id_from_node_keypair(keypair: &NodeKeypair) -> Result<EndpointId, TransportError> {
    let public = ::iroh::PublicKey::from_bytes(keypair.node_id().as_bytes())
        .map_err(|error| TransportError::Rejected(format!("invalid node key: {error}")))?;
    Ok(public)
}

/// Maps a nod node id to an Iroh endpoint id.
pub fn endpoint_id_from_node_id(node_id: &NodeId) -> Result<EndpointId, TransportError> {
    ::iroh::PublicKey::from_bytes(node_id.as_bytes())
        .map_err(|error| TransportError::Rejected(format!("invalid node id: {error}")))
}

/// Maps an Iroh endpoint id to a nod node id.
pub fn node_id_from_endpoint_id(endpoint_id: &EndpointId) -> Result<NodeId, TransportError> {
    NodeId::from_bytes(*endpoint_id.as_bytes())
        .map_err(|error| TransportError::Rejected(format!("invalid endpoint id: {error}")))
}

/// Object-safe adapter for additional Iroh protocol handlers mounted on the
/// same endpoint (for example `iroh-blobs`).
pub trait IrohProtocolHandler: Send + Sync + fmt::Debug {
    /// Handles one incoming connection for this handler's ALPN.
    fn accept(
        &self,
        connection: IrohConnectionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<(), AcceptError>> + Send + '_>>;

    /// Called when the transport shuts down.
    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

/// Wraps any `iroh::protocol::ProtocolHandler` as an [`IrohProtocolHandler`].
#[derive(Debug)]
pub struct ProtocolHandlerAdapter<T: ProtocolHandler>(pub T);

impl<T: ProtocolHandler> IrohProtocolHandler for ProtocolHandlerAdapter<T> {
    fn accept(
        &self,
        connection: IrohConnectionHandle,
    ) -> Pin<Box<dyn Future<Output = Result<(), AcceptError>> + Send + '_>> {
        Box::pin(self.0.accept(connection))
    }

    fn shutdown(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(self.0.shutdown())
    }
}

/// Port selection policy for a bound Iroh endpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IrohPortPolicy {
    /// Bind the configured `port` exactly (`0` keeps its ephemeral meaning).
    /// Never falls back to another port; address-in-use is a typed error.
    #[default]
    Fixed,
    /// Bind an OS-assigned ephemeral UDP port (`0`) while preserving the
    /// configured bind IP/families, relay/discovery, identity and ALPNs.
    /// Used by outbound-only lazy clients.
    Ephemeral,
    /// Try each port in the inclusive range in ascending order and bind the
    /// first free one. Only address-in-use retries the next candidate; other
    /// bind errors fail immediately. Used by short-lived standalone CLI
    /// serving runtimes whose actual endpoint ticket is propagated in-band.
    FirstFreeInRange(PortRange),
}

/// Optional bind-time settings for the Iroh adapter.
#[derive(Debug, Clone, Default)]
pub struct IrohBindOptions {
    /// Additional DER-encoded TLS root certificates trusted when connecting to
    /// configured self-hosted relays (for example a local test relay).
    pub extra_tls_roots: Vec<Vec<u8>>,
    /// Do not bind IP transports; use relays only. Intended for forced-relay
    /// tests and deployments that explicitly disable direct paths.
    pub relay_only: bool,
    /// Override the connect/accept timeout (defaults to 10 seconds).
    pub connect_timeout: Option<Duration>,
    /// Additional ALPNs advertised by the endpoint and dispatched to mounted
    /// protocol handlers (for example `iroh_blobs::ALPN`).
    pub additional_alpns: Vec<Vec<u8>>,
    /// Port selection policy (defaults to [`IrohPortPolicy::Fixed`]).
    pub port_policy: IrohPortPolicy,
}

/// Policy for short-lived standalone serving runtimes: use the configured
/// bounded range when set, otherwise keep the fixed configured port (port `0`
/// retains its ephemeral meaning).
pub fn standalone_serving_port_policy(config: &IrohTransportConfig) -> IrohPortPolicy {
    match config.standalone_port_range {
        Some(range) => IrohPortPolicy::FirstFreeInRange(range),
        None => IrohPortPolicy::Fixed,
    }
}

/// Binds the standalone serving endpoint for a one-shot CLI runtime using
/// [`standalone_serving_port_policy`], logs the chosen policy/port/range
/// (secret-free), and returns the shared transport.
pub async fn bind_standalone_serving_transport(
    config: &NodeConfig,
    keypair: &NodeKeypair,
    additional_alpns: &[Vec<u8>],
) -> Result<Arc<IrohTransport>, TransportError> {
    let iroh_config = &config.transport.iroh;
    let policy = standalone_serving_port_policy(iroh_config);
    let transport = IrohTransport::bind_with_options(
        iroh_config,
        keypair,
        IrohBindOptions {
            additional_alpns: additional_alpns.to_vec(),
            port_policy: policy,
            ..Default::default()
        },
    )
    .await?;
    let bound_ports: Vec<u16> = transport
        .endpoint
        .bound_sockets()
        .into_iter()
        .map(|address| address.port())
        .collect();
    let bound_port = bound_ports.first().copied();
    match policy {
        IrohPortPolicy::FirstFreeInRange(range) => tracing::info!(
            node_id = %transport.node_id.to_hex(),
            policy = "first_free_in_range",
            range_start = range.start,
            range_end = range.end,
            ?bound_port,
            ?bound_ports,
            "bound standalone Iroh serving endpoint"
        ),
        IrohPortPolicy::Fixed if iroh_config.port == 0 => tracing::info!(
            node_id = %transport.node_id.to_hex(),
            policy = "ephemeral",
            ?bound_port,
            ?bound_ports,
            "bound standalone Iroh serving endpoint"
        ),
        _ => tracing::info!(
            node_id = %transport.node_id.to_hex(),
            policy = "fixed",
            configured_port = iroh_config.port,
            ?bound_port,
            ?bound_ports,
            "bound standalone Iroh serving endpoint"
        ),
    }
    Ok(transport)
}

/// Shared registry of additional protocol handlers mounted on one endpoint.
type ProtocolRegistry = Arc<RwLock<HashMap<Vec<u8>, Arc<dyn IrohProtocolHandler>>>>;

/// Cache key for a live connection.
///
/// Outbound connections are cached by their full canonical dial target: the
/// node identity plus the exact advertised address set, with addresses sorted
/// and deduplicated deterministically. Two endpoints that share one node
/// identity (for example a daemon's fixed port and a standalone serving
/// runtime's range port) therefore keep separate connections and a ticket can
/// only reuse a connection established to that same target.
///
/// Accepted inbound connections are cached under a separate identity-only
/// variant. An accepted QUIC connection does not reveal which of the peer's
/// serving endpoints it represents, so it is never eligible for outbound
/// ticket reuse; it still participates in `has_live_connection`,
/// `evict_connection` and `active_connections`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ConnectionCacheKey {
    Dial {
        endpoint_id: EndpointId,
        addresses: Vec<String>,
    },
    Inbound {
        endpoint_id: EndpointId,
    },
}

impl ConnectionCacheKey {
    fn dial(address: &EndpointAddr) -> Self {
        let mut addresses: Vec<String> = address.addrs.iter().map(ToString::to_string).collect();
        addresses.sort();
        addresses.dedup();
        Self::Dial {
            endpoint_id: address.id,
            addresses,
        }
    }

    fn inbound(endpoint_id: EndpointId) -> Self {
        Self::Inbound { endpoint_id }
    }

    fn endpoint_id(&self) -> EndpointId {
        match self {
            Self::Dial { endpoint_id, .. } | Self::Inbound { endpoint_id } => *endpoint_id,
        }
    }
}

/// Maximum number of simultaneously open auxiliary direct-dial endpoints.
const MAX_AUXILIARY_ENDPOINTS: usize = 32;

/// Primary serving-endpoint route state for one peer identity.
///
/// Iroh keeps one remote path set and one selected path per remote
/// EndpointId on a local endpoint. The primary serving endpoint may therefore
/// only dial the canonical target recorded here; any other canonical target
/// for the same identity uses a dedicated direct-only auxiliary endpoint with
/// clean remote state so its ticket address is honoured.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimaryRoute {
    target: ConnectionCacheKey,
    in_flight: usize,
}

/// Reverts a tentative primary-endpoint assignment when a dial fails before
/// establishing a connection; a successful dial commits the assignment.
struct PrimaryDialGuard {
    routes: Arc<Mutex<HashMap<EndpointId, PrimaryRoute>>>,
    endpoint_id: EndpointId,
    target: ConnectionCacheKey,
    active: bool,
}

impl PrimaryDialGuard {
    fn new(
        routes: Arc<Mutex<HashMap<EndpointId, PrimaryRoute>>>,
        endpoint_id: EndpointId,
        target: ConnectionCacheKey,
    ) -> Self {
        Self {
            routes,
            endpoint_id,
            target,
            active: true,
        }
    }

    fn finish(&mut self, remove_if_idle: bool) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Ok(mut routes) = self.routes.lock() {
            if let Some(route) = routes.get_mut(&self.endpoint_id) {
                if route.target == self.target {
                    route.in_flight = route.in_flight.saturating_sub(1);
                    if remove_if_idle && route.in_flight == 0 {
                        routes.remove(&self.endpoint_id);
                    }
                }
            }
        }
    }

    fn commit(mut self) {
        self.finish(false);
    }
}

impl Drop for PrimaryDialGuard {
    fn drop(&mut self) {
        self.finish(true);
    }
}

/// Outbound-only direct-dial endpoint used when a peer identity is already
/// bound to a different dial target on the primary serving endpoint.
///
/// Auxiliary endpoints intentionally have no relay registration, discovery,
/// accept loop, mounted protocol handlers or relay watcher. They only carry
/// outbound QUIC connections to tickets that contain an explicit direct IP
/// address; they never compete with the primary endpoint's identity on relays.
struct AuxiliaryEndpointTemplate {
    secret_key: SecretKey,
    direct_dial_allowed: bool,
}

struct OutboundSelection {
    endpoint: Endpoint,
    aux_lease: Option<AuxLease>,
    primary_guard: Option<PrimaryDialGuard>,
}

struct AuxEndpointState {
    endpoint: Option<Endpoint>,
    live: usize,
    closing: bool,
}

struct AuxEndpoint {
    state: Mutex<AuxEndpointState>,
    close_guard: Arc<tokio::sync::Mutex<()>>,
}

struct AuxLease {
    aux: Arc<AuxEndpoint>,
    released: bool,
}

impl AuxEndpoint {
    fn new(endpoint: Endpoint) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(AuxEndpointState {
                endpoint: Some(endpoint),
                live: 0,
                closing: false,
            }),
            close_guard: Arc::new(tokio::sync::Mutex::new(())),
        })
    }

    fn is_open(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !state.closing && state.endpoint.is_some()
    }

    fn endpoint(&self) -> Option<Endpoint> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closing {
            None
        } else {
            state.endpoint.clone()
        }
    }

    fn acquire(self: &Arc<Self>) -> Option<AuxLease> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closing || state.endpoint.is_none() {
            return None;
        }
        state.live += 1;
        Some(AuxLease {
            aux: self.clone(),
            released: false,
        })
    }

    async fn close(&self) {
        let _guard = self.close_guard.lock().await;
        let endpoint = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closing = true;
            state.endpoint.take()
        };
        if let Some(endpoint) = endpoint {
            endpoint.close().await;
        }
    }

    fn close_in_background(self: &Arc<Self>) {
        let aux = self.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                aux.close().await;
            });
        }
    }
}

impl Drop for AuxEndpoint {
    fn drop(&mut self) {
        let endpoint = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closing = true;
            state.endpoint.take()
        };
        if let Some(endpoint) = endpoint {
            let guard = self.close_guard.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _guard = guard.lock().await;
                    endpoint.close().await;
                });
            }
        }
    }
}

impl AuxLease {
    /// Releases this lease and awaits graceful closure when it was the last
    /// user of the auxiliary endpoint.
    async fn release(mut self) {
        self.released = true;
        let endpoint = {
            let mut state = self
                .aux
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.live = state.live.saturating_sub(1);
            if state.live == 0 && !state.closing {
                state.closing = true;
                state.endpoint.take()
            } else {
                None
            }
        };
        if let Some(endpoint) = endpoint {
            let _guard = self.aux.close_guard.lock().await;
            endpoint.close().await;
        }
    }
}

impl Drop for AuxLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let should_close = {
            let mut state = self
                .aux
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.live = state.live.saturating_sub(1);
            if state.live == 0 && !state.closing {
                state.closing = true;
                true
            } else {
                false
            }
        };
        if should_close {
            self.aux.close_in_background();
        }
    }
}

/// Iroh transport endpoint (listener and client).
pub struct IrohTransport {
    endpoint: Endpoint,
    node_id: NodeId,
    config: IrohTransportConfig,
    alpn: Vec<u8>,
    advertised_alpns: Vec<Vec<u8>>,
    extra_protocols: ProtocolRegistry,
    connect_timeout: Duration,
    closed: Arc<AtomicBool>,
    connection_slots: Arc<Semaphore>,
    max_streams: u32,
    connections: Arc<Mutex<HashMap<ConnectionCacheKey, Weak<IrohConnectionInner>>>>,
    active: Arc<Mutex<Vec<Weak<IrohConnectionInner>>>>,
    primary_routes: Arc<Mutex<HashMap<EndpointId, PrimaryRoute>>>,
    auxiliary_endpoints: Mutex<HashMap<ConnectionCacheKey, Weak<AuxEndpoint>>>,
    auxiliary_template: AuxiliaryEndpointTemplate,
    incoming: tokio::sync::Mutex<mpsc::Receiver<IncomingItem>>,
    incoming_tx: mpsc::Sender<IncomingItem>,
    bidirectional_accept: Arc<AtomicBool>,
    relay_states: Arc<RwLock<Vec<IrohRelayState>>>,
    events: broadcast::Sender<IrohTransportEvent>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    accept_task: Mutex<Option<JoinHandle<()>>>,
}

impl IrohTransport {
    /// Binds an Iroh endpoint for `config` using the node keypair identity.
    pub async fn bind(
        config: &IrohTransportConfig,
        keypair: &NodeKeypair,
    ) -> Result<Arc<Self>, TransportError> {
        Self::bind_with_options(config, keypair, IrohBindOptions::default()).await
    }

    /// Binds an Iroh endpoint with additional adapter options.
    pub async fn bind_with_options(
        config: &IrohTransportConfig,
        keypair: &NodeKeypair,
        options: IrohBindOptions,
    ) -> Result<Arc<Self>, TransportError> {
        config
            .validate()
            .map_err(|error| TransportError::Rejected(error.to_string()))?;
        if !config.enabled {
            return Err(TransportError::Unavailable(
                "transport.iroh is not enabled".into(),
            ));
        }
        if options.relay_only && config.relay_mode == IrohRelayMode::DirectOnly {
            return Err(TransportError::Rejected(
                "relay_only requires a configured or default relay".into(),
            ));
        }

        let expected_id = endpoint_id_from_node_keypair(keypair)?;
        let alpn = config
            .alpn
            .as_deref()
            .unwrap_or(DEFAULT_ALPN)
            .as_bytes()
            .to_vec();
        let mut advertised_alpns = vec![alpn.clone()];
        for extra in &options.additional_alpns {
            if !extra.is_empty() && !advertised_alpns.contains(extra) {
                advertised_alpns.push(extra.clone());
            }
        }
        let extra_protocols: ProtocolRegistry = Arc::new(RwLock::new(HashMap::new()));
        let max_streams = config.max_streams.unwrap_or(DEFAULT_MAX_STREAMS).max(1);
        let max_connections = config
            .max_connections
            .unwrap_or(DEFAULT_MAX_CONNECTIONS)
            .max(1);

        let relay_mode = match config.relay_mode {
            IrohRelayMode::Disabled | IrohRelayMode::DirectOnly => RelayMode::Disabled,
            IrohRelayMode::Default => RelayMode::Default,
            IrohRelayMode::Configured => {
                let map = RelayMap::try_from_iter(config.relay_urls.iter().map(String::as_str))
                    .map_err(|error| {
                        TransportError::Rejected(format!("invalid relay URL: {error}"))
                    })?;
                RelayMode::Custom(map)
            }
        };
        let mut extra_tls_roots = options.extra_tls_roots.clone();
        for path in &config.relay_tls_roots {
            extra_tls_roots.extend(load_certificate_file(path)?);
        }
        let discovery_urls = if config.discovery.enabled {
            config
                .discovery
                .urls
                .iter()
                .map(|raw_url| {
                    url::Url::parse(raw_url).map_err(|error| {
                        TransportError::Rejected(format!(
                            "invalid discovery URL `{raw_url}`: {error}"
                        ))
                    })
                })
                .collect::<Result<Vec<_>, _>>()?
        } else {
            Vec::new()
        };

        let policy = options.port_policy;
        let candidate_ports: Vec<u16> = match policy {
            IrohPortPolicy::Fixed => vec![config.port],
            IrohPortPolicy::Ephemeral => vec![0],
            IrohPortPolicy::FirstFreeInRange(range) => (range.start..=range.end).collect(),
        };
        let mut tried = Vec::new();
        let mut bound = None;
        for port in candidate_ports {
            if matches!(policy, IrohPortPolicy::FirstFreeInRange(_)) {
                tried.push(port);
            }
            match bind_endpoint_once(
                config,
                secret_key_from_node_keypair(keypair),
                &advertised_alpns,
                &relay_mode,
                &extra_tls_roots,
                &discovery_urls,
                options.relay_only,
                port,
                max_streams,
            )
            .await
            {
                Ok((endpoint, bind_addresses)) => {
                    bound = Some((endpoint, bind_addresses));
                    break;
                }
                Err(BindAttemptError::AddressInUse { bind_addresses }) => match policy {
                    IrohPortPolicy::FirstFreeInRange(range) => {
                        tracing::debug!(
                            port,
                            range = %range,
                            "Iroh standalone serving port is already in use; trying the next candidate"
                        );
                    }
                    IrohPortPolicy::Fixed if config.port != 0 => {
                        return Err(TransportError::AddressInUse {
                            address: describe_bind_addresses(&bind_addresses),
                        });
                    }
                    _ => {
                        return Err(TransportError::Unavailable(format!(
                            "cannot bind Iroh endpoint: address {} is already in use",
                            describe_bind_addresses(&bind_addresses)
                        )));
                    }
                },
                Err(BindAttemptError::BindFailed { detail }) => {
                    let message = match policy {
                        IrohPortPolicy::FirstFreeInRange(_) => {
                            format!("cannot bind Iroh endpoint on port {port}: {detail}")
                        }
                        _ => format!("cannot bind Iroh endpoint: {detail}"),
                    };
                    return Err(TransportError::Unavailable(message));
                }
                Err(BindAttemptError::Rejected(error)) => return Err(error),
            }
        }
        let (endpoint, _bind_addresses) = match bound {
            Some(bound) => bound,
            None => {
                return match policy {
                    IrohPortPolicy::FirstFreeInRange(range) => {
                        Err(TransportError::StandalonePortsExhausted {
                            bind_address: describe_bind_ips(config),
                            range,
                            tried,
                        })
                    }
                    _ => Err(TransportError::Unavailable(
                        "cannot bind Iroh endpoint: no candidate port".into(),
                    )),
                };
            }
        };
        if endpoint.id() != expected_id {
            endpoint.close().await;
            return Err(TransportError::Rejected(
                "Iroh endpoint identity does not match node identity".into(),
            ));
        }

        let node_id = node_id_from_endpoint_id(&endpoint.id())?;
        let connect_timeout = options
            .connect_timeout
            .unwrap_or_else(|| Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS));
        let auxiliary_template = AuxiliaryEndpointTemplate {
            secret_key: endpoint.secret_key().clone(),
            direct_dial_allowed: !options.relay_only,
        };
        let (events, _) = broadcast::channel(32);
        let relay_states = Arc::new(RwLock::new(relay_states_from_endpoint(&endpoint)));
        let closed = Arc::new(AtomicBool::new(false));
        let connection_slots = Arc::new(Semaphore::new(max_connections as usize));
        let connections = Arc::new(Mutex::new(HashMap::new()));
        let active = Arc::new(Mutex::new(Vec::new()));
        let primary_routes = Arc::new(Mutex::new(HashMap::new()));
        let (incoming_tx, incoming_rx) = mpsc::channel(DEFAULT_CONNECTION_BUFFER);
        let accept_task = tokio::spawn(spawn_accept_loop(
            endpoint.clone(),
            closed.clone(),
            connection_slots.clone(),
            max_connections,
            max_streams,
            connect_timeout,
            connections.clone(),
            active.clone(),
            incoming_tx.clone(),
            alpn.clone(),
            extra_protocols.clone(),
        ));
        let bidirectional_accept = Arc::new(AtomicBool::new(false));
        let transport = Arc::new(Self {
            endpoint,
            node_id,
            config: config.clone(),
            alpn,
            advertised_alpns,
            extra_protocols,
            connect_timeout,
            closed,
            connection_slots,
            max_streams,
            connections,
            active,
            primary_routes,
            auxiliary_endpoints: Mutex::new(HashMap::new()),
            auxiliary_template,
            incoming: tokio::sync::Mutex::new(incoming_rx),
            incoming_tx,
            bidirectional_accept,
            relay_states: relay_states.clone(),
            events: events.clone(),
            watcher: Mutex::new(None),
            accept_task: Mutex::new(Some(accept_task)),
        });
        let relay_map = match &relay_mode {
            RelayMode::Custom(map) => Some(map.clone()),
            _ => None,
        };
        let watcher_handle = spawn_relay_watcher(
            transport.endpoint.clone(),
            config.relay_mode,
            relay_map,
            relay_states,
            events,
        );
        *transport.watcher.lock().unwrap() = Some(watcher_handle);
        Ok(transport)
    }

    /// The local node identity (same bytes as the Iroh endpoint id).
    pub fn node_id(&self) -> NodeId {
        self.node_id
    }

    /// The current Iroh endpoint address.
    ///
    /// In `configured` relay mode the configured relay URLs are advertised
    /// immediately, before the endpoint's home relay connection is online, so
    /// tickets captured at standalone runtime startup still carry relay
    /// reachability for peers that cannot dial the local direct address.
    pub fn endpoint_addr(&self) -> EndpointAddr {
        let mut address = self.endpoint.addr();
        if self.config.relay_mode == IrohRelayMode::Configured {
            for raw in &self.config.relay_urls {
                if let Ok(url) = RelayUrl::from_str(raw) {
                    address.addrs.insert(TransportAddr::Relay(url));
                }
            }
        }
        address
    }

    /// The current portable endpoint ticket.
    pub fn ticket(&self) -> Result<IrohEndpointTicket, TransportError> {
        Ok(IrohEndpointTicket::new(self.endpoint_addr()))
    }

    /// The ticket as a [`TransportEndpoint`] address string.
    pub fn transport_endpoint(&self) -> Result<TransportEndpoint, TransportError> {
        Ok(TransportEndpoint::new(self.ticket()?.encode()?))
    }

    /// Current relay states.
    pub fn relay_states(&self) -> Vec<IrohRelayState> {
        self.relay_states
            .read()
            .map(|states| states.clone())
            .unwrap_or_default()
    }

    /// Subscribes to relay/fallback events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<IrohTransportEvent> {
        self.events.subscribe()
    }

    /// Whether this transport endpoint has been closed.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.endpoint.is_closed()
    }

    /// Current runtime status.
    pub fn status(&self) -> IrohTransportStatus {
        IrohTransportStatus {
            ready: !self.is_closed(),
            node_id: self.node_id,
            ticket: self
                .ticket()
                .and_then(|ticket| ticket.encode())
                .unwrap_or_default(),
            relay_mode: self.config.relay_mode,
            relay_urls: self.config.relay_urls.clone(),
            relays: self.relay_states(),
            active_connections: self
                .active
                .lock()
                .map(|active| {
                    active
                        .iter()
                        .filter(|weak| weak.upgrade().is_some_and(|inner| !inner.is_closed()))
                        .count()
                })
                .unwrap_or(0),
        }
    }

    /// The configured ALPN bytes.
    pub fn alpn(&self) -> &[u8] {
        &self.alpn
    }

    /// Returns whether any live cached connection for `node_id` is present,
    /// across all dial targets and accepted inbound connections.
    pub fn has_live_connection(&self, node_id: NodeId) -> bool {
        let Ok(endpoint_id) = endpoint_id_from_node_id(&node_id) else {
            return false;
        };
        let Ok(mut cache) = self.connections.lock() else {
            return false;
        };
        cache.retain(|_, weak| weak.upgrade().is_some_and(|inner| !inner.is_closed()));
        cache.keys().any(|key| key.endpoint_id() == endpoint_id)
    }

    /// Returns whether a live cached connection exists for the exact canonical
    /// dial target (identity plus canonical address set) in `address`.
    ///
    /// Callers deciding whether a connect attempt will reuse a cached
    /// connection must use this instead of identity-wide
    /// [`Self::has_live_connection`].
    pub fn has_live_connection_to(&self, address: &EndpointAddr) -> bool {
        let key = ConnectionCacheKey::dial(address);
        self.connection_is_live(&key).is_some()
    }

    /// Closes and evicts every cached connection (for all dial targets and
    /// accepted inbound connections) for `node_id` so the next `connect`
    /// creates a fresh connection (used to recover from a stale reused
    /// connection after the remote endpoint restarted).
    pub fn evict_connection(&self, node_id: NodeId) {
        let Ok(endpoint_id) = endpoint_id_from_node_id(&node_id) else {
            return;
        };
        if let Ok(mut routes) = self.primary_routes.lock() {
            routes.remove(&endpoint_id);
        }
        let removed = {
            let Ok(mut cache) = self.connections.lock() else {
                return;
            };
            let keys: Vec<ConnectionCacheKey> = cache
                .keys()
                .filter(|key| key.endpoint_id() == endpoint_id)
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| cache.remove(&key))
                .filter_map(|weak| weak.upgrade())
                .collect::<Vec<_>>()
        };
        let auxiliaries = self.take_auxiliary_endpoints(|key| key.endpoint_id() == endpoint_id);
        for inner in removed {
            inner.close_sync();
        }
        for aux in auxiliaries {
            aux.close_in_background();
        }
    }

    /// Closes and evicts only the cached connection and auxiliary endpoint
    /// for the exact canonical dial target in `address`. Other targets and
    /// accepted inbound connections for the same node identity stay usable.
    pub fn evict_connection_to(&self, address: &EndpointAddr) {
        let key = ConnectionCacheKey::dial(address);
        let endpoint_id = key.endpoint_id();
        let removed = self
            .connections
            .lock()
            .ok()
            .and_then(|mut cache| cache.remove(&key))
            .and_then(|weak| weak.upgrade());
        if let Ok(mut routes) = self.primary_routes.lock() {
            let is_primary_target = routes
                .get(&endpoint_id)
                .is_some_and(|route| route.target == key);
            if is_primary_target {
                routes.remove(&endpoint_id);
            }
        }
        let aux = self.take_auxiliary_endpoint(&key);
        if let Some(inner) = removed {
            inner.close_sync();
        }
        if let Some(aux) = aux {
            aux.close_in_background();
        }
    }

    fn take_auxiliary_endpoint(&self, target: &ConnectionCacheKey) -> Option<Arc<AuxEndpoint>> {
        self.auxiliary_endpoints
            .lock()
            .ok()
            .and_then(|mut map| map.remove(target))
            .and_then(|weak| weak.upgrade())
    }

    fn take_auxiliary_endpoints(
        &self,
        predicate: impl Fn(&ConnectionCacheKey) -> bool,
    ) -> Vec<Arc<AuxEndpoint>> {
        let Ok(mut map) = self.auxiliary_endpoints.lock() else {
            return Vec::new();
        };
        let keys: Vec<ConnectionCacheKey> =
            map.keys().filter(|key| predicate(key)).cloned().collect();
        keys.into_iter()
            .filter_map(|key| map.remove(&key))
            .filter_map(|weak| weak.upgrade())
            .collect()
    }

    /// The underlying Iroh endpoint (shared by mounted protocols such as
    /// `iroh-blobs`).
    pub fn endpoint(&self) -> Endpoint {
        self.endpoint.clone()
    }

    /// Mounts an additional protocol handler for an ALPN advertised at bind
    /// time through [`IrohBindOptions::additional_alpns`].
    pub fn register_protocol(
        &self,
        alpn: Vec<u8>,
        handler: Arc<dyn IrohProtocolHandler>,
    ) -> Result<(), TransportError> {
        if self.closed.load(Ordering::SeqCst) || self.endpoint.is_closed() {
            return Err(TransportError::Closed);
        }
        if !self.advertised_alpns.contains(&alpn) {
            return Err(TransportError::Rejected(format!(
                "ALPN {} was not advertised when the Iroh endpoint was bound",
                String::from_utf8_lossy(&alpn)
            )));
        }
        let mut protocols = self
            .extra_protocols
            .write()
            .map_err(|_| TransportError::Unavailable("protocol registry poisoned".into()))?;
        protocols.insert(alpn, handler);
        Ok(())
    }

    /// Waits until at least one configured relay is connected.
    pub async fn wait_online(&self, timeout: Duration) -> Result<(), TransportError> {
        tokio::time::timeout(timeout, self.endpoint.online())
            .await
            .map_err(|_| TransportError::Timeout)
    }

    /// Notifies the endpoint of a potential network change, triggering a fresh
    /// relay/path report (used for failover and NAT rebinding).
    pub async fn notify_network_change(&self) {
        self.endpoint.network_change().await;
        let auxiliaries = self
            .auxiliary_endpoints
            .lock()
            .map(|map| {
                map.values()
                    .filter_map(Weak::upgrade)
                    .filter_map(|aux| aux.endpoint())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for endpoint in auxiliaries {
            endpoint.network_change().await;
        }
    }

    fn connection_is_live(&self, key: &ConnectionCacheKey) -> Option<Arc<IrohConnectionInner>> {
        let mut cache = self.connections.lock().ok()?;
        let weak = cache.get(key)?;
        let inner = weak.upgrade()?;
        if inner.is_closed() {
            cache.remove(key);
            return None;
        }
        Some(inner)
    }

    fn register_connection(&self, key: ConnectionCacheKey, inner: Arc<IrohConnectionInner>) {
        register_connection_shared(&self.connections, &self.active, key, inner);
    }

    async fn enqueue_outbound_for_server(&self, inner: &Arc<IrohConnectionInner>) {
        if !self.bidirectional_accept.load(Ordering::SeqCst) {
            return;
        }
        if inner.server_enqueued.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self
            .incoming_tx
            .send(IncomingItem::Connection(Box::new(IrohConnection {
                inner: inner.clone(),
            })))
            .await;
    }

    /// Whether the primary serving endpoint's remote path state is compatible
    /// with dialling `target`. Any known path address outside the target's
    /// advertised address set could be selected instead of the requested
    /// target, so such a target needs a dedicated direct-only endpoint.
    async fn primary_remote_state_allows(
        &self,
        target: &ConnectionCacheKey,
        endpoint_id: &EndpointId,
    ) -> bool {
        let ConnectionCacheKey::Dial { addresses, .. } = target else {
            return false;
        };
        let Some(info) = self.endpoint.remote_info(*endpoint_id).await else {
            return true;
        };
        let compatible = info.addrs().all(|entry| {
            addresses
                .iter()
                .any(|known| known == &entry.addr().to_string())
        });
        compatible
    }

    async fn acquire_auxiliary_endpoint(
        &self,
        target: &ConnectionCacheKey,
        address: &EndpointAddr,
    ) -> Result<(Arc<AuxEndpoint>, AuxLease), TransportError> {
        if address.ip_addrs().next().is_none() {
            return Err(TransportError::Unavailable(format!(
                "node {} ticket has no direct address; a conflicting target for the same node identity requires a direct-only auxiliary endpoint, while relay-only targets require one shared serving endpoint",
                address.id
            )));
        }
        if !self.auxiliary_template.direct_dial_allowed {
            return Err(TransportError::Unavailable(
                "relay_only transport cannot open a direct-only auxiliary endpoint for a conflicting same-node-id target"
                    .into(),
            ));
        }
        loop {
            {
                let mut map = self.auxiliary_endpoints.lock().map_err(|_| {
                    TransportError::Unavailable("auxiliary endpoint state poisoned".into())
                })?;
                prune_auxiliary_endpoints(&mut map);
                if let Some(aux) = map.get(target).and_then(Weak::upgrade) {
                    if let Some(lease) = aux.acquire() {
                        return Ok((aux, lease));
                    }
                    map.remove(target);
                }
            }
            if self.closed.load(Ordering::SeqCst) || self.endpoint.is_closed() {
                return Err(TransportError::Closed);
            }
            let template = &self.auxiliary_template;
            let (endpoint, _) = bind_endpoint_once(
                &self.config,
                template.secret_key.clone(),
                &self.advertised_alpns,
                &RelayMode::Disabled,
                &[],
                &[],
                false,
                0,
                self.max_streams,
            )
            .await
            .map_err(map_auxiliary_bind_error)?;
            if endpoint.id() != self.endpoint.id() {
                endpoint.close().await;
                return Err(TransportError::Rejected(
                    "auxiliary Iroh endpoint identity does not match node identity".into(),
                ));
            }
            let fresh = AuxEndpoint::new(endpoint);
            let mut retry = false;
            let mut limit_reached = false;
            {
                let mut map = self.auxiliary_endpoints.lock().map_err(|_| {
                    TransportError::Unavailable("auxiliary endpoint state poisoned".into())
                })?;
                prune_auxiliary_endpoints(&mut map);
                let existing_open = map
                    .get(target)
                    .and_then(Weak::upgrade)
                    .is_some_and(|aux| aux.is_open());
                let live = map
                    .values()
                    .filter_map(Weak::upgrade)
                    .filter(|aux| aux.is_open())
                    .count();
                if existing_open {
                    retry = true;
                } else if live >= MAX_AUXILIARY_ENDPOINTS {
                    limit_reached = true;
                } else {
                    map.insert(target.clone(), Arc::downgrade(&fresh));
                }
            }
            if retry {
                fresh.close().await;
                continue;
            }
            if limit_reached {
                fresh.close().await;
                return Err(TransportError::Unavailable(format!(
                    "auxiliary Iroh endpoint limit reached (max {MAX_AUXILIARY_ENDPOINTS})"
                )));
            }
            if let Some(lease) = fresh.acquire() {
                return Ok((fresh, lease));
            }
            fresh.close().await;
        }
    }

    /// Picks the endpoint for an outbound connection to `target`.
    ///
    /// The primary endpoint is preferred for the first canonical target of a
    /// peer identity, and also for targets whose addresses cover all paths
    /// the primary endpoint already knows (for example a bidirectional peer
    /// that dialled us from its own serving endpoint). A different canonical
    /// target gets a dedicated direct-only auxiliary endpoint so its ticket
    /// address is honoured without registering a second endpoint on relays.
    async fn outbound_endpoint(
        &self,
        target: &ConnectionCacheKey,
        address: &EndpointAddr,
    ) -> Result<OutboundSelection, TransportError> {
        let ConnectionCacheKey::Dial { endpoint_id, .. } = target else {
            return Err(TransportError::Rejected(
                "outbound Iroh connect requires a dial target".into(),
            ));
        };
        let (primary_guard, check_remote_state) = {
            let mut routes = self
                .primary_routes
                .lock()
                .map_err(|_| TransportError::Unavailable("outbound route state poisoned".into()))?;
            match routes.get_mut(endpoint_id) {
                Some(route) if route.target == *target => {
                    // The primary endpoint already committed to this exact
                    // canonical target; extra paths learned from that
                    // connection (for example NAT-observed addresses) must not
                    // move an established route to a direct-only auxiliary.
                    route.in_flight = route.in_flight.saturating_add(1);
                    return Ok(OutboundSelection {
                        endpoint: self.endpoint.clone(),
                        aux_lease: None,
                        primary_guard: Some(PrimaryDialGuard::new(
                            self.primary_routes.clone(),
                            *endpoint_id,
                            target.clone(),
                        )),
                    });
                }
                Some(route)
                    if !dial_target_has_ip_addresses(target)
                        && !dial_target_has_ip_addresses(&route.target) =>
                {
                    // Relay-only tickets for an identity already used through
                    // relays (for example a changed/failed home relay) are a
                    // single-endpoint fallback on the primary endpoint. Never
                    // create a second relay-registering endpoint.
                    return Ok(OutboundSelection {
                        endpoint: self.endpoint.clone(),
                        aux_lease: None,
                        primary_guard: None,
                    });
                }
                Some(_) => (None, false),
                None => {
                    routes.insert(
                        *endpoint_id,
                        PrimaryRoute {
                            target: target.clone(),
                            in_flight: 1,
                        },
                    );
                    (
                        Some(PrimaryDialGuard::new(
                            self.primary_routes.clone(),
                            *endpoint_id,
                            target.clone(),
                        )),
                        true,
                    )
                }
            }
        };
        if let Some(guard) = primary_guard {
            if !check_remote_state || self.primary_remote_state_allows(target, endpoint_id).await {
                return Ok(OutboundSelection {
                    endpoint: self.endpoint.clone(),
                    aux_lease: None,
                    primary_guard: Some(guard),
                });
            }
            drop(guard);
        }
        let (aux, lease) = self.acquire_auxiliary_endpoint(target, address).await?;
        let endpoint = aux.endpoint().ok_or(TransportError::Closed)?;
        Ok(OutboundSelection {
            endpoint,
            aux_lease: Some(lease),
            primary_guard: None,
        })
    }
}

fn dial_target_has_ip_addresses(target: &ConnectionCacheKey) -> bool {
    matches!(
        target,
        ConnectionCacheKey::Dial { addresses, .. }
            if addresses.iter().any(|address| address.starts_with("ip:"))
    )
}

fn prune_auxiliary_endpoints(map: &mut HashMap<ConnectionCacheKey, Weak<AuxEndpoint>>) {
    map.retain(|_, weak| weak.upgrade().is_some());
}

fn map_auxiliary_bind_error(error: BindAttemptError) -> TransportError {
    match error {
        BindAttemptError::Rejected(error) => error,
        BindAttemptError::AddressInUse { bind_addresses } => TransportError::Unavailable(format!(
            "cannot bind auxiliary direct-only Iroh endpoint: address {} is already in use",
            describe_bind_addresses(&bind_addresses)
        )),
        BindAttemptError::BindFailed { detail } => TransportError::Unavailable(format!(
            "cannot bind auxiliary direct-only Iroh endpoint: {detail}"
        )),
    }
}

enum BindAttemptError {
    AddressInUse { bind_addresses: Vec<SocketAddr> },
    BindFailed { detail: String },
    Rejected(TransportError),
}

#[allow(clippy::too_many_arguments)]
async fn bind_endpoint_once(
    config: &IrohTransportConfig,
    secret_key: SecretKey,
    advertised_alpns: &[Vec<u8>],
    relay_mode: &RelayMode,
    extra_tls_roots: &[Vec<u8>],
    discovery_urls: &[url::Url],
    relay_only: bool,
    port: u16,
    max_streams: u32,
) -> Result<(Endpoint, Vec<SocketAddr>), BindAttemptError> {
    let mut transport_builder = QuicTransportConfig::builder()
        .max_concurrent_bidi_streams(VarInt::from_u32(max_streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .stream_receive_window(VarInt::from_u32(256 * 1024))
        .receive_window(VarInt::from_u32(2 * 1024 * 1024));
    let idle_secs = config
        .idle_timeout_secs
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECS)
        .max(1);
    let idle = IdleTimeout::try_from(Duration::from_secs(idle_secs)).map_err(|error| {
        BindAttemptError::Rejected(TransportError::Rejected(format!(
            "invalid idle timeout: {error}"
        )))
    })?;
    transport_builder = transport_builder.max_idle_timeout(Some(idle));
    let keepalive_secs = effective_keepalive_interval_secs(config);
    transport_builder = transport_builder.keep_alive_interval(Duration::from_secs(keepalive_secs));

    let mut builder = Endpoint::builder(presets::Minimal)
        .secret_key(secret_key)
        .alpns(advertised_alpns.to_vec())
        .clear_address_lookup()
        .relay_mode(relay_mode.clone())
        .transport_config(transport_builder.build())
        .clear_ip_transports();

    if !extra_tls_roots.is_empty() {
        let roots = extra_tls_roots
            .iter()
            .map(|der| rustls::pki_types::CertificateDer::from(der.clone()))
            .collect::<Vec<_>>();
        builder =
            builder.ca_tls_config(::iroh::tls::CaTlsConfig::embedded().with_extra_roots(roots));
    }
    for url in discovery_urls {
        builder = builder.address_lookup(PkarrResolver::builder(url.clone()));
    }

    let mut bind_addresses = Vec::new();
    if !relay_only {
        if let Some(bind_addr) = &config.bind_addr {
            let ip: IpAddr = bind_addr.parse().map_err(|_| {
                BindAttemptError::Rejected(TransportError::Rejected(format!(
                    "invalid bind address `{bind_addr}`"
                )))
            })?;
            let address = SocketAddr::new(ip, port);
            builder = builder.bind_addr(address).map_err(|error| {
                BindAttemptError::Rejected(TransportError::Rejected(format!(
                    "invalid bind address: {error}"
                )))
            })?;
            bind_addresses.push(address);
        } else {
            if config.ipv4 {
                let address = SocketAddr::from(([0, 0, 0, 0], port));
                builder = builder.bind_addr(address).map_err(|error| {
                    BindAttemptError::Rejected(TransportError::Rejected(format!(
                        "invalid IPv4 bind address: {error}"
                    )))
                })?;
                bind_addresses.push(address);
            }
            if config.ipv6 {
                let address = SocketAddr::from(([0u16; 8], port));
                builder = builder.bind_addr(address).map_err(|error| {
                    BindAttemptError::Rejected(TransportError::Rejected(format!(
                        "invalid IPv6 bind address: {error}"
                    )))
                })?;
                bind_addresses.push(address);
            }
        }
    }

    let endpoint = builder.bind().await.map_err(|error| {
        if bind_error_is_address_in_use(&error) {
            BindAttemptError::AddressInUse {
                bind_addresses: bind_addresses.clone(),
            }
        } else {
            BindAttemptError::BindFailed {
                detail: format!("{error:#}"),
            }
        }
    })?;
    Ok((endpoint, bind_addresses))
}

fn bind_error_is_address_in_use(error: &::iroh::endpoint::BindError) -> bool {
    match error {
        ::iroh::endpoint::BindError::Sockets { source, .. } => {
            source.kind() == std::io::ErrorKind::AddrInUse
        }
        _ => false,
    }
}

fn describe_bind_addresses(addresses: &[SocketAddr]) -> String {
    if addresses.is_empty() {
        "configured Iroh endpoint".to_string()
    } else {
        addresses
            .iter()
            .map(|address| address.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn describe_bind_ips(config: &IrohTransportConfig) -> String {
    if let Some(bind_addr) = &config.bind_addr {
        return bind_addr.clone();
    }
    match (config.ipv4, config.ipv6) {
        (true, true) => "0.0.0.0 and [::]".to_string(),
        (true, false) => "0.0.0.0".to_string(),
        (false, true) => "[::]".to_string(),
        (false, false) => "configured Iroh endpoint".to_string(),
    }
}

fn register_connection_shared(
    connections: &Arc<Mutex<HashMap<ConnectionCacheKey, Weak<IrohConnectionInner>>>>,
    active: &Arc<Mutex<Vec<Weak<IrohConnectionInner>>>>,
    key: ConnectionCacheKey,
    inner: Arc<IrohConnectionInner>,
) {
    if let Ok(mut cache) = connections.lock() {
        cache.insert(key, Arc::downgrade(&inner));
    }
    if let Ok(mut active) = active.lock() {
        active.retain(|weak| weak.upgrade().is_some());
        active.push(Arc::downgrade(&inner));
    }
}

enum IncomingItem {
    Connection(Box<dyn ConnectionPort>),
    Error(TransportError),
}

#[allow(clippy::too_many_arguments)]
async fn spawn_accept_loop(
    endpoint: Endpoint,
    closed: Arc<AtomicBool>,
    connection_slots: Arc<Semaphore>,
    max_connections: u32,
    max_streams: u32,
    connect_timeout: Duration,
    connections: Arc<Mutex<HashMap<ConnectionCacheKey, Weak<IrohConnectionInner>>>>,
    active: Arc<Mutex<Vec<Weak<IrohConnectionInner>>>>,
    incoming_tx: mpsc::Sender<IncomingItem>,
    node_alpn: Vec<u8>,
    extra_protocols: ProtocolRegistry,
) {
    while !closed.load(Ordering::SeqCst) {
        let Some(incoming) = endpoint.accept().await else {
            break;
        };
        let permit = match connection_slots.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                incoming.refuse();
                tracing::warn!(
                    max_connections,
                    "Iroh connection refused: connection limit reached"
                );
                let error = TransportError::Rejected(format!(
                    "connection limit reached (max {max_connections})"
                ));
                if incoming_tx.send(IncomingItem::Error(error)).await.is_err() {
                    break;
                }
                continue;
            }
        };
        let connection = match tokio::time::timeout(connect_timeout, incoming).await {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                tracing::debug!(%error, "Iroh incoming handshake failed");
                let error = TransportError::Rejected(format!("incoming handshake failed: {error}"));
                if incoming_tx.send(IncomingItem::Error(error)).await.is_err() {
                    break;
                }
                continue;
            }
            Err(_) => {
                tracing::debug!("Iroh incoming handshake timed out");
                if incoming_tx
                    .send(IncomingItem::Error(TransportError::Timeout))
                    .await
                    .is_err()
                {
                    break;
                }
                continue;
            }
        };
        if closed.load(Ordering::SeqCst) {
            connection.close(VarInt::from_u32(0), b"nod transport closed");
            break;
        }
        let remote = connection.remote_id();
        let negotiated_alpn = connection.alpn().to_vec();
        if negotiated_alpn != node_alpn {
            let handler = extra_protocols
                .read()
                .ok()
                .and_then(|protocols| protocols.get(&negotiated_alpn).cloned());
            if let Some(handler) = handler {
                tokio::spawn(async move {
                    if let Err(error) = handler.accept(connection).await {
                        tracing::debug!(%error, "Iroh protocol handler failed");
                    }
                    drop(permit);
                });
                continue;
            }
            connection.close(VarInt::from_u32(0), b"unsupported ALPN");
            continue;
        }
        let inner = Arc::new(IrohConnectionInner::new(
            connection,
            max_streams,
            Some(permit),
            None,
        ));
        inner.server_enqueued.store(true, Ordering::SeqCst);
        register_connection_shared(
            &connections,
            &active,
            ConnectionCacheKey::inbound(remote),
            inner.clone(),
        );
        if incoming_tx
            .send(IncomingItem::Connection(Box::new(IrohConnection { inner })))
            .await
            .is_err()
        {
            break;
        }
    }
}

#[async_trait]
impl TransportPort for IrohTransport {
    async fn connect(
        &self,
        endpoint: &TransportEndpoint,
    ) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) || self.endpoint.is_closed() {
            return Err(TransportError::Closed);
        }
        let ticket = IrohEndpointTicket::parse(&endpoint.address)?;
        let address = ticket.endpoint_addr().clone();
        let dial_target = ConnectionCacheKey::dial(&address);

        if let Some(inner) = self.connection_is_live(&dial_target) {
            self.enqueue_outbound_for_server(&inner).await;
            return Ok(Box::new(IrohConnection { inner }));
        }

        let permit = self
            .connection_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| {
                TransportError::Rejected(format!(
                    "connection limit reached (max {})",
                    self.config
                        .max_connections
                        .unwrap_or(DEFAULT_MAX_CONNECTIONS)
                ))
            })?;

        let OutboundSelection {
            endpoint: outbound_endpoint,
            aux_lease,
            primary_guard,
        } = self.outbound_endpoint(&dial_target, &address).await?;
        let dial = tokio::time::timeout(
            self.connect_timeout,
            outbound_endpoint.connect(address, &self.alpn),
        )
        .await;
        let connection = match dial {
            Ok(Ok(connection)) => connection,
            Ok(Err(error)) => {
                if let Some(lease) = aux_lease {
                    lease.release().await;
                }
                return Err(map_connect_error(error));
            }
            Err(_) => {
                if let Some(lease) = aux_lease {
                    lease.release().await;
                }
                return Err(TransportError::Timeout);
            }
        };
        if let Some(guard) = primary_guard {
            guard.commit();
        }

        let inner = Arc::new(IrohConnectionInner::new(
            connection,
            self.max_streams,
            Some(permit),
            aux_lease,
        ));
        if let Some(existing) = self.connection_is_live(&dial_target) {
            inner.close_sync();
            return Ok(Box::new(IrohConnection { inner: existing }));
        }
        self.register_connection(dial_target, inner.clone());
        self.enqueue_outbound_for_server(&inner).await;
        Ok(Box::new(IrohConnection { inner }))
    }

    fn enable_bidirectional_accept(&self) {
        self.bidirectional_accept.store(true, Ordering::SeqCst);
    }

    async fn accept(&self) -> Result<Box<dyn ConnectionPort>, TransportError> {
        if self.closed.load(Ordering::SeqCst) || self.endpoint.is_closed() {
            return Err(TransportError::Closed);
        }
        let mut incoming = self.incoming.lock().await;
        match incoming.recv().await.ok_or(TransportError::Closed)? {
            IncomingItem::Connection(connection) => Ok(connection),
            IncomingItem::Error(error) => Err(error),
        }
    }

    async fn close(&self) -> Result<(), TransportError> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let active: Vec<Arc<IrohConnectionInner>> = self
            .active
            .lock()
            .map(|mut list| {
                list.drain(..)
                    .filter_map(|weak| weak.upgrade())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for connection in active {
            connection.close_sync();
        }
        if let Ok(mut cache) = self.connections.lock() {
            cache.clear();
        }
        if let Ok(mut watcher) = self.watcher.lock() {
            if let Some(handle) = watcher.take() {
                handle.abort();
            }
        }
        if let Ok(mut accept_task) = self.accept_task.lock() {
            if let Some(handle) = accept_task.take() {
                handle.abort();
            }
        }
        if let Ok(mut routes) = self.primary_routes.lock() {
            routes.clear();
        }
        let auxiliaries: Vec<Arc<AuxEndpoint>> = self
            .auxiliary_endpoints
            .lock()
            .map(|mut map| map.drain().filter_map(|(_, weak)| weak.upgrade()).collect())
            .unwrap_or_default();
        for aux in auxiliaries {
            aux.close().await;
        }
        self.endpoint.close().await;
        Ok(())
    }
}

fn map_connect_error(error: ::iroh::endpoint::ConnectError) -> TransportError {
    use ::iroh::endpoint::ConnectError;
    match error {
        ConnectError::Connect { source, .. } => map_connect_with_opts_error(source),
        ConnectError::Connecting { source, .. } => map_connecting_error(source),
        ConnectError::Connection { source, .. } => map_connection_error(source),
        _ => TransportError::Unavailable(error.to_string()),
    }
}

fn map_connect_with_opts_error(error: ::iroh::endpoint::ConnectWithOptsError) -> TransportError {
    use ::iroh::endpoint::ConnectWithOptsError;
    match error {
        ConnectWithOptsError::EndpointClosed { .. } => TransportError::Closed,
        ConnectWithOptsError::NoAddress { .. } => {
            TransportError::Unavailable("no addressing information for peer".into())
        }
        ConnectWithOptsError::InvalidAlpn { .. } => TransportError::Rejected("invalid ALPN".into()),
        ConnectWithOptsError::SelfConnect { .. } => {
            TransportError::Rejected("cannot connect to self".into())
        }
        ConnectWithOptsError::LocallyRejected { .. } => {
            TransportError::Rejected("connection rejected locally".into())
        }
        other => TransportError::Unavailable(other.to_string()),
    }
}

fn map_connecting_error(error: ::iroh::endpoint::ConnectingError) -> TransportError {
    use ::iroh::endpoint::ConnectingError;
    match error {
        ConnectingError::LocallyRejected { .. } => {
            TransportError::Rejected("connection rejected locally".into())
        }
        ConnectingError::ConnectionError { source, .. } => map_connection_error(source),
        other => TransportError::Unavailable(other.to_string()),
    }
}

fn map_connection_error(error: IrohConnectionError) -> TransportError {
    use ::iroh::endpoint::ConnectionError;
    match error {
        ConnectionError::TimedOut => TransportError::Timeout,
        ConnectionError::LocallyClosed | ConnectionError::ApplicationClosed(_) => {
            TransportError::Closed
        }
        ConnectionError::ConnectionClosed(_) | ConnectionError::Reset => TransportError::Closed,
        ConnectionError::TransportError(_) | ConnectionError::VersionMismatch => {
            TransportError::Io(error.to_string())
        }
        other => TransportError::Unavailable(other.to_string()),
    }
}

struct IrohConnectionInner {
    connection: IrohConnectionHandle,
    stream_slots: Arc<Semaphore>,
    max_streams: u32,
    closed: AtomicBool,
    server_enqueued: AtomicBool,
    permit: Mutex<Option<OwnedSemaphorePermit>>,
    aux_lease: Mutex<Option<AuxLease>>,
}

impl IrohConnectionInner {
    fn new(
        connection: IrohConnectionHandle,
        max_streams: u32,
        permit: Option<OwnedSemaphorePermit>,
        aux_lease: Option<AuxLease>,
    ) -> Self {
        Self {
            connection,
            stream_slots: Arc::new(Semaphore::new(max_streams as usize)),
            max_streams,
            closed: AtomicBool::new(false),
            server_enqueued: AtomicBool::new(false),
            permit: Mutex::new(permit),
            aux_lease: Mutex::new(aux_lease),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.connection.close_reason().is_some()
    }

    fn active_streams(&self) -> usize {
        (self.max_streams as usize).saturating_sub(self.stream_slots.available_permits())
    }

    fn take_aux_lease(&self) -> Option<AuxLease> {
        self.aux_lease.lock().ok().and_then(|mut slot| slot.take())
    }

    fn close_sync(&self) {
        let aux_lease = self.take_aux_lease();
        if !self.closed.swap(true, Ordering::SeqCst) {
            self.connection
                .close(VarInt::from_u32(0), b"nod transport closed");
            if let Ok(mut permit) = self.permit.lock() {
                permit.take();
            }
        }
        drop(aux_lease);
    }

    fn acquire_stream_slot(&self) -> Result<OwnedSemaphorePermit, TransportError> {
        self.stream_slots.clone().try_acquire_owned().map_err(|_| {
            TransportError::Rejected(format!("stream limit reached (max {})", self.max_streams))
        })
    }
}

impl Drop for IrohConnectionInner {
    fn drop(&mut self) {
        self.close_sync();
    }
}

struct IrohConnection {
    inner: Arc<IrohConnectionInner>,
}

#[async_trait]
impl ConnectionPort for IrohConnection {
    async fn open_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.inner.is_closed() {
            return Err(TransportError::Closed);
        }
        let permit = self.inner.acquire_stream_slot()?;
        let (mut send, recv) = tokio::time::timeout(
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            self.inner.connection.open_bi(),
        )
        .await
        .map_err(|_| TransportError::Timeout)?
        .map_err(map_connection_error)?;

        send.write_all(STREAM_PREFACE)
            .await
            .map_err(map_write_error)?;

        let stream = start_stream(self.inner.clone(), send, recv, Some(permit));
        Ok(Box::new(stream))
    }

    async fn accept_stream(&self) -> Result<Box<dyn StreamPort>, TransportError> {
        if self.inner.is_closed() {
            return Err(TransportError::Closed);
        }
        // A live connection may legitimately stay idle between streams; waiting
        // for the next peer-initiated stream must not tear down the connection
        // accept loop after an arbitrary idle interval. Shutdown cancels the
        // caller's accept future via the connection task's shutdown signal.
        let (send, mut recv) = self
            .inner
            .connection
            .accept_bi()
            .await
            .map_err(map_connection_error)?;

        let mut preface = [0u8; STREAM_PREFACE.len()];
        match tokio::time::timeout(
            Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            recv.read_exact(&mut preface),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                return Err(TransportError::Closed);
            }
            Err(_) => return Err(TransportError::Timeout),
        }
        if preface.as_slice() != STREAM_PREFACE {
            let _ = recv.stop(VarInt::from_u32(1));
            return Err(TransportError::Rejected("invalid stream preface".into()));
        }
        let permit = self.inner.acquire_stream_slot()?;
        Ok(Box::new(start_stream(
            self.inner.clone(),
            send,
            recv,
            Some(permit),
        )))
    }

    async fn close(&self) -> Result<(), TransportError> {
        let aux_lease = self.inner.take_aux_lease();
        self.inner.close_sync();
        if let Some(lease) = aux_lease {
            lease.release().await;
        }
        Ok(())
    }

    fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    fn active_streams(&self) -> usize {
        self.inner.active_streams()
    }

    fn peer_identity(&self) -> Option<NodeId> {
        node_id_from_endpoint_id(&self.inner.connection.remote_id()).ok()
    }
}

enum StreamCommand {
    Frame(Vec<u8>),
    Close(oneshot::Sender<()>),
}

struct IrohStream {
    _connection: Arc<IrohConnectionInner>,
    outbound: Option<mpsc::Sender<StreamCommand>>,
    incoming: mpsc::Receiver<Result<Vec<u8>, TransportError>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    permit: Option<OwnedSemaphorePermit>,
    closed: bool,
}

fn start_stream(
    connection: Arc<IrohConnectionInner>,
    send: IrohSendStream,
    recv: IrohRecvStream,
    permit: Option<OwnedSemaphorePermit>,
) -> IrohStream {
    let (outbound_tx, outbound_rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
    let (incoming_tx, incoming_rx) = mpsc::channel(DEFAULT_STREAM_BUFFER);
    let writer = tokio::spawn(stream_writer(send, outbound_rx));
    let reader = tokio::spawn(stream_reader(recv, incoming_tx));
    IrohStream {
        _connection: connection,
        outbound: Some(outbound_tx),
        incoming: incoming_rx,
        writer: Some(writer),
        reader: Some(reader),
        permit,
        closed: false,
    }
}

async fn stream_writer(mut send: IrohSendStream, mut receiver: mpsc::Receiver<StreamCommand>) {
    let mut aborted = false;
    loop {
        let Some(command) = receiver.recv().await else {
            break;
        };
        match command {
            StreamCommand::Frame(payload) => {
                let write = tokio::time::timeout(STREAM_WRITE_TIMEOUT, async {
                    let len = (payload.len() as u32).to_be_bytes();
                    send.write_all(&len).await?;
                    send.write_all(&payload).await?;
                    Ok::<(), ::iroh::endpoint::WriteError>(())
                })
                .await;
                if !matches!(write, Ok(Ok(()))) {
                    aborted = true;
                    break;
                }
            }
            StreamCommand::Close(ack) => {
                let _ = tokio::time::timeout(STREAM_WRITE_TIMEOUT, async {
                    let _ = send.finish();
                })
                .await;
                let _ = ack.send(());
                return;
            }
        }
    }
    if !aborted {
        let _ = send.finish();
    }
}

async fn stream_reader(
    mut recv: IrohRecvStream,
    sender: mpsc::Sender<Result<Vec<u8>, TransportError>>,
) {
    loop {
        let mut header = [0u8; 4];
        match recv.read_exact(&mut header).await {
            Ok(()) => {}
            Err(IrohReadExactError::FinishedEarly(0)) => break,
            Err(IrohReadExactError::FinishedEarly(_)) => {
                let _ = sender
                    .send(Err(TransportError::Io("truncated frame header".into())))
                    .await;
                break;
            }
            Err(IrohReadExactError::ReadError(IrohReadError::ConnectionLost(_))) => break,
            Err(IrohReadExactError::ReadError(IrohReadError::ClosedStream)) => break,
            Err(IrohReadExactError::ReadError(IrohReadError::Reset(_))) => break,
            Err(error) => {
                let _ = sender
                    .send(Err(TransportError::Io(error.to_string())))
                    .await;
                break;
            }
        }
        let len = u32::from_be_bytes(header) as usize;
        if len > MAX_TRANSPORT_FRAME_BYTES {
            let _ = sender
                .send(Err(TransportError::FrameTooLarge {
                    limit: MAX_TRANSPORT_FRAME_BYTES,
                }))
                .await;
            let _ = recv.stop(VarInt::from_u32(1));
            break;
        }
        let mut payload = vec![0u8; len];
        if len > 0 {
            match recv.read_exact(&mut payload).await {
                Ok(()) => {}
                Err(IrohReadExactError::FinishedEarly(0)) => break,
                Err(IrohReadExactError::FinishedEarly(_)) => {
                    let _ = sender
                        .send(Err(TransportError::Io("truncated frame payload".into())))
                        .await;
                    break;
                }
                Err(IrohReadExactError::ReadError(IrohReadError::ConnectionLost(_))) => break,
                Err(IrohReadExactError::ReadError(IrohReadError::ClosedStream)) => break,
                Err(IrohReadExactError::ReadError(IrohReadError::Reset(_))) => break,
                Err(error) => {
                    let _ = sender
                        .send(Err(TransportError::Io(error.to_string())))
                        .await;
                    break;
                }
            }
        }
        if sender.send(Ok(payload)).await.is_err() {
            break;
        }
    }
}

fn map_write_error(error: ::iroh::endpoint::WriteError) -> TransportError {
    use ::iroh::endpoint::WriteError;
    match error {
        WriteError::ConnectionLost(source) => map_connection_error(source),
        WriteError::ClosedStream | WriteError::Stopped(_) | WriteError::ZeroRttRejected => {
            TransportError::Closed
        }
    }
}

impl Drop for IrohStream {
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

impl Drop for IrohTransport {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Ok(mut watcher) = self.watcher.lock() {
            if let Some(handle) = watcher.take() {
                handle.abort();
            }
        }
        if let Ok(mut accept_task) = self.accept_task.lock() {
            if let Some(handle) = accept_task.take() {
                handle.abort();
            }
        }
    }
}

#[async_trait]
impl StreamPort for IrohStream {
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

fn relay_states_from_endpoint(endpoint: &Endpoint) -> Vec<IrohRelayState> {
    let mut watcher = endpoint.home_relay_status();
    watcher
        .get()
        .into_iter()
        .map(|status| IrohRelayState {
            url: status.url().to_string(),
            connected: status.is_connected(),
            error: status.last_error().map(|error| error.to_string()),
        })
        .collect()
}

fn spawn_relay_watcher(
    endpoint: Endpoint,
    relay_mode: IrohRelayMode,
    relay_map: Option<RelayMap>,
    states: Arc<RwLock<Vec<IrohRelayState>>>,
    events: broadcast::Sender<IrohTransportEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if matches!(
            relay_mode,
            IrohRelayMode::Disabled | IrohRelayMode::DirectOnly
        ) {
            return;
        }
        let configured_relay_count = relay_map.as_ref().map(RelayMap::len).unwrap_or(0);
        let mut watcher = endpoint.home_relay_status();
        let mut previous: HashMap<String, bool> = HashMap::new();
        let mut fallback_suggested = false;
        let mut pending_reinsert: Option<(tokio::time::Instant, RelayUrl, Arc<RelayConfig>)> = None;
        loop {
            let statuses = watcher.get();
            let current: Vec<IrohRelayState> = statuses
                .into_iter()
                .map(|status| IrohRelayState {
                    url: status.url().to_string(),
                    connected: status.is_connected(),
                    error: status.last_error().map(|error| error.to_string()),
                })
                .collect();
            if let Ok(mut guard) = states.write() {
                *guard = current.clone();
            }
            for state in &current {
                let was = previous.get(&state.url).copied();
                match (was, state.connected) {
                    (Some(true), false) => {
                        let _ = events.send(IrohTransportEvent::RelayDegraded {
                            url: state.url.clone(),
                            error: state
                                .error
                                .clone()
                                .unwrap_or_else(|| "relay connection lost".into()),
                        });
                    }
                    (Some(false), true) => {
                        let _ = events.send(IrohTransportEvent::RelayRecovered {
                            url: state.url.clone(),
                        });
                    }
                    (None, true) => {
                        let _ = events.send(IrohTransportEvent::RelayConnected {
                            url: state.url.clone(),
                        });
                    }
                    (None, false) => {
                        if let Some(error) = &state.error {
                            let _ = events.send(IrohTransportEvent::RelayDegraded {
                                url: state.url.clone(),
                                error: error.clone(),
                            });
                        }
                    }
                    _ => {}
                }
                previous.insert(state.url.clone(), state.connected);
            }
            let any_connected = current.iter().any(|state| state.connected);
            let all_failed = !current.is_empty()
                && !any_connected
                && current.iter().any(|state| state.error.is_some());
            if all_failed && !fallback_suggested {
                fallback_suggested = true;
                let _ = events.send(IrohTransportEvent::FallbackSuggested {
                    reason:
                        "all configured Iroh relays are unavailable; direct paths may still work"
                            .into(),
                });
            } else if any_connected {
                fallback_suggested = false;
            }

            // If the current home relay failed and another configured relay is
            // available, temporarily remove the failed relay from the endpoint
            // relay map. Iroh reacts to the map change with a fresh report and
            // moves its home relay to the surviving server.
            if let Some(map) = &relay_map {
                if configured_relay_count > 1 && pending_reinsert.is_none() {
                    if let Some(state) = current
                        .iter()
                        .find(|state| !state.connected && state.error.is_some())
                    {
                        if let Ok(url) = state.url.parse::<RelayUrl>() {
                            if let Some(config) = map.get(&url) {
                                if endpoint.remove_relay(&url).await.is_some() {
                                    let backoff = Duration::from_secs(5);
                                    pending_reinsert =
                                        Some((tokio::time::Instant::now() + backoff, url, config));
                                    let _ = events.send(IrohTransportEvent::FallbackSuggested {
                                        reason: "failed relay removed from active map; failing over to configured relay".into(),
                                    });
                                }
                            }
                        }
                    }
                }
            }

            let continue_loop = if let Some((deadline, url, config)) = pending_reinsert.take() {
                tokio::select! {
                    result = watcher.updated() => {
                        pending_reinsert = Some((deadline, url, config));
                        result.is_ok()
                    }
                    _ = tokio::time::sleep_until(deadline) => {
                        endpoint.insert_relay(url, config).await;
                        true
                    }
                }
            } else {
                watcher.updated().await.is_ok()
            };
            if !continue_loop {
                break;
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_keypair_maps_to_same_iroh_endpoint_id() {
        let keypair = NodeKeypair::from_secret_bytes([7; 32]);
        let endpoint_id = endpoint_id_from_node_keypair(&keypair).unwrap();
        assert_eq!(endpoint_id.as_bytes(), keypair.node_id().as_bytes());
        assert_eq!(
            node_id_from_endpoint_id(&endpoint_id).unwrap(),
            keypair.node_id()
        );
        assert_eq!(endpoint_id.to_string(), keypair.node_id().to_hex());
    }

    #[test]
    fn ticket_roundtrips_and_rejects_invalid_payloads() {
        let keypair = NodeKeypair::from_secret_bytes([8; 32]);
        let endpoint_id = endpoint_id_from_node_keypair(&keypair).unwrap();
        let address = EndpointAddr::new(endpoint_id)
            .with_ip_addr("127.0.0.1:4000".parse().unwrap())
            .with_relay_url("https://relay.example.org".parse().unwrap());
        let ticket = IrohEndpointTicket::new(address.clone());
        let encoded = ticket.encode().unwrap();
        let parsed = IrohEndpointTicket::parse(&encoded).unwrap();
        assert_eq!(parsed.endpoint_addr(), &address);
        assert_eq!(parsed.node_id().unwrap(), keypair.node_id());
        assert_eq!(encoded.parse::<IrohEndpointTicket>().unwrap(), ticket);
        // Tickets are public addressing metadata: no private key material or
        // credential fields are ever encoded in them.
        let payload = encoded.strip_prefix(TICKET_PREFIX).unwrap_or(&encoded);
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload.as_bytes())
            .unwrap();
        let secret_seed = [8u8; 32];
        assert!(
            !raw.windows(secret_seed.len())
                .any(|window| window == secret_seed),
            "ticket contains private seed bytes"
        );
        let value: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        fn assert_no_secret_fields(value: &serde_json::Value) {
            match value {
                serde_json::Value::Object(map) => {
                    for (key, nested) in map {
                        let lower = key.to_ascii_lowercase();
                        assert!(
                            !["secret", "private", "token", "password", "credential"]
                                .iter()
                                .any(|needle| lower.contains(needle)),
                            "ticket contains secret-like field `{key}`"
                        );
                        assert_no_secret_fields(nested);
                    }
                }
                serde_json::Value::Array(items) => {
                    for item in items {
                        assert_no_secret_fields(item);
                    }
                }
                _ => {}
            }
        }
        assert_no_secret_fields(&value);
        assert!(IrohEndpointTicket::parse("").is_err());
        assert!(IrohEndpointTicket::parse("nod-iroh:v1:not-base64!").is_err());
        assert!(IrohEndpointTicket::parse("{}").is_err());
    }

    #[test]
    fn default_keepalive_is_derived_from_effective_idle_timeout_and_override_wins() {
        let defaults = IrohTransportConfig::default();
        assert_eq!(
            effective_keepalive_interval_secs(&defaults),
            default_keepalive_interval_secs(DEFAULT_IDLE_TIMEOUT_SECS)
        );
        assert_eq!(effective_keepalive_interval_secs(&defaults), 20);

        let custom_idle = IrohTransportConfig {
            idle_timeout_secs: Some(90),
            ..Default::default()
        };
        assert_eq!(effective_keepalive_interval_secs(&custom_idle), 30);

        let tiny_idle = IrohTransportConfig {
            idle_timeout_secs: Some(2),
            ..Default::default()
        };
        assert_eq!(effective_keepalive_interval_secs(&tiny_idle), 1);

        let explicit = IrohTransportConfig {
            idle_timeout_secs: Some(90),
            keepalive_interval_secs: Some(7),
            ..Default::default()
        };
        assert_eq!(effective_keepalive_interval_secs(&explicit), 7);

        let explicit_high = IrohTransportConfig {
            idle_timeout_secs: Some(2),
            keepalive_interval_secs: Some(60),
            ..Default::default()
        };
        assert_eq!(effective_keepalive_interval_secs(&explicit_high), 60);
    }

    #[test]
    fn bare_node_id_ticket_is_supported() {
        let keypair = NodeKeypair::from_secret_bytes([9; 32]);
        let ticket = IrohEndpointTicket::parse(&keypair.node_id().to_hex()).unwrap();
        assert_eq!(ticket.node_id().unwrap(), keypair.node_id());
        assert!(ticket.endpoint_addr().is_empty());
    }

    #[tokio::test]
    async fn direct_loopback_connects_and_reports_peer_identity() {
        let server_key = NodeKeypair::from_secret_bytes([21; 32]);
        let client_key = NodeKeypair::from_secret_bytes([22; 32]);
        let config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            ..Default::default()
        };
        let server = IrohTransport::bind(&config, &server_key).await.unwrap();
        let client = IrohTransport::bind(&config, &client_key).await.unwrap();
        let endpoint = server.transport_endpoint().unwrap();
        let server_accept = tokio::spawn({
            let server = server.clone();
            async move { server.accept().await }
        });
        let client_conn = tokio::time::timeout(Duration::from_secs(5), client.connect(&endpoint))
            .await
            .expect("connect timeout")
            .expect("connect failed");
        let server_conn = tokio::time::timeout(Duration::from_secs(5), server_accept)
            .await
            .expect("accept timeout")
            .unwrap()
            .expect("accept failed");
        assert_eq!(client_conn.peer_identity(), Some(server_key.node_id()));
        assert_eq!(server_conn.peer_identity(), Some(client_key.node_id()));
        client_conn.close().await.unwrap();
        server_conn.close().await.unwrap();
        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    fn direct_loopback_config() -> IrohTransportConfig {
        IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            ..Default::default()
        }
    }

    fn free_loopback_range(span: u16, excluded: &[u16]) -> PortRange {
        for _ in 0..256 {
            let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let start = probe.local_addr().unwrap().port();
            drop(probe);
            let end = match start.checked_add(span - 1) {
                Some(end) => end,
                None => continue,
            };
            if excluded.iter().any(|port| *port >= start && *port <= end) {
                continue;
            }
            let mut sockets = Vec::new();
            let mut free = true;
            for port in start..=end {
                match std::net::UdpSocket::bind(("127.0.0.1", port)) {
                    Ok(socket) => sockets.push(socket),
                    Err(_) => {
                        free = false;
                        break;
                    }
                }
            }
            drop(sockets);
            if free {
                return PortRange { start, end };
            }
        }
        panic!("could not allocate a free contiguous loopback UDP range");
    }

    fn free_ipv6_loopback_range(span: u16) -> Option<PortRange> {
        for _ in 0..256 {
            let probe = std::net::UdpSocket::bind("[::1]:0").ok()?;
            let start = probe.local_addr().ok()?.port();
            drop(probe);
            let end = start.checked_add(span - 1)?;
            let mut sockets = Vec::new();
            let mut free = true;
            for port in start..=end {
                match std::net::UdpSocket::bind(("::1", port)) {
                    Ok(socket) => sockets.push(socket),
                    Err(_) => {
                        free = false;
                        break;
                    }
                }
            }
            drop(sockets);
            if free {
                return Some(PortRange { start, end });
            }
        }
        None
    }

    fn bound_port(transport: &IrohTransport) -> u16 {
        transport
            .endpoint()
            .bound_sockets()
            .first()
            .expect("endpoint has a bound socket")
            .port()
    }

    fn ticket_ports(transport: &IrohTransport) -> Vec<u16> {
        let encoded = transport.ticket().unwrap().encode().unwrap();
        let parsed = IrohEndpointTicket::parse(&encoded).unwrap();
        parsed
            .endpoint_addr()
            .ip_addrs()
            .map(|address| address.port())
            .collect()
    }

    #[tokio::test]
    async fn fixed_bind_conflict_reports_actionable_address_in_use_error() {
        let config = direct_loopback_config();
        let daemon = IrohTransport::bind(&config, &NodeKeypair::from_secret_bytes([23; 32]))
            .await
            .unwrap();
        let port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();
        let address = format!("127.0.0.1:{port}");
        let fixed = IrohTransportConfig { port, ..config };
        let error = IrohTransport::bind(&fixed, &NodeKeypair::from_secret_bytes([24; 32]))
            .await
            .err()
            .expect("fixed bind on an occupied port must fail");
        match &error {
            TransportError::AddressInUse { address: reported } => {
                assert_eq!(reported, &address);
            }
            other => panic!("expected TransportError::AddressInUse, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains(&address), "got: {message}");
        assert!(message.contains("already in use"), "got: {message}");
        assert!(message.contains("nod-daemon"), "got: {message}");
        assert!(
            message.contains("daemon control/rollout path"),
            "got: {message}"
        );
        assert!(
            message.contains("stop the conflicting process"),
            "got: {message}"
        );
        assert!(
            message.contains("transport.iroh.bind_addr/port"),
            "got: {message}"
        );
        assert!(message.contains("standalone_port_range"), "got: {message}");
        assert!(message.contains("one-shot CLI"), "got: {message}");
        assert!(message.contains("firewall"), "got: {message}");
        daemon.close().await.unwrap();
    }

    #[tokio::test]
    async fn fixed_policy_never_falls_back_even_when_standalone_range_is_configured() {
        let config = direct_loopback_config();
        let daemon = IrohTransport::bind(&config, &NodeKeypair::from_secret_bytes([28; 32]))
            .await
            .unwrap();
        let occupied = bound_port(&daemon);
        let range = free_loopback_range(2, &[occupied]);
        let fixed = IrohTransportConfig {
            port: occupied,
            standalone_port_range: Some(range),
            ..config
        };
        // `bind` defaults to `IrohPortPolicy::Fixed` (the daemon/stable role).
        let error = IrohTransport::bind(&fixed, &NodeKeypair::from_secret_bytes([29; 32]))
            .await
            .err()
            .expect("fixed policy must fail instead of using standalone_port_range");
        assert!(
            matches!(error, TransportError::AddressInUse { .. }),
            "got: {error:?}"
        );
        daemon.close().await.unwrap();
    }

    #[tokio::test]
    async fn first_free_in_range_skips_occupied_ports_and_ticket_advertises_chosen_port() {
        let range = free_loopback_range(3, &[]);
        let base_config = direct_loopback_config();
        let first_config = IrohTransportConfig {
            port: range.start,
            ..base_config.clone()
        };
        let second_config = IrohTransportConfig {
            port: range.start + 1,
            ..base_config.clone()
        };
        let first = IrohTransport::bind(&first_config, &NodeKeypair::from_secret_bytes([30; 32]))
            .await
            .unwrap();
        let second = IrohTransport::bind(&second_config, &NodeKeypair::from_secret_bytes([31; 32]))
            .await
            .unwrap();
        assert_eq!(bound_port(&first), range.start);
        assert_eq!(bound_port(&second), range.start + 1);

        let keypair = NodeKeypair::from_secret_bytes([32; 32]);
        let config = IrohTransportConfig {
            port: 0,
            standalone_port_range: Some(range),
            alpn: Some("custom-alpn/1".into()),
            ..base_config
        };
        let transport = IrohTransport::bind_with_options(
            &config,
            &keypair,
            IrohBindOptions {
                additional_alpns: vec![b"extra-alpn/1".to_vec()],
                port_policy: IrohPortPolicy::FirstFreeInRange(range),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(bound_port(&transport), range.end);
        assert_eq!(transport.node_id(), keypair.node_id());
        assert_eq!(transport.alpn(), b"custom-alpn/1");
        assert_eq!(
            transport.ticket().unwrap().node_id().unwrap(),
            keypair.node_id()
        );
        assert!(
            ticket_ports(&transport).contains(&range.end),
            "ticket must advertise the actual bound port: {:?}",
            ticket_ports(&transport)
        );
        #[derive(Debug)]
        struct NoopHandler;
        impl IrohProtocolHandler for NoopHandler {
            fn accept(
                &self,
                _connection: ::iroh::endpoint::Connection,
            ) -> Pin<Box<dyn Future<Output = Result<(), ::iroh::protocol::AcceptError>> + Send + '_>>
            {
                Box::pin(async { Ok(()) })
            }
        }
        transport
            .register_protocol(b"extra-alpn/1".to_vec(), Arc::new(NoopHandler))
            .expect("additional ALPN advertised at bind time is registered");
        assert!(transport
            .register_protocol(b"not-advertised/1".to_vec(), Arc::new(NoopHandler))
            .is_err());

        transport.close().await.unwrap();
        first.close().await.unwrap();
        second.close().await.unwrap();
    }

    #[tokio::test]
    async fn first_free_in_range_concurrent_binds_get_distinct_ports() {
        let range = free_loopback_range(2, &[]);
        let config = IrohTransportConfig {
            port: 0,
            standalone_port_range: Some(range),
            ..direct_loopback_config()
        };
        let policy = IrohPortPolicy::FirstFreeInRange(range);
        let first_key = NodeKeypair::from_secret_bytes([33; 32]);
        let second_key = NodeKeypair::from_secret_bytes([34; 32]);
        let (first, second) = tokio::join!(
            IrohTransport::bind_with_options(
                &config,
                &first_key,
                IrohBindOptions {
                    port_policy: policy,
                    ..Default::default()
                },
            ),
            IrohTransport::bind_with_options(
                &config,
                &second_key,
                IrohBindOptions {
                    port_policy: policy,
                    ..Default::default()
                },
            )
        );
        let first = first.unwrap();
        let second = second.unwrap();
        let first_port = bound_port(&first);
        let second_port = bound_port(&second);
        assert_ne!(first_port, second_port);
        let mut ports = vec![first_port, second_port];
        ports.sort_unstable();
        assert_eq!(ports, vec![range.start, range.end]);
        first.close().await.unwrap();
        second.close().await.unwrap();
    }

    #[tokio::test]
    async fn first_free_in_range_exhaustion_is_typed_and_releases_attempt_sockets() {
        let range = free_loopback_range(2, &[]);
        let first_owner = std::net::UdpSocket::bind(("127.0.0.1", range.start)).unwrap();
        let second_owner = std::net::UdpSocket::bind(("127.0.0.1", range.end)).unwrap();
        let keypair = NodeKeypair::from_secret_bytes([37; 32]);
        let config = IrohTransportConfig {
            port: 0,
            standalone_port_range: Some(range),
            ..direct_loopback_config()
        };
        let error = IrohTransport::bind_with_options(
            &config,
            &keypair,
            IrohBindOptions {
                port_policy: IrohPortPolicy::FirstFreeInRange(range),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("exhausted range must fail");
        match &error {
            TransportError::StandalonePortsExhausted {
                bind_address,
                range: reported_range,
                tried,
            } => {
                assert_eq!(bind_address, "127.0.0.1");
                assert_eq!(*reported_range, range);
                assert_eq!(tried, &vec![range.start, range.end]);
            }
            other => panic!("expected StandalonePortsExhausted, got {other:?}"),
        }
        let message = error.to_string();
        assert!(message.contains("127.0.0.1"), "got: {message}");
        assert!(
            message.contains(&format!("{}-{}", range.start, range.end)),
            "got: {message}"
        );
        assert!(
            message.contains(&format!("{}, {}", range.start, range.end)),
            "got: {message}"
        );
        assert!(
            message.contains("Stop the conflicting process"),
            "got: {message}"
        );
        assert!(message.contains("widen"), "got: {message}");
        assert!(message.contains("firewall"), "got: {message}");

        // Failed attempts must not leak sockets: releasing one owner frees the
        // port for an immediate retry.
        drop(first_owner);
        let retry = IrohTransport::bind_with_options(
            &config,
            &keypair,
            IrohBindOptions {
                port_policy: IrohPortPolicy::FirstFreeInRange(range),
                ..Default::default()
            },
        )
        .await
        .expect("released port is reusable after an exhausted attempt");
        assert_eq!(bound_port(&retry), range.start);
        retry.close().await.unwrap();
        drop(second_owner);
    }

    #[tokio::test]
    async fn first_free_in_range_does_not_retry_non_address_in_use_errors() {
        let range = free_loopback_range(2, &[]);
        let config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("192.0.2.1".into()),
            ipv4: true,
            ipv6: false,
            port: 0,
            standalone_port_range: Some(range),
            ..Default::default()
        };
        let error = IrohTransport::bind_with_options(
            &config,
            &NodeKeypair::from_secret_bytes([38; 32]),
            IrohBindOptions {
                port_policy: IrohPortPolicy::FirstFreeInRange(range),
                ..Default::default()
            },
        )
        .await
        .err()
        .expect("non-local bind address must fail");
        match &error {
            TransportError::Unavailable(detail) => {
                assert!(
                    detail.contains(&format!(
                        "cannot bind Iroh endpoint on port {}",
                        range.start
                    )),
                    "must fail on the first candidate with context: {detail}"
                );
                assert!(!detail.contains("exhausted"), "got: {detail}");
            }
            other => panic!("expected non-retried Unavailable, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn first_free_in_range_preserves_ipv6_loopback_binding() {
        let Some(range) = free_ipv6_loopback_range(2) else {
            return;
        };
        let config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: Some("::1".into()),
            ipv4: false,
            ipv6: true,
            port: 0,
            standalone_port_range: Some(range),
            ..Default::default()
        };
        let first = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                standalone_port_range: None,
                ..config.clone()
            },
            &NodeKeypair::from_secret_bytes([39; 32]),
        )
        .await
        .unwrap();
        let transport = IrohTransport::bind_with_options(
            &config,
            &NodeKeypair::from_secret_bytes([40; 32]),
            IrohBindOptions {
                port_policy: IrohPortPolicy::FirstFreeInRange(range),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sockets = transport.endpoint().bound_sockets();
        assert!(!sockets.is_empty());
        assert!(sockets.iter().all(|address| address.is_ipv6()));
        assert_eq!(bound_port(&transport), range.end);
        assert!(ticket_ports(&transport).contains(&range.end));
        transport.close().await.unwrap();
        first.close().await.unwrap();
    }

    #[tokio::test]
    async fn first_free_in_range_retries_candidate_for_dual_stack_bind() {
        let mut range = None;
        for _ in 0..256 {
            let Ok(probe) = std::net::UdpSocket::bind("0.0.0.0:0") else {
                break;
            };
            let start = probe.local_addr().unwrap().port();
            let Some(end) = start.checked_add(1) else {
                continue;
            };
            drop(probe);
            let v4_start = std::net::UdpSocket::bind(("0.0.0.0", start)).is_ok();
            let v4_end = std::net::UdpSocket::bind(("0.0.0.0", end)).is_ok();
            let v6_end = std::net::UdpSocket::bind(("::", end)).is_ok();
            if v4_start && v4_end && v6_end {
                range = Some((start, end));
                break;
            }
        }
        let Some((start, end)) = range else {
            return;
        };
        // Occupy only the IPv4 wildcard of the first candidate; dual-stack
        // first-free must retry the whole candidate atomically and bind both
        // families on the next one.
        let occupied = std::net::UdpSocket::bind(("0.0.0.0", start)).unwrap();
        let config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::DirectOnly,
            bind_addr: None,
            ipv4: true,
            ipv6: true,
            port: 0,
            standalone_port_range: Some(PortRange { start, end }),
            ..Default::default()
        };
        let transport = IrohTransport::bind_with_options(
            &config,
            &NodeKeypair::from_secret_bytes([41; 32]),
            IrohBindOptions {
                port_policy: IrohPortPolicy::FirstFreeInRange(PortRange { start, end }),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let sockets = transport.endpoint().bound_sockets();
        assert!(
            sockets.iter().all(|address| address.port() == end),
            "dual-stack bind must use one candidate atomically: {sockets:?}"
        );
        assert!(sockets.iter().any(std::net::SocketAddr::is_ipv4));
        assert!(sockets.iter().any(std::net::SocketAddr::is_ipv6));
        assert!(ticket_ports(&transport).contains(&end));
        transport.close().await.unwrap();
        drop(occupied);
    }

    #[tokio::test]
    async fn ephemeral_port_option_binds_around_occupied_configured_port() {
        let config = direct_loopback_config();
        let daemon = IrohTransport::bind(&config, &NodeKeypair::from_secret_bytes([25; 32]))
            .await
            .unwrap();
        let occupied_port = daemon
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("daemon endpoint has a bound socket")
            .port();
        let fixed = IrohTransportConfig {
            port: occupied_port,
            ..config.clone()
        };
        let client = IrohTransport::bind_with_options(
            &fixed,
            &NodeKeypair::from_secret_bytes([26; 32]),
            IrohBindOptions {
                port_policy: IrohPortPolicy::Ephemeral,
                ..Default::default()
            },
        )
        .await
        .expect("outbound-only client must bind an ephemeral port");
        let client_port = client
            .endpoint()
            .bound_sockets()
            .into_iter()
            .next()
            .expect("client endpoint has a bound socket")
            .port();
        assert_ne!(client_port, occupied_port);

        let server = IrohTransport::bind(&config, &NodeKeypair::from_secret_bytes([27; 32]))
            .await
            .unwrap();
        let endpoint = server.transport_endpoint().unwrap();
        let accept = tokio::spawn({
            let server = server.clone();
            async move { server.accept().await }
        });
        let client_connection =
            tokio::time::timeout(Duration::from_secs(5), client.connect(&endpoint))
                .await
                .expect("connect timeout")
                .expect("client connects with an ephemeral local port");
        let server_connection = tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .expect("accept timeout")
            .unwrap()
            .expect("accept failed");
        assert_eq!(
            client_connection.peer_identity(),
            Some(NodeKeypair::from_secret_bytes([27; 32]).node_id())
        );
        assert_eq!(
            server_connection.peer_identity(),
            Some(NodeKeypair::from_secret_bytes([26; 32]).node_id())
        );
        client_connection.close().await.unwrap();
        server_connection.close().await.unwrap();
        client.close().await.unwrap();
        server.close().await.unwrap();
        daemon.close().await.unwrap();
    }

    fn live_auxiliary_endpoints(transport: &IrohTransport) -> usize {
        transport
            .auxiliary_endpoints
            .lock()
            .map(|map| {
                map.values()
                    .filter_map(Weak::upgrade)
                    .filter(|aux| aux.is_open())
                    .count()
            })
            .unwrap_or(0)
    }

    async fn wait_until_async(mut condition: impl FnMut() -> bool, what: &str) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if condition() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    fn dial_key_for(transport: &IrohTransport) -> ConnectionCacheKey {
        let ticket = transport.ticket().unwrap();
        ConnectionCacheKey::dial(ticket.endpoint_addr())
    }

    async fn roundtrip_connection(
        client: &dyn ConnectionPort,
        server: &dyn ConnectionPort,
        payload: &[u8],
    ) {
        let mut client_stream = tokio::time::timeout(Duration::from_secs(5), client.open_stream())
            .await
            .expect("open stream timeout")
            .expect("open stream");
        let mut server_stream =
            tokio::time::timeout(Duration::from_secs(5), server.accept_stream())
                .await
                .expect("accept stream timeout")
                .expect("accept stream");
        client_stream.send(payload).await.expect("send frame");
        let received = tokio::time::timeout(Duration::from_secs(5), server_stream.recv())
            .await
            .expect("recv timeout")
            .expect("recv frame")
            .expect("frame present");
        assert_eq!(received, payload);
        server_stream.send(b"ok").await.expect("send reply");
        let reply = tokio::time::timeout(Duration::from_secs(5), client_stream.recv())
            .await
            .expect("reply timeout")
            .expect("recv reply")
            .expect("reply present");
        assert_eq!(reply, b"ok");
        client_stream.close().await.expect("close client stream");
        server_stream.close().await.expect("close server stream");
    }

    #[test]
    fn connection_cache_dial_key_canonicalizes_address_order_and_dedups() {
        use ::iroh::TransportAddr;

        let node_id = NodeKeypair::from_secret_bytes([53; 32]).node_id();
        let endpoint_id = endpoint_id_from_node_id(&node_id).unwrap();
        let first: SocketAddr = "127.0.0.1:4101".parse().unwrap();
        let second: SocketAddr = "[::1]:4102".parse().unwrap();
        let one = EndpointAddr::from_parts(
            endpoint_id,
            [TransportAddr::Ip(first), TransportAddr::Ip(second)],
        );
        let two = EndpointAddr::from_parts(
            endpoint_id,
            [
                TransportAddr::Ip(second),
                TransportAddr::Ip(first),
                TransportAddr::Ip(first),
            ],
        );
        assert_eq!(
            ConnectionCacheKey::dial(&one),
            ConnectionCacheKey::dial(&two),
            "ticket address order or duplicates must not change the dial target key"
        );
    }

    #[tokio::test]
    async fn same_node_id_different_dial_targets_use_separate_connections_and_evict_all() {
        let server_key = NodeKeypair::from_secret_bytes([51; 32]);
        let server_id = server_key.node_id();
        let range = free_loopback_range(2, &[]);
        let server1 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let server2 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.end,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        assert_eq!(bound_port(&server1), range.start);
        assert_eq!(bound_port(&server2), range.end);
        let ticket1 = server1.transport_endpoint().unwrap();
        let ticket2 = server2.transport_endpoint().unwrap();
        assert_ne!(ticket1.address, ticket2.address);

        let client = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([52; 32]),
        )
        .await
        .unwrap();
        assert!(!client.has_live_connection(server_id));

        // Connection A dials endpoint 1.
        let accept1 = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let conn1 = client.connect(&ticket1).await.unwrap();
        let server_conn1 = tokio::time::timeout(Duration::from_secs(5), accept1)
            .await
            .expect("endpoint 1 accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn1.as_ref(), server_conn1.as_ref(), b"one").await;
        assert!(client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 1);

        // A ticket to endpoint 2 has the same node identity but a different
        // canonical dial target: it must create a connection served by
        // endpoint 2 instead of reusing connection A to endpoint 1.
        let accept2 = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2 = client.connect(&ticket2).await.unwrap();
        let server_conn2 = tokio::time::timeout(Duration::from_secs(5), accept2)
            .await
            .expect("endpoint 2 must accept a new same-node-id connection")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn2.as_ref(), server_conn2.as_ref(), b"two").await;
        assert_eq!(client.status().active_connections, 2);

        // The identical ticket still reuses the cached connection to endpoint 1.
        let conn1_again = client.connect(&ticket1).await.unwrap();
        assert_eq!(client.status().active_connections, 2);
        roundtrip_connection(conn1_again.as_ref(), server_conn1.as_ref(), b"one-again").await;

        // Eviction closes and removes every cached target for the identity.
        client.evict_connection(server_id);
        assert!(conn1.is_closed());
        assert!(conn1_again.is_closed());
        assert!(conn2.is_closed());
        assert!(!client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 0);

        // A fresh dial after eviction reconnects to the chosen endpoint.
        let accept1b = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let conn1b = client.connect(&ticket1).await.unwrap();
        let server_conn1b = tokio::time::timeout(Duration::from_secs(5), accept1b)
            .await
            .expect("endpoint 1 re-accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn1b.as_ref(), server_conn1b.as_ref(), b"one-fresh").await;
        assert!(client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 1);

        let accept2b = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2b = client.connect(&ticket2).await.unwrap();
        let server_conn2b = tokio::time::timeout(Duration::from_secs(5), accept2b)
            .await
            .expect("endpoint 2 re-accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(client.status().active_connections, 2);
        // Closing one cached target keeps has_live_connection true for the
        // node identity while another target remains live.
        conn1b.close().await.unwrap();
        assert!(client.has_live_connection(server_id));
        conn2b.close().await.unwrap();
        assert!(!client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 0);

        conn1.close().await.unwrap();
        conn2.close().await.unwrap();
        server_conn1b.close().await.unwrap();
        server_conn2b.close().await.unwrap();
        client.close().await.unwrap();
        server1.close().await.unwrap();
        server2.close().await.unwrap();
    }

    #[tokio::test]
    async fn daemon_fixed_and_standalone_range_endpoints_with_same_identity_stay_separate() {
        let shared_key = NodeKeypair::from_secret_bytes([54; 32]);
        let shared_id = shared_key.node_id();
        let range = free_loopback_range(3, &[]);
        let daemon_port = range.start;
        let standalone_range = PortRange {
            start: range.end,
            end: range.end,
        };
        let config = IrohTransportConfig {
            port: daemon_port,
            standalone_port_range: Some(standalone_range),
            ..direct_loopback_config()
        };
        let daemon = IrohTransport::bind(&config, &shared_key).await.unwrap();
        assert_eq!(bound_port(&daemon), daemon_port);
        assert!(ticket_ports(&daemon).contains(&daemon_port));

        let mut node_config = NodeConfig::default();
        node_config.transport.iroh = config.clone();
        let standalone = bind_standalone_serving_transport(&node_config, &shared_key, &[])
            .await
            .unwrap();
        assert_eq!(bound_port(&standalone), range.end);
        assert!(ticket_ports(&standalone).contains(&range.end));
        let daemon_ticket = daemon.transport_endpoint().unwrap();
        let standalone_ticket = standalone.transport_endpoint().unwrap();
        assert_ne!(daemon_ticket.address, standalone_ticket.address);

        let client = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([55; 32]),
        )
        .await
        .unwrap();

        let accept_daemon = tokio::spawn({
            let server = daemon.clone();
            async move { server.accept().await }
        });
        let daemon_conn = client.connect(&daemon_ticket).await.unwrap();
        let daemon_peer = tokio::time::timeout(Duration::from_secs(5), accept_daemon)
            .await
            .expect("daemon endpoint accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(daemon_conn.as_ref(), daemon_peer.as_ref(), b"daemon").await;

        let accept_standalone = tokio::spawn({
            let server = standalone.clone();
            async move { server.accept().await }
        });
        let standalone_conn = client.connect(&standalone_ticket).await.unwrap();
        let standalone_peer = tokio::time::timeout(Duration::from_secs(5), accept_standalone)
            .await
            .expect("standalone range endpoint must accept a separate connection")
            .unwrap()
            .unwrap();
        roundtrip_connection(
            standalone_conn.as_ref(),
            standalone_peer.as_ref(),
            b"standalone",
        )
        .await;
        assert_eq!(client.status().active_connections, 2);

        let standalone_again = client.connect(&standalone_ticket).await.unwrap();
        assert_eq!(client.status().active_connections, 2);
        roundtrip_connection(
            standalone_again.as_ref(),
            standalone_peer.as_ref(),
            b"standalone-again",
        )
        .await;

        client.evict_connection(shared_id);
        assert!(daemon_conn.is_closed());
        assert!(standalone_conn.is_closed());
        assert!(standalone_again.is_closed());
        assert!(!client.has_live_connection(shared_id));
        assert_eq!(client.status().active_connections, 0);

        client.close().await.unwrap();
        daemon_conn.close().await.unwrap();
        standalone_conn.close().await.unwrap();
        daemon.close().await.unwrap();
        standalone.close().await.unwrap();
    }

    #[tokio::test]
    async fn has_live_connection_to_and_evict_connection_to_are_target_specific() {
        let server_key = NodeKeypair::from_secret_bytes([57; 32]);
        let server_id = server_key.node_id();
        let range = free_loopback_range(2, &[]);
        let server1 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let server2 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.end,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let ticket1 = server1.transport_endpoint().unwrap();
        let ticket2 = server2.transport_endpoint().unwrap();
        let addr1 = IrohEndpointTicket::parse(&ticket1.address)
            .unwrap()
            .endpoint_addr()
            .clone();
        let addr2 = IrohEndpointTicket::parse(&ticket2.address)
            .unwrap()
            .endpoint_addr()
            .clone();
        let client = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([58; 32]),
        )
        .await
        .unwrap();
        assert!(!client.has_live_connection(server_id));
        assert!(!client.has_live_connection_to(&addr1));
        assert!(!client.has_live_connection_to(&addr2));

        let accept1 = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let conn1 = client.connect(&ticket1).await.unwrap();
        let server_conn1 = tokio::time::timeout(Duration::from_secs(5), accept1)
            .await
            .expect("server1 accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(live_auxiliary_endpoints(&client), 0);
        assert!(client.has_live_connection(server_id));
        assert!(client.has_live_connection_to(&addr1));
        assert!(!client.has_live_connection_to(&addr2));

        let accept2 = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2 = client.connect(&ticket2).await.unwrap();
        let server_conn2 = tokio::time::timeout(Duration::from_secs(5), accept2)
            .await
            .expect("server2 accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(live_auxiliary_endpoints(&client), 1);
        assert!(client.has_live_connection_to(&addr1));
        assert!(client.has_live_connection_to(&addr2));

        client.evict_connection_to(&addr2);
        assert!(conn2.is_closed());
        assert!(!conn1.is_closed());
        assert!(!client.has_live_connection_to(&addr2));
        assert!(client.has_live_connection_to(&addr1));
        assert!(client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 1);
        wait_until_async(
            || live_auxiliary_endpoints(&client) == 0,
            "auxiliary endpoint removal after targeted evict",
        )
        .await;
        roundtrip_connection(conn1.as_ref(), server_conn1.as_ref(), b"primary-intact").await;

        client.evict_connection_to(&addr1);
        assert!(conn1.is_closed());
        assert!(!client.has_live_connection(server_id));
        assert!(!client.has_live_connection_to(&addr1));
        assert_eq!(client.status().active_connections, 0);

        conn1.close().await.unwrap();
        conn2.close().await.unwrap();
        server_conn1.close().await.unwrap();
        server_conn2.close().await.unwrap();
        client.close().await.unwrap();
        server1.close().await.unwrap();
        server2.close().await.unwrap();
    }

    #[tokio::test]
    async fn auxiliary_endpoint_closes_with_connection_and_evict_and_reconnects_fresh() {
        let server_key = NodeKeypair::from_secret_bytes([59; 32]);
        let server_id = server_key.node_id();
        let range = free_loopback_range(2, &[]);
        let server1 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let server2 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.end,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let ticket1 = server1.transport_endpoint().unwrap();
        let ticket2 = server2.transport_endpoint().unwrap();
        let aux_key = dial_key_for(&server2);
        let client = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([60; 32]),
        )
        .await
        .unwrap();

        let accept1 = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let conn1 = client.connect(&ticket1).await.unwrap();
        let server_conn1 = tokio::time::timeout(Duration::from_secs(5), accept1)
            .await
            .expect("server1 accept timeout")
            .unwrap()
            .unwrap();
        let accept2 = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2 = client.connect(&ticket2).await.unwrap();
        let server_conn2 = tokio::time::timeout(Duration::from_secs(5), accept2)
            .await
            .expect("server2 accept timeout")
            .unwrap()
            .unwrap();
        let first_aux = client
            .auxiliary_endpoints
            .lock()
            .unwrap()
            .get(&aux_key)
            .and_then(Weak::upgrade)
            .expect("aux endpoint cached for target 2");
        let first_aux_endpoint = first_aux.endpoint().expect("aux endpoint open");
        assert_eq!(live_auxiliary_endpoints(&client), 1);

        // Closing the last connection on the auxiliary target closes and
        // releases its dedicated endpoint while the primary stays live.
        conn2.close().await.unwrap();
        assert!(first_aux_endpoint.is_closed());
        assert!(!first_aux.is_open());
        assert_eq!(live_auxiliary_endpoints(&client), 0);
        assert_eq!(client.status().active_connections, 1);
        roundtrip_connection(conn1.as_ref(), server_conn1.as_ref(), b"primary-still-live").await;

        // Reconnecting the same auxiliary target creates a fresh endpoint.
        let accept2b = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2b = client.connect(&ticket2).await.unwrap();
        let server_conn2b = tokio::time::timeout(Duration::from_secs(5), accept2b)
            .await
            .expect("server2 re-accept timeout")
            .unwrap()
            .unwrap();
        let second_aux = client
            .auxiliary_endpoints
            .lock()
            .unwrap()
            .get(&aux_key)
            .and_then(Weak::upgrade)
            .expect("fresh aux endpoint cached for target 2");
        let second_aux_endpoint = second_aux.endpoint().expect("fresh aux endpoint open");
        assert!(!Arc::ptr_eq(&first_aux, &second_aux));
        assert!(!second_aux_endpoint.is_closed());
        assert_eq!(live_auxiliary_endpoints(&client), 1);
        roundtrip_connection(conn2b.as_ref(), server_conn2b.as_ref(), b"fresh-aux").await;

        // Eviction clears the target's route and closes all cached
        // connections and auxiliary endpoints for the identity.
        client.evict_connection(server_id);
        assert!(conn1.is_closed());
        assert!(conn2b.is_closed());
        assert!(!client.has_live_connection(server_id));
        assert_eq!(client.status().active_connections, 0);
        assert!(!client
            .primary_routes
            .lock()
            .unwrap()
            .contains_key(&endpoint_id_from_node_keypair(&server_key).unwrap()));
        assert!(client
            .auxiliary_endpoints
            .lock()
            .unwrap()
            .get(&aux_key)
            .is_none());
        wait_until_async(
            || second_aux_endpoint.is_closed(),
            "evicted auxiliary endpoint close",
        )
        .await;
        assert_eq!(live_auxiliary_endpoints(&client), 0);

        // Reconnect after eviction: target 1 uses primary, target 2 gets a
        // new auxiliary endpoint with clean remote state and is served by
        // endpoint 2.
        let accept1b = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let conn1b = client.connect(&ticket1).await.unwrap();
        let server_conn1b = tokio::time::timeout(Duration::from_secs(5), accept1b)
            .await
            .expect("server1 post-evict accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(live_auxiliary_endpoints(&client), 0);
        roundtrip_connection(conn1b.as_ref(), server_conn1b.as_ref(), b"primary-fresh").await;

        let accept2c = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let conn2c = client.connect(&ticket2).await.unwrap();
        let server_conn2c = tokio::time::timeout(Duration::from_secs(5), accept2c)
            .await
            .expect("server2 post-evict accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(live_auxiliary_endpoints(&client), 1);
        let third_aux = client
            .auxiliary_endpoints
            .lock()
            .unwrap()
            .get(&aux_key)
            .and_then(Weak::upgrade)
            .expect("post-evict aux endpoint cached");
        let third_aux_endpoint = third_aux.endpoint().expect("post-evict aux endpoint open");
        assert!(!Arc::ptr_eq(&first_aux, &third_aux));
        assert!(!Arc::ptr_eq(&second_aux, &third_aux));
        roundtrip_connection(conn2c.as_ref(), server_conn2c.as_ref(), b"stale-recovered").await;

        // Transport close awaits graceful auxiliary endpoint closure.
        client.close().await.unwrap();
        assert!(third_aux_endpoint.is_closed());
        assert_eq!(live_auxiliary_endpoints(&client), 0);

        conn1.close().await.unwrap();
        conn2.close().await.unwrap();
        conn2b.close().await.unwrap();
        conn1b.close().await.unwrap();
        conn2c.close().await.unwrap();
        server_conn1.close().await.unwrap();
        server_conn2.close().await.unwrap();
        server_conn2b.close().await.unwrap();
        server_conn1b.close().await.unwrap();
        server_conn2c.close().await.unwrap();
        server2.close().await.unwrap();
        server1.close().await.unwrap();
    }

    #[tokio::test]
    async fn failed_auxiliary_dial_and_relay_only_target_clean_up_without_touching_primary() {
        let server_key = NodeKeypair::from_secret_bytes([61; 32]);
        let server_endpoint_id = endpoint_id_from_node_keypair(&server_key).unwrap();
        let range = free_loopback_range(3, &[]);
        let server = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let client = IrohTransport::bind_with_options(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([62; 32]),
            IrohBindOptions {
                connect_timeout: Some(Duration::from_millis(300)),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        // A failed first dial must not reserve the primary route.
        let other_key = NodeKeypair::from_secret_bytes([63; 32]);
        let other_endpoint_id = endpoint_id_from_node_keypair(&other_key).unwrap();
        let unreachable_other = EndpointAddr::from_parts(
            other_endpoint_id,
            [::iroh::TransportAddr::Ip(SocketAddr::from((
                [127, 0, 0, 1],
                range.start + 1,
            )))],
        );
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.connect(&TransportEndpoint::new(
                IrohEndpointTicket::new(unreachable_other).encode().unwrap(),
            )),
        )
        .await
        .expect("failed first dial must not hang")
        .err()
        .expect("unreachable first dial must fail");
        assert!(
            matches!(
                error,
                TransportError::Timeout
                    | TransportError::Unavailable(_)
                    | TransportError::Io(_)
                    | TransportError::Closed
            ),
            "unexpected error: {error:?}"
        );
        assert!(!client
            .primary_routes
            .lock()
            .unwrap()
            .contains_key(&other_endpoint_id));
        assert_eq!(live_auxiliary_endpoints(&client), 0);

        // Establish the real primary connection.
        let server_ticket = server.transport_endpoint().unwrap();
        let server_addr = IrohEndpointTicket::parse(&server_ticket.address)
            .unwrap()
            .endpoint_addr()
            .clone();
        let accept = tokio::spawn({
            let server = server.clone();
            async move { server.accept().await }
        });
        let primary = client.connect(&server_ticket).await.unwrap();
        let server_peer = tokio::time::timeout(Duration::from_secs(5), accept)
            .await
            .expect("server accept timeout")
            .unwrap()
            .unwrap();
        assert_eq!(live_auxiliary_endpoints(&client), 0);
        roundtrip_connection(primary.as_ref(), server_peer.as_ref(), b"primary").await;

        // A different direct target for the same identity creates a direct-only
        // aux endpoint; a failed dial drops its lease and closes it.
        let unreachable_addr = EndpointAddr::from_parts(
            server_endpoint_id,
            [::iroh::TransportAddr::Ip(SocketAddr::from((
                [127, 0, 0, 1],
                range.start + 2,
            )))],
        );
        let error = tokio::time::timeout(
            Duration::from_secs(5),
            client.connect(&TransportEndpoint::new(
                IrohEndpointTicket::new(unreachable_addr).encode().unwrap(),
            )),
        )
        .await
        .expect("failed auxiliary dial must not hang")
        .err()
        .expect("unreachable auxiliary dial must fail");
        assert!(
            matches!(
                error,
                TransportError::Timeout
                    | TransportError::Unavailable(_)
                    | TransportError::Io(_)
                    | TransportError::Closed
            ),
            "unexpected error: {error:?}"
        );
        wait_until_async(
            || live_auxiliary_endpoints(&client) == 0,
            "failed auxiliary dial cleanup",
        )
        .await;
        assert_eq!(client.status().active_connections, 1);
        assert!(client.has_live_connection_to(&server_addr));
        roundtrip_connection(
            primary.as_ref(),
            server_peer.as_ref(),
            b"primary-after-fail",
        )
        .await;

        // A relay-only conflicting target is rejected typed and creates no
        // auxiliary endpoint; the primary connection remains usable.
        let relay_url: ::iroh::RelayUrl = "https://relay.example.invalid".parse().unwrap();
        let relay_addr = EndpointAddr::from_parts(
            server_endpoint_id,
            [::iroh::TransportAddr::Relay(relay_url)],
        );
        let error = client
            .connect(&TransportEndpoint::new(
                IrohEndpointTicket::new(relay_addr).encode().unwrap(),
            ))
            .await
            .err()
            .expect("relay-only conflicting target must fail typed");
        assert!(
            matches!(error, TransportError::Unavailable(_)),
            "expected typed unavailable error, got: {error:?}"
        );
        assert!(error.to_string().contains("direct address"), "got: {error}");
        assert_eq!(live_auxiliary_endpoints(&client), 0);
        assert!(client.has_live_connection_to(&server_addr));
        roundtrip_connection(
            primary.as_ref(),
            server_peer.as_ref(),
            b"primary-after-relay",
        )
        .await;

        primary.close().await.unwrap();
        server_peer.close().await.unwrap();
        client.close().await.unwrap();
        server.close().await.unwrap();
    }

    #[tokio::test]
    async fn accepted_inbound_peer_with_matching_ticket_address_does_not_force_auxiliary() {
        let server_a = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([64; 32]),
        )
        .await
        .unwrap();
        let server_b = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([65; 32]),
        )
        .await
        .unwrap();
        let ticket_a = server_a.transport_endpoint().unwrap();
        let ticket_b = server_b.transport_endpoint().unwrap();

        // A dials B; B accepts the inbound connection.
        let accept_b = tokio::spawn({
            let server = server_b.clone();
            async move { server.accept().await }
        });
        let conn_ab = server_a.connect(&ticket_b).await.unwrap();
        let conn_ba = tokio::time::timeout(Duration::from_secs(5), accept_b)
            .await
            .expect("B inbound accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn_ab.as_ref(), conn_ba.as_ref(), b"inbound").await;
        assert_eq!(live_auxiliary_endpoints(&server_b), 0);

        // B now dials A's ticket. A's inbound source address is its ticket
        // address, so B uses its primary endpoint and creates no auxiliary.
        let accept_a = tokio::spawn({
            let server = server_a.clone();
            async move { server.accept().await }
        });
        let conn_b_out = server_b.connect(&ticket_a).await.unwrap();
        let conn_a_in = tokio::time::timeout(Duration::from_secs(5), accept_a)
            .await
            .expect("A accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn_b_out.as_ref(), conn_a_in.as_ref(), b"reverse").await;
        assert_eq!(
            live_auxiliary_endpoints(&server_b),
            0,
            "matching inbound peer address must not force an auxiliary endpoint"
        );
        assert_eq!(live_auxiliary_endpoints(&server_a), 0);
        assert_eq!(server_b.status().active_connections, 2);

        // Target-specific eviction closes only that dial target's cached
        // connection; the accepted inbound connection for the same identity
        // stays live and usable.
        let addr_a = IrohEndpointTicket::parse(&ticket_a.address)
            .unwrap()
            .endpoint_addr()
            .clone();
        let a_id = NodeKeypair::from_secret_bytes([64; 32]).node_id();
        server_b.evict_connection_to(&addr_a);
        assert!(conn_b_out.is_closed());
        assert!(!conn_ba.is_closed());
        assert!(!server_b.has_live_connection_to(&addr_a));
        assert!(server_b.has_live_connection(a_id));
        assert_eq!(server_b.status().active_connections, 1);
        roundtrip_connection(conn_ab.as_ref(), conn_ba.as_ref(), b"inbound-intact").await;

        conn_ab.close().await.unwrap();
        conn_ba.close().await.unwrap();
        conn_b_out.close().await.unwrap();
        conn_a_in.close().await.unwrap();
        server_a.close().await.unwrap();
        server_b.close().await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_conflicting_same_node_id_targets_connect_to_their_servers() {
        let server_key = NodeKeypair::from_secret_bytes([66; 32]);
        let range = free_loopback_range(2, &[]);
        let server1 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.start,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let server2 = IrohTransport::bind(
            &IrohTransportConfig {
                port: range.end,
                ..direct_loopback_config()
            },
            &server_key,
        )
        .await
        .unwrap();
        let ticket1 = server1.transport_endpoint().unwrap();
        let ticket2 = server2.transport_endpoint().unwrap();
        let client = IrohTransport::bind(
            &direct_loopback_config(),
            &NodeKeypair::from_secret_bytes([67; 32]),
        )
        .await
        .unwrap();

        let accept1 = tokio::spawn({
            let server = server1.clone();
            async move { server.accept().await }
        });
        let accept2 = tokio::spawn({
            let server = server2.clone();
            async move { server.accept().await }
        });
        let (first, second) = tokio::join!(client.connect(&ticket1), client.connect(&ticket2));
        let conn1 = first.unwrap();
        let conn2 = second.unwrap();
        let peer1 = tokio::time::timeout(Duration::from_secs(5), accept1)
            .await
            .expect("server1 accept timeout")
            .unwrap()
            .unwrap();
        let peer2 = tokio::time::timeout(Duration::from_secs(5), accept2)
            .await
            .expect("server2 accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(conn1.as_ref(), peer1.as_ref(), b"concurrent-one").await;
        roundtrip_connection(conn2.as_ref(), peer2.as_ref(), b"concurrent-two").await;
        assert_eq!(client.status().active_connections, 2);
        assert_eq!(live_auxiliary_endpoints(&client), 1);

        conn1.close().await.unwrap();
        conn2.close().await.unwrap();
        peer1.close().await.unwrap();
        peer2.close().await.unwrap();
        client.close().await.unwrap();
        server1.close().await.unwrap();
        server2.close().await.unwrap();
    }

    #[tokio::test]
    async fn relay_mode_validation_rejects_invalid_configuration() {
        let keypair = NodeKeypair::from_secret_bytes([10; 32]);
        let mut config = IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::Configured,
            relay_urls: vec!["http://relay.example.org".into()],
            ..Default::default()
        };
        assert!(IrohTransport::bind(&config, &keypair).await.is_err());
        config.relay_urls = vec!["https://relay.example.org".into()];
        config.enabled = false;
        assert!(matches!(
            IrohTransport::bind(&config, &keypair).await,
            Err(TransportError::Unavailable(_))
        ));
    }

    struct RelayTestServer {
        server: Option<::iroh_relay::server::Server>,
        url: RelayUrl,
        cert_der: Vec<u8>,
    }

    impl RelayTestServer {
        async fn spawn() -> Self {
            use iroh_relay::server::{
                CertConfig, RelayConfig as RelayServerConfig, Server as RelayServer, ServerConfig,
                TlsConfig,
            };
            let (certs, server_config) =
                iroh_relay::server::testing::self_signed_tls_certs_and_config();
            let cert_der = certs.first().expect("relay certificate").to_vec();
            let tls = TlsConfig::new(
                (std::net::Ipv4Addr::LOCALHOST, 0),
                CertConfig::Manual { server_config },
            );
            let mut relay = RelayServerConfig::new((std::net::Ipv4Addr::LOCALHOST, 0));
            relay.tls = Some(tls);
            relay.key_cache_capacity = Some(1024);
            let mut config = ServerConfig::default();
            config.relay = Some(relay);
            config.quic = None;
            let server = RelayServer::spawn(config).await.expect("spawn local relay");
            let url = server.https_url().expect("local relay https url");
            Self {
                server: Some(server),
                url,
                cert_der,
            }
        }

        async fn shutdown(&mut self) {
            if let Some(server) = self.server.take() {
                let _ = server.shutdown().await;
            }
        }
    }

    fn relay_test_config(url: &RelayUrl) -> IrohTransportConfig {
        IrohTransportConfig {
            enabled: true,
            relay_mode: IrohRelayMode::Configured,
            relay_urls: vec![url.to_string()],
            bind_addr: Some("127.0.0.1".into()),
            ipv4: true,
            ipv6: false,
            port: 0,
            ..Default::default()
        }
    }

    async fn bind_relay_test_transport(
        seed: u8,
        config: &IrohTransportConfig,
        relay_cert: Vec<u8>,
    ) -> Arc<IrohTransport> {
        IrohTransport::bind_with_options(
            config,
            &NodeKeypair::from_secret_bytes([seed; 32]),
            IrohBindOptions {
                extra_tls_roots: vec![relay_cert],
                connect_timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
        )
        .await
        .expect("bind relay test transport")
    }

    #[tokio::test]
    async fn configured_relay_ticket_advertises_relay_before_online_and_mixed_ticket_uses_primary()
    {
        let mut relay = RelayTestServer::spawn().await;
        let config = relay_test_config(&relay.url);
        let server = bind_relay_test_transport(210, &config, relay.cert_der.clone()).await;
        let client = bind_relay_test_transport(211, &config, relay.cert_der.clone()).await;

        // Tickets captured immediately after bind (as standalone CLI runtimes
        // do) must already carry the configured relay URL.
        let server_ticket = server.transport_endpoint().unwrap();
        let client_ticket = client.transport_endpoint().unwrap();
        for (label, ticket) in [("server", &server_ticket), ("client", &client_ticket)] {
            let parsed = IrohEndpointTicket::parse(&ticket.address).unwrap();
            assert!(
                parsed
                    .endpoint_addr()
                    .relay_urls()
                    .any(|url| url == &relay.url),
                "{label} ticket must advertise the configured relay before online: {:?}",
                parsed.endpoint_addr()
            );
            assert!(
                parsed.endpoint_addr().ip_addrs().next().is_some(),
                "{label} ticket must keep its direct address"
            );
        }

        server.wait_online(Duration::from_secs(5)).await.unwrap();
        client.wait_online(Duration::from_secs(5)).await.unwrap();

        // Server dials the client's mixed relay+direct ticket first so the
        // client accepts an inbound connection from the server identity.
        let accept_inbound = tokio::spawn({
            let client = client.clone();
            async move { client.accept().await }
        });
        let server_conn = server.connect(&client_ticket).await.unwrap();
        let inbound = tokio::time::timeout(Duration::from_secs(5), accept_inbound)
            .await
            .expect("inbound accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(server_conn.as_ref(), inbound.as_ref(), b"inbound-relay").await;

        // The client now dials back to the same identity's mixed ticket. It
        // must use the primary endpoint (relay-capable) rather than a
        // direct-only auxiliary endpoint.
        let accept_outbound = tokio::spawn({
            let server = server.clone();
            async move { server.accept().await }
        });
        let client_conn =
            tokio::time::timeout(Duration::from_secs(5), client.connect(&server_ticket))
                .await
                .expect("outbound connect timeout")
                .expect("client must reach server with a mixed relay+direct ticket");
        assert_eq!(
            live_auxiliary_endpoints(&client),
            0,
            "mixed relay+direct ticket after inbound must use the primary endpoint"
        );
        let server_peer = tokio::time::timeout(Duration::from_secs(5), accept_outbound)
            .await
            .expect("outbound accept timeout")
            .unwrap()
            .unwrap();
        roundtrip_connection(
            client_conn.as_ref(),
            server_peer.as_ref(),
            b"outbound-relay",
        )
        .await;

        client_conn.close().await.unwrap();
        server_peer.close().await.unwrap();
        inbound.close().await.unwrap();
        server_conn.close().await.unwrap();
        client.close().await.unwrap();
        server.close().await.unwrap();
        relay.shutdown().await;
    }
}
