# nod — Architecture Overview

> **Status:** Current — describes the hexagonal architecture of `nod` v3 with the Iroh node transport, capability catalog and coordinator worker.

## Purpose

`nod` discovers NixOS configurations from a flake, evaluates and builds closures through node capabilities, transfers content-addressed artifacts, activates and rolls back configurations under a target-side lock, and reports fleet state. Domain and application logic stay independent of Nix CLI calls, storage, the Iroh/TLS transport, the local daemon and presentation adapters.

## Layers and workspace crates

```
Presentation:  src/ (CLI, MCP adapter, TUI)          crates/nod-node (daemon/local API)
      │
      ▼
Application:   crates/nod-application (catalog, operations, use cases, governance,
               remote security, audit forwarding, execution router, coordinator ports)
               crates/nod-engine (composition root wiring)
               crates/nod-coordinator (coordinator worker library + in-repo test harness)
      │ ports
      ▼
Domain:        crates/nod-domain (entities, value objects, state machines, trust/policy/
               authority/artifact/coordinator models, SPI port traits)
      ▲ implemented by
      │
Infrastructure: crates/nod-infrastructure (Nix, deployment, control, config, state,
                provider, git, identity, storage, health, artifact/iroh-blobs, Iroh/TLS
                transport, node protocol adapter)
Protocol:       crates/nod-protocol (framing, handshake, messages, semantics, schemas)
Test support:   crates/nod-testkit (transport conformance, loopback TLS gateway, Iroh fixtures)
```

### Domain core (pure)

- Entities and value objects: `HostEntity`, `NodeDescriptor`, `NodePeer`, capability and
  policy documents, `CoordinatorSnapshot`, artifacts/manifests, authority/lease state,
  audit/approval/trust models.
- Ports: `EvaluatorPort`, `DeployerPort`, `StorePort`, `ConfigStorePort`,
  `HealthCheckerPort`, `CapabilityExecutorPort`, `RemoteNodePort`, `TransportPort`,
  `ArtifactCachePort`, `NixStorePort`, `CoordinatorSnapshotStorePort`,
  `AuthorityStateStorePort`, `ApprovalStorePort`, `AuditStorePort`, `SecretPort`,
  `IdentityStateStorePort`, `DaemonControlPort` and related interfaces.
- Domain code has no I/O, subprocess, network or presentation dependency; legitimate
  closed protocol/state/error enums stay typed while user-extensible taxonomies
  (capabilities, roles, labels, tags, artifact kinds, provider kinds) are open and
  descriptor-driven.

### Application layer

- `application/catalog.rs` is the single source of truth for machine-facing operation
  metadata, schemas and annotations; `application/operations/` implements the typed
  operations shared by CLI, MCP and daemon adapters.
- `AppContext` / `OperationsContext` bind ports and governance state; `wiring.rs` is the
  composition root.
- Use cases own fleet semantics: planning, rollout waves/canary, deployment state
  machine, rollback, sync/GitOps, provider reconciliation, artifact export/pull/import,
  health verdicts, audit and policy/approval enforcement.
- `remote_security.rs` implements signed-request verification, policy conjunction,
  approvals, replay/grant sets, authority/lease updates, audit forwarding and the
  background `AuditForwarder` loop.
- `execution.rs` routes capability requests to the local executor or a remote node peer.

### Infrastructure layer

Adapters implement the domain ports:

| Port | Adapter | Backing |
|---|---|---|
| Evaluator | `NixCliEvaluator` | Nix CLI |
| Deployer | `LocalDeployer` | local activation under `/run/nod/deploy.lock` |
| Store/artifacts | `LocalNixStoreAdapter`, `LocalArtifactCache`, `IrohArtifactDataPlane`, `HttpArtifactCache` | Nix store, content-addressed cache, `iroh-blobs`, optional HTTP cache |
| Config | `TomlConfigStore`, `NodeConfig` loader | `.nod.toml`, flake metadata, node TOML |
| Identity/trust | `FileNodeKeyStore`, `FileIdentityStateStore`, `Private*Store` | private state with 0600 files |
| Transport | `IrohTransport`, `TlsFallbackTransport`, `InProcessTransport`, `UdsTransport` | Iroh QUIC, outbound mTLS/HTTP2 fallback, in-process, Unix socket |
| Node protocol | `NodeProtocolServer`, `IrohRemoteNodePort` | transport-neutral handshake/operations/streams/control messages |
| State | JSON/file stores and atomic shared/private helpers | `<state>/private`, `<state>/shared` |

### Presentation layer

- `src/commands/` contains thin CLI command adapters and the catalog-driven MCP server.
- `crates/nod-node/src/daemon/` owns the daemon runtime, event bus/journal, ownership
  preflight, control socket and background audit forwarding.
- `crates/nod-node/src/local_api.rs` exposes the local Unix-socket control protocol.
- `src/ui/` contains the Ratatui dashboard.

## Data flow

A remote deployment (`nod switch target`) resolves targets, evaluates/builds through
node capabilities, and routes each capability request to the target's local executor
over the Iroh node protocol (or the optional TLS fallback). The target verifies the
signed request, policy, approvals, plan hash and authority epoch, acquires
`/run/nod/deploy.lock`, activates, verifies health and records audit. Artifacts move
through content-addressed manifests and `iroh-blobs` chunks with BLAKE3 and Nix
signature checks. Coordinator workers use the same engine and node protocol to manage
presence, desired-state queues, leases, routing and audit collection.

## Dependency rule

Dependencies point inward: presentation → application → domain. Infrastructure
implements domain ports; application depends on adapters only through ports and
`AppContext`. The protocol crate is transport-neutral; Iroh/TLS types stay in
infrastructure. No vendor or SaaS product logic lives in `domain/` or `application/`.

## Related documents

- [Agent guide](../agent-guide.md)
- [Verification matrix](../verification-matrix.md)
- [Iroh performance baseline](../performance/iroh-baseline.md)
- [Architecture Decision Records](../adr/) and [specifications](../spec/)
