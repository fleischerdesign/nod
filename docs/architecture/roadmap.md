# nod — Architecture Roadmap

> **Status:** Current — implemented `nod` v3 capabilities. Historical SSH/agentless entries in older ADRs/specs are superseded by the Iroh transport migration.

## Implemented capabilities

### Lifecycle and fleet operations
- `nod switch`, `nod test`, `nod boot`, `nod build`, `nod plan`, `nod diff`, `nod drift`,
  `nod rollback`, `nod status`: target selection `[TARGET/GLOB] [--tag] [--role] [--all]`,
  rollout strategies (all/canary/batch), DAG dependency waves, canary gates and
  maintenance windows.
- Remote execution goes through capability-aware routing over the node protocol;
  activation/rollback/health run locally on the target under `/run/nod/deploy.lock`.
- `nod exec` is an argv-only `exec.command` capability (disabled by default,
  policy/approval gated, no PTY, not MCP-exposed).

### Node runtime and transport
- Unified `nod` binary / `nod daemon` runtime with systemd unit, private/shared state
  permissions, UDS control socket and peer-credential authorization.
- Transport-neutral node protocol with version/feature negotiation, handshake,
  operation/stream/control messages, idempotency journal, safe cancellation and
  bounded in-flight limits.
- Iroh QUIC transport (`nod-iroh:v1` tickets, NodeId identity, configured/self-hosted
  relays, relay failover, direct loopback/LAN, connection/stream limits, reconnect),
  optional outbound mTLS/HTTP2 TLS fallback; no inbound TCP listener and no SSH adapter.
- Conformance suite runs identically over in-process, UDS, Iroh direct, Iroh local
  relay and TLS fallback transports.

### Artifacts and store
- Content-addressed manifests, BLAKE3 chunking, `iroh-blobs` transfer with bounded
  parallel pulls, resume after partial failure, `nix-store --export/--import` adapters,
  closure/Nix-signature verification, GC roots, disk-space preflight and optional HTTP
  cache source.
- `store.pull`, `store.serve`, `cache.serve` capabilities.

### Security, policy, approvals, audit
- Ed25519 node identity, enrollment/rotation/revocation, trust anchors, tenant/trust
  domain binding, signed requests/delegation grants/approval assertions, replay and
  single-use grant guards.
- Policy composition (system/local/signed platform), first-match rules, plan binding,
  single-use approvals, maintenance windows, actor/run audit and `nod audit --verify`.
- Authority/leases with epochs, stale-epoch/conflict rejection and signed desired-state
  updates; node-signed audit forwarding with offline buffer, acks, bounded retry/backoff
  and shutdown drain.

### Coordinator worker library
- `nod-coordinator`: node registry/presence, versioned desired-state offline queue,
  lease/conflict tracking, fleet capability routing, audit collection, artifact/secret
  test ports, snapshot persistence and in-repo Iroh/TLS test harness for direct and
  customer-gateway topologies.
- Read-only catalog operations `coordinator_status`, `coordinator_nodes`,
  `coordinator_queue`, `coordinator_leases` and `nod coordinator ...` observation CLI.

### Machine interface and operations
- One catalog of 33 operations exposed through CLI and MCP (32 MCP tools, 18 read-only),
  standard envelopes, deterministic exit codes 0–4 and committed JSON Schema snapshots.
- Daemon status/metrics/ownership/events/trigger/pause/resume/reload/drain, durable event
  journal, event notify hook, dashboard Daemon pane.
- Provider protocol with JSON Schema settings validation and generic HTTP provider.

### Verification and performance
- Unit, property-style deterministic invariant tests, integration tests (2–3 nodes +
  coordinator over Iroh, TLS fallback, artifact resume/disk-full/large transfer).
- Real NixOS VM checks (`module-eval`, `vm-daemon`, `vm-fleet`, `vm-artifacts`):
  systemd/state/identity, direct and local-relay Iroh fleet deployment/rollback/lock,
  artifact transfer, TLS fallback, coordinator/gateway desired-state authority,
  policy/approvals/audit and no-SSH package checks.
- Ignored reproducible performance baselines for transport, streams, coordinator
  operations, audit/policy overhead and large iroh-blobs transfer, recorded in
  `docs/performance/iroh-baseline.md`.

## Deferred / follow-ups

- Multi-tenant SaaS API/UI/auth/billing/database/gateway and per-tenant quotas remain
  outside the core and are deferred to the future separate control-plane service.
- Full Writer documentation handoff (ADRs/specs/README/agent-guide rewrite) is I9.
- TLS fallback and coordinator VM checks use the in-repo test harness; production
  TLS gateway deployment and multi-node SaaS orchestration are out of scope.
