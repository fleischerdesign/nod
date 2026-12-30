# ADR-065: Iroh Transport, Self-Hosted Relays and Optional TLS Gateway Fallback

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-023 (TCP reachability and SSH multiplexing — historical), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-064 (node protocol and identity), ADR-067 (SSH-free execution), ADR-070 (verification and performance), ADR-072 (opt-in cache HTTP frontend), ADR-073 (cache peer protocol), ADR-093 (standalone serving port range), [iroh-transport-and-network.spec.md](../spec/iroh-transport-and-network.spec.md)

## Context

SSH was the only remote transport and required an SSH daemon, port 22 and host
profiles; `nix copy --to ssh://` and Git-over-SSH coupled execution to it. The
migration goal was to remove SSH from the nod core and use Iroh (QUIC, Ed25519
NodeId identity, relay-assisted NAT traversal/holepunching) as the nodal
transport, with a generic same-protocol fallback over outbound 443 for
networks that block UDP/QUIC. The transport had to stay behind the
transport-neutral ports, respect strict/self-hosted operation (no public relay
dependency, no inbound TCP listener), and keep limits, backpressure, relay
failover and reconnection observable and typed.

## Decision

### 1. Iroh transport adapter

`infrastructure::transport::iroh::IrohTransport` implements the
transport-neutral `TransportPort`/`ConnectionPort`/`StreamPort` ports:

- One endpoint per node runtime using the node Ed25519 keypair as its secret
  key, so the Iroh `EndpointId` equals the nod `NodeId`; endpoint tickets
  (`nod-iroh:v1:<base64url JSON EndpointAddr>`) carry public endpoint id,
  direct addresses and/or relay URL, never private keys. Ticket parsing also
  accepts a raw 64-hex node id or an endpoint-address JSON.
- One QUIC connection per peer reused across sessions; independent multiplexed
  bidirectional streams carry length-prefixed frames with bounded per-stream
  queues (backpressure). Connections/streams are bounded by configured limits
  (defaults: 64 connections, 128 streams per connection, 60 s idle timeout,
  10 s connect timeout). The accept loop keeps a connection while any stream
  is active and only reaps completely idle connections; a client that reuses a
  stale cached connection and hits handshake failure evicts it and retries
  once on a fresh connection. Connection loss/network change tears down
  streams and the next operation reconnects; relay outage events degrade to
  direct connectivity where reachable and fall back/back off with typed
  errors.
- Config (`node.toml` `[transport.iroh]` and NixOS `nod.node.transport.iroh`):
  `enabled` (off by default), `relay_mode` (`disabled`, `direct_only` default,
  `configured`, `default`), `relay_urls` (required HTTPS list for
  `configured`, failover between them), `relay_tls_roots` (absolute CA
  certificate files PEM/DER trusted for configured self-hosted relays; only
  with `configured`), `discovery.enabled` (off by default) + `discovery.urls`,
  `bind_addr`, `ipv4`, `ipv6` (at least one), `port` (0 ephemeral), optional
  `standalone_port_range` (bounded 16-port inclusive range for short-lived
  standalone CLI serving endpoints; ADR-093), optional limits/timeouts and
  `alpn` (default `nod-node/1`).
- Relay modes: `disabled`/`direct_only` use no relay; `configured` uses the
  configured relay URLs with failover; `default` is the only mode that may
  select public n0 relays and must be explicitly opted in. Tests and
  self-hosted defaults never depend on public relays. Relays forward
  encrypted QUIC packets and cannot read payload; discovery is explicit, not a
  mandatory public DHT.
- Network model: Iroh opens UDP sockets only. The transport creates no
  inbound TCP listener; the only opt-in inbound TCP listener in nod is the
  separate Nix HTTP binary-cache compatibility frontend (`[cache.http]`,
  disabled by default; ADR-072). Firewall guidance: allow outbound UDP/QUIC to
  configured relays and peers; inbound UDP is optional and only improves
  direct/holepunch success; outbound-only networks work through a configured
  relay. Strict Iroh-only deployments that leave TLS fallback disabled cannot
  traverse networks that block UDP/QUIC.
- Endpoint port lifecycle: `IrohPortPolicy` separates the stable daemon
  endpoint, short-lived standalone CLI serving endpoints and outbound-only
  clients (ADR-093). The daemon (`Fixed`) binds the configured stable bind
  address/port exclusively because peers reach it through the advertised
  inventory/flake `peerEndpoint`, and never falls back; a conflict maps to a
  typed `TransportError::AddressInUse` naming the address/port with
  remediation hints (stop the conflicting process, change
  `transport.iroh.bind_addr`/`port`, or configure a standalone range).
  Short-lived standalone CLI serving endpoints bind the first free port in
  the bounded configured `transport.iroh.standalone_port_range`
  (`FirstFreeInRange`, ascending, retrying only address-in-use, exhaustion
  mapped to typed `StandalonePortsExhausted`) or keep the configured fixed
  port when unset (port `0` stays ephemeral); their actual endpoint ticket is
  authoritative and propagated in-band, and all standalone serving paths bind
  through one shared helper. Outbound-only client endpoints with no attached
  accept loop or storage serving (for example the lazy one-shot CLI remote
  client) bind an ephemeral local UDP port (`0` through
  `IrohPortPolicy::Ephemeral`) while preserving the configured bind IP,
  IPv4/IPv6 family, relay mode, discovery and node identity; their peers are
  dialed using each peer's advertised `NodeAddr`.
- Relay status/events (`RelayConnected`, `RelayDegraded`, `RelayRecovered`,
  `FallbackSuggested`) and a secret-free metadata snapshot (ready, node id,
  ticket, relay mode/URLs/states, active connections) feed transport
  descriptors in the node snapshot. The endpoint can mount additional protocol
  handlers (used by `iroh-blobs`, ADR-066); ALPN `iroh_blobs::ALPN` is only
  advertised when artifacts are enabled.

### 2. Optional TLS gateway fallback transport

`infrastructure::transport::tls::TlsFallbackTransport` implements the same
ports over outbound-only mTLS/HTTPS HTTP/2 (default port 443, ALPN `h2`):

- Each HTTP/2 stream carries the same length-prefixed `nod-node/1` frames; the
  node protocol handshake remains the authoritative NodeId proof.
- The client certificate is minted from the node Ed25519 keypair for the mTLS
  handshake; server verification uses configured pinned CA certificate file
  (`trust_anchor`, PEM/DER) or compiled-in Mozilla roots when unset.
- Config `[transport.tls_fallback]`: `enabled` (off by default; enabling
  requires `endpoint` HTTPS URL), `endpoint`, optional `server_name`,
  `trust_anchor`, `timeout_secs` (default 10). It opens no listener.
- It is a fallback adapter behind the same protocol/ports and conformance
  suite; it is not SSH and has no separate feature set. Strict Iroh-only
  deployments simply leave it disabled.

### 3. No SSH and no TCP listener

SSH transport/adapters, `SshProfile`, `ssh_args`/`NOD_SSHOPTS`, SSH bridge and
remote-builder integration are removed from nod. Bootstrap, enrollment-token
delivery and rescue when a node is unreachable remain out of band (NixOS
module/image/installer/console/operator's external tools); nod does not repair
an unreachable node. No inbound TCP listener is opened by any transport (the
separate opt-in cache HTTP frontend is not a transport; ADR-072);
metrics/events/control are served over the local Unix socket and the node
protocol.

### 4. Conformance and limits

The same transport conformance suite runs against in-process, UDS, Iroh direct
loopback, local self-hosted relay and TLS fallback; tests cover connection
reuse/reconnect, stream/connection limits, invalid/closed/unreachable errors,
idle timeout, local relay outage/fail-closed events and relay failover.
Network-change/NAT-traversal/IPv6-only behavior is tested at the loopback/local
relay level; WAN/public-relay behavior is a documented deferral
(`docs/verification-matrix.md`).

## Consequences

- Nodes need no SSH daemon, open port or user account for nod operations; a
  NodeId identity and configured relay/direct endpoints are sufficient.
- Self-hosted operation works with direct/LAN or self-hosted relays (with
  configurable CA roots); no public relay is contacted unless explicitly
  configured.
- UDP-blocked networks have an optional outbound TLS fallback carrying the
  identical protocol; strict deployments can disable it and document the
  network requirement.
- Relay outage or NAT failure produces typed transport errors/events and
  reconnection; operations remain idempotent and can retry.
- One-shot CLI clients on a host running `nod-daemon` no longer collide with
  the daemon's advertised fixed Iroh port; standalone CLI serving runtimes can
  bind a bounded `standalone_port_range` with in-band ticket addressing
  (ADR-093), while conflicts without a range remain explicit typed
  configuration errors instead of obscure bind failures.
- Iroh pre-1.0/relay operational behavior remains a dependency and is
  documented with limitations.

## Rejected alternatives

- **Keep SSH alongside Iroh** — conflicts with removing SSH and creates two
  security/execution models; nod has no SSH adapter.
- **Run a TCP listener or reverse tunnel by default** — expands attack surface
  and firewall requirements; outbound QUIC + optional outbound TLS are enough.
- **Mandatory public relays/default discovery** — violates self-hosted parity
  and privacy; public mode requires explicit opt-in.
- **Make the TLS fallback a different protocol/feature set** — would split
  conformance and security semantics; the same protocol/handshake/error model
  runs over both transports.
- **Punching holes via external tooling or SSH port forwarding** — not a nod
  transport; operators can still use out-of-band tools for rescue outside nod.

## Implementation

`nod-infrastructure/src/transport/{iroh,tls,uds,memory,mod}.rs`,
`nod-node/src/daemon/transports.rs`, `nod-domain/src/node_config.rs`
(transport config validation), `nod-infrastructure/src/node_protocol.rs`
(endpoint/session use), `nod-testkit` conformance and TLS gateway helpers,
`tests/nixos/vm-fleet.nix` (local relay) and `tests/nixos/vm-daemon.nix`
(TLS fallback harness). See
[iroh-transport-and-network.spec.md](../spec/iroh-transport-and-network.spec.md).
