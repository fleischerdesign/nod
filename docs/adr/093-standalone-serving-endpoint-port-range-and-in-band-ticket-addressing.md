# ADR-093: Standalone Serving Endpoint Port Range and In-Band Ticket Addressing

- **Status:** Accepted
- **Date:** 2026-12-30
- **Deciders:** maintainers
- **Related:** ADR-048 (daemon runtime and control protocol), ADR-050 (fleet ownership and deployment locks), ADR-065 (Iroh transport, relays and TLS fallback), ADR-084 (store-path distribution), [iroh-transport-and-network.spec.md](../spec/iroh-transport-and-network.spec.md)

## Context

A host that runs `nod-daemon` has a stable serving endpoint on the configured
`transport.iroh` bind address/port (typically UDP 4100). The daemon's stable
port is part of the advertised inventory/flake `peerEndpoint`, so remote peers
must keep reaching that exact endpoint.

One-shot CLI commands that need a serving endpoint (for example `nod store
pull`, `nod store serve`, `nod cache serve`, `nod build`/distributed-build
artifact transfer, and `Apply`/prepare phases using the artifact/store-path
runtime) sometimes run on the same host while the daemon is active. A
short-lived serving endpoint does not need a stable configured port: its
identity and reachability are conveyed in-band through its actual endpoint
ticket/source tickets in capability results, `StoreClosureRef`/pull permits
and artifact graph references. Requiring the one-shot CLI to bind the
daemon's fixed port makes those commands fail with `AddressInUse` even though
the host only needs one daemon endpoint plus one bounded transient endpoint.

## Decision

### 1. Endpoint roles

The transport models three port-selection roles through one typed policy
(`IrohPortPolicy`):

- **Stable (daemon):** `Fixed`. Bind the configured bind address/port
  exactly, exclusively, and never fall back. The daemon always keeps the
  configured `port` (even if `standalone_port_range` is set), because peers
  reach it through the inventory/flake `peerEndpoint`. `AddressInUse` maps to
  the typed `TransportError::AddressInUse` naming the configured
  address/port with remediation hints; it never silently moves.
- **Short-lived serving (one-shot CLI runtime with inbound serving):**
  `FirstFreeInRange(range)` when `standalone_port_range` is configured;
  otherwise `Fixed` (or an ephemeral bind when the configured `port = 0`).
  Binds the configured bind IP/families, relay mode, discovery, identity,
  ALPNs and limits. The actual endpoint ticket is authoritative and is
  propagated in-band (store/artifact `local_ticket`, source tickets, pull
  permits, serve outputs). If `port = 0` and no range is set, the existing
  ephemeral behavior is preserved.
- **Client-only (lazy outbound client):** `Ephemeral` (UDP port `0`,
  preserving bind IP/families, relay/discovery, identity and ALPNs). This is
  the existing lazy `IrohRemoteNodePort` behavior and never serves inbound
  traffic.

Precedence for a short-lived serving runtime:

1. `standalone_port_range` set → bind the first free port in the inclusive
   range in ascending order (never the configured fixed port).
2. `standalone_port_range` unset and `port != 0` → bind the configured fixed
   port (current behavior; conflict is a typed `AddressInUse`).
3. `standalone_port_range` unset and `port = 0` → bind an ephemeral UDP port.

### 2. Configuration and validation

New optional field under `transport.iroh`:

- TOML: `standalone_port_range = { start = 4101, end = 4109 }`
- Flake/NixOS JSON camelCase: `standalonePortRange = { start = 4101; end = 4109; }`
  projected by the NixOS module as `transport.iroh.standalonePortRange`.
- Default: unset (`None`), preserving current behavior.

Strict validation (domain `NodeConfig` and NixOS module assertions):

- `start >= 1`, `end <= 65535`, `start <= end` (inclusive endpoints);
- bounded span, `end - start + 1 <= MAX_STANDALONE_PORT_RANGE_PORTS` (16);
- no overlap with a non-zero configured `port` (reject with a typed config
  error naming the range and port);
- unknown fields are rejected in both TOML and Nix JSON adapters.

The NixOS module exposes `options.nod.node.transport.iroh.standalonePortRange`
as `nullOr { start; end; }` and adds assertions mirroring the validation
constraints. Because the module renders strict `node.toml`, the default null
is omitted from the generated file.

### 3. Transport binding algorithm

`IrohTransport::bind_with_options` accepts `IrohPortPolicy` instead of the
boolean `ephemeral_port` option:

- `Fixed`: try `config.port` exactly. A non-zero configured port maps
  address-in-use to `TransportError::AddressInUse { address }`; `port = 0`
  retains its ephemeral meaning.
- `Ephemeral`: bind UDP port `0`.
- `FirstFreeInRange(range)`: iterate candidate ports ascending. For each
  candidate build a fresh endpoint (fresh socket/tasks, same identity,
  bind IP/families, relay/discovery, ALPNs, connection/stream/idle limits)
  and bind all configured families for that same candidate atomically.
  Retry the next candidate **only** when the bind error is address-in-use
  (`BindError::Sockets` with `ErrorKind::AddrInUse`). Non-`AddrInUse` errors
  fail immediately with context (never masked as exhaustion). If all
  candidates are occupied,
  return `TransportError::StandalonePortsExhausted { bind_address, range,
  tried }` with a message naming the bind IP, configured range, tried ports,
  stop-conflicting-process, widen-range and firewall/config hints. Failed
  attempts leave no leaked socket or task; the chosen endpoint's ticket and
  `endpoint_addr` advertise the actual bound port.
- Dual-stack (`ipv4 = true, ipv6 = true` without `bind_addr`): both
  configured families use the same candidate port; an address-in-use on
  either family retries the whole next candidate instead of mixing ports.
- `AddressInUse` wording covers both daemon startup and standalone CLI
  runtimes (checks for conflicting process, bind address/port change, and
  standalone range/firewall hint). Existing transport methods, status,
  close idempotency and typed error mapping are unchanged.

### 4. Single composition helper and ticket propagation

One shared helper `bind_standalone_serving_transport(config, keypair,
additional_alpns)` selects the standalone serving policy from `NodeConfig`,
binds exactly once, logs chosen policy/port/range (secret-free tracing) and
returns the shared transport. All standalone serving paths use it:

- `Governance::production_with_node_config_and_artifacts` binds one endpoint
  with the union of required ALPNs (default `nod-node/1`, plus
  `iroh_blobs::ALPN` when artifacts are enabled) and shares it across
  `RuntimeArtifacts`, `RuntimeStorePath` and `NodeProtocolServer`; duplicate
  binding branches are removed;
- `start_store_path_runtime` (`nod store` CLI/MCP);
- `RuntimeArtifacts::start_standalone_iroh` (delegates to the helper);
- standalone cache runtime (`nod cache`).
- The daemon `RuntimeTransports::start` stays `Fixed` (no fallback); the lazy
  client stays `Ephemeral`.

The artifact/store services read the actual bound transport ticket into
`local_ticket`; `StoreClosureRef.source_ticket`, `StoreClosureSource` and
pull-permit sources all use the actual ticket, never the configured fixed
port. Earlier-wave store-source assembly excludes the local node (by
`is_self` and explicit local node id) so a configured inventory
`peerEndpoint` cannot shadow or duplicate the runtime's actual ticket; source
ordering also drops any earlier entry for the local node id. Runtime-owned
serving endpoints are closed by the CLI runtime shutdown; `AppContext`'s lazy
client shutdown only owns/closes its own ephemeral endpoint.

### 5. Trust, security and firewall

The standalone range endpoint uses the same node Ed25519 identity, ALPNs,
node-protocol handshake, tenant/trust-domain checks, peer grants, artifact
store trust, signed manifests/permits and authorization as the daemon
endpoint. There is no new authentication or trust model; the endpoint ticket
remains public addressing metadata with no secret material. The risk is only
firewall surface, bounded by the maximum span of 16 UDP ports:

- open the configured `[start, end]` UDP range only to fleet peers over the
  mesh/trusted network, not to the public internet;
- keep the daemon's stable port (for example 4100) exposed per existing
  fleet rules and the bounded range (for example 4101–4109) as the only
  additional inbound UDP allowance for one-shot CLI serving;
- no range (default) keeps the existing fixed-port firewall requirement.

### 6. Compatibility and rollout

`standalone_port_range` is a new optional field, but `NodeConfig` and the
Nix/module boundaries are strict (`deny_unknown_fields`). Older nod binaries
reject a config containing the new field. Rollout therefore upgrades the
coordinator and host nod binaries first (coordinator-first, then hosts), and
only then enables `standalonePortRange` in the flake/NixOS module or
`node.toml`. With the field unset, behavior and schema semantics remain
backward compatible; the schema snapshot changes additively.
Regenerate the node-config schema snapshot when changing the field.

### 7. Rejected alternatives

- **Daemon control delegation for CLI serving:** routing every one-shot CLI
  publication/transfer through the daemon control socket would couple
  one-shot commands to daemon liveness, approval/state routing and daemon
  release cycles; it does not help hosts where the daemon is stopped but the
  configured port is otherwise occupied or when a CLI command intentionally
  runs standalone.
- **Daemon publish proxy:** daemon-owned proxy/publish endpoints would need a
  new control protocol operation, backpressure/lifecycle semantics and
  would not serve artifact/build transfers that run in the CLI process.
- **Arbitrary ephemeral firewall range:** OS-assigned ephemeral ports span
  large dynamic ranges that cannot be opened predictably in a firewall; a
  small bounded configured range is auditable and actionable.
- **`SO_REUSEPORT` port sharing:** would make multiple processes race for
  datagrams and break node-identity/auth association and daemon exclusivity;
  no shared socket between daemon and CLI.
- **Stopping the daemon to run a one-shot CLI:** disrupts fleet control,
  coordination and long-lived peer connections; also fails to solve
  concurrent CLI invocations.

### 8. Limits and edge cases

- Range span is bounded to 16 ports; exhausting it is a typed
  `StandalonePortsExhausted` error (not silent fallback outside the range or
  to an arbitrary ephemeral port).
- The daemon `port` and standalone range must not overlap when `port != 0`;
  `port = 0` with a range uses the range, not an OS ephemeral port.
- Two concurrent standalone runtimes on the same host consume successive
  free range ports; each ticket carries its own actual port.
- The range is used only for short-lived serving runtimes; outbound-only
  clients remain ephemeral and daemon stable port remains Fixed.
- Firewall changes are deployment configuration (release phase), not
  automatic socket/firewall mutation by nod.

## Implementation

`crates/nod-domain/src/{node_config.rs,ports/transport.rs}`,
`crates/nod-infrastructure/src/transport/iroh.rs`,
`crates/nod-infrastructure/src/artifacts/runtime.rs`,
`crates/nod-engine/src/wiring.rs`,
`crates/nod-node/src/daemon/transports.rs`,
`src/commands/cache.rs`,
`crates/nod-application/src/{gitops_plan.rs,execution.rs}`,
`modules/nixos/default.nix`, `flake.nix`, schema snapshot
`docs/reference/schemas/node-config.schema.json`, and
[iroh-transport-and-network.spec.md](../spec/iroh-transport-and-network.spec.md).
