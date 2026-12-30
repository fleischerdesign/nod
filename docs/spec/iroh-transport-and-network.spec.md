# nod — Iroh Transport, Relay, TLS Fallback and Network Behavior Specification

> Gherkin feature specification for ADR-065
> (`../adr/065-iroh-transport-relays-and-tls-fallback.md`) and ADR-093
> (`../adr/093-standalone-serving-endpoint-port-range-and-in-band-ticket-addressing.md`):
> endpoint/ticket identity, relay modes/self-hosted CA roots/failover,
> direct/UDP behavior, endpoint port roles/standalone range, optional
> outbound mTLS/HTTP2 fallback, limits/backpressure/reconnect and
> conformance. Scenarios are observable against transport fixtures and
> loopback/local self-hosted relay tests; no public relays are required.

---

## Feature: Iroh endpoint and ticket identity

```gherkin
@transport @iroh @adr-065
Feature: One Iroh endpoint per runtime uses the node key as its NodeId

  Scenario: endpoint identity equals NodeId
    Given a node Ed25519 keypair
    When the Iroh endpoint is bound
    Then its endpoint id equals the node id
    And the endpoint ticket starts with `nod-iroh:v1:`
    And the ticket is public addressing metadata carrying the endpoint
      address/relay URL and never private key material or credentials
    And the ticket parses back to the same node id

  Scenario: a connection per peer multiplexes streams
    Given two bound endpoints
    When the client connects and opens multiple streams
    Then one connection is reused per peer
    And independent bidirectional streams carry independent request/response
      frames with bounded per-stream queues/backpressure
    And after connection close the next request reconnects
    And the accept loop keeps a connection open while any stream is active
      (only a completely idle connection is reaped by the idle timer)
    And when a client reuses a stale cached connection and handshake fails,
      it evicts that connection and retries once on a fresh connection

  Scenario: transport limits and errors
    Then configured max_connections and max_streams are enforced
    And default limits are 64 connections, 128 streams, 60s idle timeout and
      10s connect timeout
    And invalid ticket, closed transport and unreachable peer map to typed
      TransportError values
    And an idle connection closes after the idle timeout
```

---

## Feature: Relay and network behavior

```gherkin
@transport @relay @adr-065
Feature: Relay use is explicit, failover-capable and never reads payload

  Scenario Outline: relay mode selection
    Given `relay_mode = <mode>`
    Then `<behavior>`

    Examples:
      | mode          | behavior                                      |
      | disabled      | no relay is used                              |
      | direct_only   | default; direct connections only, no relay    |
      | configured    | uses configured HTTPS `relay_urls` with failover |
      | default       | explicitly opts in to public n0 relays       |

  Scenario: configured relay validation
    Then `configured` requires non-empty https `relay_urls`
    And `relay_urls` is rejected for other modes
    And `relay_tls_roots` (absolute CA file paths) is accepted only with
      `configured`
    And discovery is disabled by default and optional URLs are validated

  Scenario: bind and address options
    Then bind_addr is validated as IP and must match enabled ipv4/ipv6
    And both ipv4 and ipv6 cannot be disabled together
    And port 0 selects an ephemeral UDP port
    And alpn defaults to `nod-node/1` and is validated when set

  Scenario: standalone serving port range validation
    Then `transport.iroh.standalone_port_range` (NixOS
      `standalonePortRange`) is optional and unset by default
    And when set its inclusive `{ start, end }` ports require start >= 1,
      end <= 65535, start <= end, at most 16 ports, and no overlap with a
      non-zero configured `port`
    And unknown fields are rejected in TOML and Nix JSON/options

  Scenario: serving endpoint and outbound client port selection
    Given a configured fixed bind address/port
    When the daemon (`Fixed` policy) binds while another process owns the port
    Then binding fails with a typed `AddressInUse` error naming the configured
      address/port and hinting to use the daemon control/rollout path, stop the
      conflicting process, configure a standalone range, or change the node
      config
    And the daemon never falls back to the standalone port range
    When a standalone CLI serving runtime binds with
      `standalone_port_range` configured
    Then it tries inclusive range ports in ascending order and binds the
      first free port preserving bind IP/families, relay mode, discovery,
      identity, ALPNs and limits
    And it retries only on address-in-use (non-address-in-use errors fail
      immediately with context), tries a dual-stack candidate atomically,
      leaves no leaked sockets/tasks on failed attempts, and reports typed
      `StandalonePortsExhausted` (bind address, range, tried ports, hints)
      when every candidate is occupied
    And the bound endpoint ticket advertises the actual chosen port and is
      propagated in-band as local/source ticket
    When a standalone CLI serving runtime binds without a range while another
      process owns the configured fixed port
    Then binding fails with the same typed `AddressInUse` error and never
      silently falls back
    When the configured `port = 0` with no range is used for a standalone
      serving runtime
    Then it binds an ephemeral UDP port as before
    When an outbound-only lazy CLI client endpoint binds with the occupied
      configured port
    Then it uses the `Ephemeral` policy and binds an ephemeral local UDP port
      (0) preserving the configured bind IP, IP family, relay mode, discovery
      and identity
    And it can dial peers while a local nod-daemon keeps the fixed port
    And all one-shot standalone serving paths share one helper and one
      endpoint per runtime (artifact blobs ALPN union included)

  Scenario: relay outage, failover and status events
    Given a node configured with one/multiple local relays
    When the relay connection is lost
    Then a `RelayDegraded` event is emitted with the relay URL/error
    And the endpoint degrades to direct paths when reachable or fails closed
      with typed errors/fallback suggestion
    And with multiple configured relays a surviving relay is used (failover)
    And `RelayConnected`/`RelayRecovered` events are emitted when state
      recovers
    And transport status exposes ready/node id/ticket/relay mode/relay states/
      active connections
    And relay metadata exposed in status is secret-free

  Scenario: no relay payload visibility and no inbound TCP listener
    Then relays carry encrypted QUIC packets and cannot read payload
    And the transport opens UDP sockets only
    And the transport creates no inbound TCP listener (the separate opt-in
      Nix HTTP binary-cache frontend `[cache.http]`, default off, is the only
      opt-in inbound TCP listener in nod; ADR-072)
    And public relays are never used unless relay_mode is explicitly `default`
```

---

## Feature: Optional TLS gateway fallback

```gherkin
@transport @tls @adr-065
Feature: Outbound mTLS/HTTP2 fallback carries the identical node protocol

  Scenario: fallback configuration validation
    Then `transport.tls_fallback.enabled = true` requires an https endpoint
    And optional server_name/trust_anchor/timeout_secs are validated
    And the fallback is off by default

  Scenario: fallback connection behavior
    Given an enabled TLS fallback endpoint and node keypair
    When a peer is contacted over the fallback transport
    Then the client uses an outbound HTTP/2 connection over TLS on port 443
    And it presents a client certificate derived from the node key
    And it verifies the gateway against the configured CA file or compiled
      Mozilla roots
    And each HTTP/2 stream carries the same length-prefixed frames and node
      protocol handshake
    And no listener is opened and strict Iroh-only deployments stay without
      this adapter

  Scenario: conformance parity
    Given the transport conformance suite
    When it runs over in-process, UDS, Iroh direct loopback, Iroh local relay
      and TLS fallback
    Then every transport passes the identical semantics suite
```

---

## Feature: Documented network limits

```gherkin
@transport @network @adr-065
Feature: Deployment network requirements and test limits are explicit

  Scenario: firewall guidance
    Then outbound UDP/QUIC to configured relays and peers is required
    And inbound UDP is optional and only improves direct/holepunching
    And outbound-only networks work through a configured relay
    And when standalone_port_range is configured the bounded UDP range (at most
      16 ports) may be opened only to fleet peers over the mesh/trusted
      network in addition to the stable daemon port, with the same node
      identity/ALPN/protocol auth
    And TLS fallback is the option when UDP/QUIC is blocked and enabled

  Scenario: tested scope
    Then tests cover loopback direct, local self-hosted relays, outage/
      failover, reconnect and TLS fallback via loopback test gateway
    And OS-level network changes, NAT rebinding/CGNAT and IPv6-only
      environments are documented deferrals requiring host/VM harnesses
    And no public relay or WAN benchmark is part of the normal test gate
```
