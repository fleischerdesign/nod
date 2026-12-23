# ADR-069: Coordinator Worker Library, In-Repo Harness and Self-Hosted Boundary

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Related:** ADR-059 (policy composition), ADR-064 (node protocol), ADR-065 (Iroh transport), ADR-068 (remote security/authority/audit), [coordinator-authority-and-harness.spec.md](../spec/coordinator-authority-and-harness.spec.md)

## Context

The Iroh migration and control-plane foundation needed a reusable coordinator
component for fleet presence, desired-state delivery, authority lease
tracking, capability routing and audit collection, plus a deterministic
in-repo way to test direct-node and customer-gateway topologies. This is not
the SaaS product: multi-tenant API/UI/auth/RBAC/billing/gateway deployment/
hosted artifact or build services/secret vault/queues are explicitly out of
scope and belong to a future separate service. The core must expose generic
ports and a worker library that such a service (or a customer node/coordinator)
can embed without adding SaaS logic to domain/application.

## Decision

### 1. `nod-coordinator` worker library

`crates/nod-coordinator` provides:

- `CoordinatorWorkerConfig { keypair, tenant?, trust_domain?, actor_chain,
  heartbeat_timeout_secs (90), desired_state_ttl_secs (3600), lease_ttl_secs
  (60), retry_backoff_secs (5), max_attempts (8), default_authority_epoch (1)
  }` and optional `CoordinatorPorts { artifacts, secrets }` behind domain
  ports (test adapters now; future hosted services later).
- `CoordinatorWorker` over a `RemoteNodePort`, `CoordinatorControlPort` and
  `ExecutionRouter`:
  - **Node registry/presence**: `register_node` validates name/endpoint and
    tenant/domain binding; `update_node_endpoint`; `record_heartbeat` rejects
    stale heartbeat sequences; `record_presence` validates binding;
    `refresh_node` connects/handshakes the node descriptor, checks node id and
    tenant/domain binding, updates advertised labels/tags/roles/capabilities/
    online/last-seen or marks offline with the error; `mark_offline`;
    `expire_presence` marks nodes offline after the configured presence timeout.
  - **Desired-state offline queue**: `enqueue_desired_state` signs a
    versioned, epoch-bound `DesiredStateUpdate` (version increments per node,
    revision validated 1..=256, digest computed, nonce fresh) and rejects an
    authority epoch older than the highest queued epoch; `deliver_pending`
    only sends to online nodes whose retry time is due (offline nodes keep
    pending entries), re-signs expired pending updates, sends the signed
    update via the control port, validates `DesiredStateAck` version/epoch/
    revision equality, records `acked` or classifies failed/retryable errors
    (`attempts`, `next_attempt_at`, `last_error`, permanent failure after
    `max_attempts` or permanent authority/policy errors), updates per-node
    applied revision and marks transport failures offline. `set_desired_state`
    enqueues and attempts one pass.
  - **Lease tracking**: `renew_lease` signs/holds a lease renewal with
    holder/epoch/TTL and records a tracked `CoordinatorLeaseRecord` state
    (`active`, `expired`, `revoked`, `conflict`, `stale_epoch`, `offline`,
    `failed`) from the ack/error; `revoke_lease` similarly records revoke
    outcomes.
  - **Capability routing**: uses `ExecutionRouter` with configured actor chain
    to route fleet operations to node peers.
  - **Audit collection**: accepts forwarded `AuditForward` batches through an
    `AuditForwardService` (verify signatures/contiguous sequences, ack), keeps
    collection summary and last sequences per node.
- `CoordinatorSnapshot` schema version 1 persists worker status:
  `coordinator_node_id`, tenant/trust_domain, generated_at, nodes, queue,
  leases, audit summary (`collected_batches`, `collected_records`,
  `last_sequence_by_node`, `last_error`). `FileCoordinatorSnapshotStore`
  writes `<state-dir>/shared/coordinator-state.json` (mode `0660`, atomic
  replace, shared dir `2770`).
- Read-only catalog operations `coordinator_status`, `coordinator_nodes`,
  `coordinator_queue`, `coordinator_leases` read that snapshot and are
  exposed through CLI (`nod coordinator status|nodes|queue|leases`) and MCP.
  Filtering by tenant/online/node id/queue state (`pending|acked|failed`) and
  lease state is supported; invalid ids/states are input errors.

### 2. In-repo test harness and gateway fixture

- `crates/nod-testkit` provides a loopback `TlsTestGateway` for
  `TlsFallbackTransport` conformance/integration tests.
- `crates/nod-coordinator` provides `harness`/`nod-test-harness` (installed
  in `libexec/nod/`) to start test nodes and a minimal test coordinator/
  gateway over Iroh (direct or TLS fallback), drive coordinator desired-state
  delivery to a real target daemon and verify authority state. It is test
  infrastructure, not a production service or CLI command; no SaaS API/UI/
  auth/database/billing is implemented.
- Integration tests (`coordinator_iroh.rs`) cover 2–3 nodes + coordinator over
  Iroh: direct topology presence/heartbeat/desired-state offline queue/
  reconnect/fleet routing/lease conflict/stale epoch/revocation/default-deny/
  tenant isolation/audit, customer-gateway `coordinate.apply` topology, TLS
  fallback path and artifact/secret test ports. VM `vm-fleet` runs the harness
  against a real target daemon and verifies persisted desired-state authority
  revision.

### 3. Self-hosted parity and the open-core boundary

- Self-hosted `nod` works fully without SaaS: local node runtime, Iroh
  direct/self-hosted relay, local CLI/MCP over UDS, local governance/
  approvals/audit/authority, local execution/build/store/provider/GitOps
  capabilities, and the coordinator worker role/capability for multi-node
  orchestration. No license gate, phone-home or mandatory SaaS connection.
- One user-facing binary `nod` exposes CLI, `nod mcp`, `nod daemon`,
  `nod coordinator` observation and capability presets; no separate
  `nod-agent`/`nod-coordinator`/`nod-cloud` product binaries.
- The future SaaS control plane is a separate service that consumes these
  generic ports/crates/worker library: multi-tenant API/UI/auth/SSO/SCIM/
  RBAC, billing/quotas, hosted gateway/relay, hosted artifact/build cache,
  secret vault, policy-signing service, dashboards/retention/compliance and
  support. None of that product behavior is in nod's domain/application.

## Consequences

- A future SaaS or customer control plane can embed `nod-coordinator` and
  call generic ports without forking the engine or duplicating fleet logic.
- Offline nodes keep desired-state updates queued and receive signed updates
  after reconnect; stale heartbeats, stale epochs, conflicts and tenant
  mismatches are explicit states/errors.
- Operator tooling can inspect coordinator state through read-only catalog
  operations and the CLI without a public API.
- The in-repo harness proves topologies and security behavior deterministically
  without public relays or a hosted product.
- Clear boundary prevents SaaS scope creep: quotas/rate limits per tenant,
  hosted gateway/artifact services and multi-tenant identity remain deferred.

## Rejected alternatives

- **Put coordinator/tenant/billing logic in domain/application** — violates
  the hexagonal/agnostic boundary and couples the engine to one product.
- **Build a production SaaS API/gateway in this milestone** — out of scope;
  the roadmap is generic ports, worker library and test harness first.
- **A second nod binary or forked "SaaS edition"** — fragments UX/protocol and
  upgrade paths; one binary with capability configuration is the invariant.
- **Only an in-memory coordinator with no persisted status** — operators
  cannot observe what the worker knows and restarts lose state; shared snapshot
  persistence gives a stable read-only observation contract.
- **Rely on public relays for topology tests** — non-deterministic and
  privacy/network dependent; local loopback/self-hosted TLS relay fixtures are
  used instead.

## Implementation

`crates/nod-coordinator/src/{lib,worker,harness}.rs`,
`crates/nod-coordinator/src/bin/nod-test-harness.rs`,
`crates/nod-testkit/src/tls_gateway.rs`,
`nod-domain/src/coordinator.rs`,
`nod-infrastructure/src/state/coordinator_snapshot.rs`,
`application/operations/coordinator.rs`, `src/commands/coordinator.rs`,
`crates/nod-coordinator/tests/coordinator_iroh.rs` and
`tests/nixos/vm-fleet.nix`. See
[coordinator-authority-and-harness.spec.md](../spec/coordinator-authority-and-harness.spec.md)
and [docs/architecture/roadmap.md](../architecture/roadmap.md).
