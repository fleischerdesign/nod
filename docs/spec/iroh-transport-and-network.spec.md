# nod — Iroh Transport, Relay, TLS Fallback and Network Behavior Specification

> Gherkin feature specification for ADR-065
> (`../adr/065-iroh-transport-relays-and-tls-fallback.md`): endpoint/ticket
> identity, relay modes/self-hosted CA roots/failover, direct/UDP behavior,
> optional outbound mTLS/HTTP2 fallback, limits/backpressure/reconnect and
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

  Scenario: serving endpoint and outbound client port selection
    Given a configured fixed bind address/port
    When a serving runtime (daemon or standalone CLI artifact/store serving
      endpoint) binds while another process already owns the port
    Then binding fails with a typed address-in-use error naming the configured
      address/port and hinting to use the daemon control/rollout path, stop the
      conflicting process, or change the node config
    And it never silently falls back to a port peers cannot reach
    When an outbound-only lazy CLI client endpoint binds with the occupied
      configured port
    Then it binds an ephemeral local UDP port (0) preserving the configured
      bind IP, IP family, relay mode, discovery and identity
    And it can dial peers while a local nod-daemon keeps the fixed port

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
    And TLS fallback is the option when UDP/QUIC is blocked and enabled

  Scenario: tested scope
    Then tests cover loopback direct, local self-hosted relays, outage/
      failover, reconnect and TLS fallback via loopback test gateway
    And OS-level network changes, NAT rebinding/CGNAT and IPv6-only
      environments are documented deferrals requiring host/VM harnesses
    And no public relay or WAN benchmark is part of the normal test gate
```
