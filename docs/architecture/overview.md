# nod — Architecture Overview

> **Status:** Current — describes the hexagonal architecture of `nod` v3 with
> the unified node runtime, capability catalog, Iroh node transport, signed
> audit/policy/authority foundation and coordinator worker library.

## Purpose

`nod` discovers NixOS configurations from a flake, evaluates and builds closures
through node capabilities, transfers content-addressed artifacts, activates and
rolls back configurations under a target-side lock, and reports fleet state.
Domain and application logic stay independent of Nix CLI calls, storage, the
Iroh/TLS transport, the local daemon and presentation adapters. There is no
SSH transport, agentless execute path or SaaS product logic in the core:
every managed machine runs the same node runtime, and multi-tenant control
plane services remain a separate future consumer of generic ports.

## Layers and workspace crates

```
Presentation:  src/ (CLI, MCP adapter, TUI)          crates/nod-node (daemon/local API)
      │
      ▼
Application:   crates/nod-application (catalog, operations, use cases, governance,
               approvals, agent credentials, remote security, audit forwarding,
               execution router, capability registry, coordinator ports)
               crates/nod-engine (composition root wiring)
               crates/nod-coordinator (coordinator worker library + in-repo test harness)
      │ ports
      ▼
Domain:        crates/nod-domain (entities, value objects, state machines, identity/
               trust/policy/authority/artifact/coordinator models, SPI port traits)
      ▲ implemented by
      │
Infrastructure: crates/nod-infrastructure (Nix, deployment, control, config, state,
                provider, git/source, identity/trust, storage, health, secret
                backends, artifact/iroh-blobs, Iroh/TLS transport, node protocol adapter)
Protocol:       crates/nod-protocol (canonical framing, handshake, messages, semantics, schemas)
Test support:   crates/nod-testkit (transport conformance, loopback TLS gateway, Iroh fixtures)
```

### Domain core (pure)

- Entities/value objects: `HostEntity`, `NodeDescriptor`, `NodePeer`,
  capability descriptors/registry, open role/label/tag metadata, policy
  documents/`PolicySet`, principals/signed requests/grants/assertions,
  approvals/requests, signed audit and forwarding records, `NodeId`/keypair
  wrapper, enrollment/rotation/revocation state, authority/lease state,
  artifacts/manifests/cache and coordinator snapshot models.
- Ports: `EvaluatorPort`, `DeployerPort`, `StorePort`, `ConfigStorePort`,
  `HealthCheckerPort`, `CapabilityExecutorPort`, `RemoteNodePort`,
  `TransportPort`, `ArtifactCachePort`, `ArtifactSourcePort`, `NixStorePort`,
  `CoordinatorSnapshotStorePort`, `AuthorityStateStorePort`,
  `ApprovalStorePort`/`ApprovalAdminPort`/`ApprovalAssertionPort`,
  `AuditStorePort`/`AuditAdminPort`, `AgentCredentialStorePort`,
  `IdentityStateStorePort`, `NodeKeyStorePort`, `OperationJournalPort`,
  `SecretPort`, `DaemonControlPort`, `PolicyLoaderPort`,
  `PlatformPolicyStorePort`, `TopologyRendererPort`, `IsoBuilderPort` and
  related interfaces.
- Domain code has no I/O, subprocess, network or presentation dependency.
  Closed enums stay typed for protocol/state/error semantics, while
  user-extensible taxonomies (capabilities, roles/labels/tags, secret
  backends, formats, templates, artifact kinds/transports, provider optional
  operations, audit operation ids) are open and descriptor/label driven.

### Application layer

- `nod-application/src/catalog.rs` is the single source of truth for
  machine-facing operation metadata, schemas, annotations, approval metadata
  and CLI-only operation metadata; `operations/` implements the typed
  operations shared by CLI, MCP and daemon adapters.
- `AppContext` / `OperationsContext` bind ports and governance state;
  `nod-engine::wiring` is the composition root.
- Use cases own fleet semantics: planning, rollout waves/canary, deployment
  state machine, build placement and evaluate-once/drift-only realization,
  rollback, sync/GitOps, provider reconciliation, artifact export/pull/import,
  health verdicts, audit, policy/approval enforcement and capability execution
  routing.
- Security/governance services: `agent.rs` (token resolution/actor binding),
  `governance.rs` (policy authorization, plan binding, destructive
  enforcement, approval assertions), `approval.rs` (requests, approvals,
  atomic consumption), `audit.rs` (daemon-assigned/signed audit, CLI audit),
  `identity.rs` (enrollment/rotation/revocation), `remote_security.rs`
  (signed remote policy/approvals/authority/audit forwarding), and
  `execution.rs` (capability router).
- `nod-coordinator/src/worker.rs` is the reusable coordinator worker
  library; `harness.rs` is test infrastructure for integration/VM topologies.

### Infrastructure layer

Adapters implement the domain ports:

| Port | Adapter | Backing |
|---|---|---|
| Evaluator | `NixCliEvaluator` | Nix CLI |
| Deployer | `LocalDeployer`, `ExecutionRouter` | local activation under `/run/nod/deploy.lock`; capability routing over node protocol |
| Store/artifacts | `LocalNixStoreAdapter`, `LocalArtifactCache`, `IrohArtifactDataPlane`, `HttpArtifactCache` | Nix store, content-addressed cache, `iroh-blobs`, optional HTTP cache |
| Config | `TomlConfigStore`, node config loader | `.nod.toml`, flake metadata, strict node TOML |
| Identity/trust | `FileNodeKeyStore`, `FileIdentityStateStore`, `Private*Store` | `<state>/private` with `0600` files |
| Security state | `PrivateApprovalStore`, `PrivateAuthorityStore`, `PrivatePlatformPolicyStore`, `FileAgentCredentialStore` | private state stores |
| Transport | `IrohTransport`, `TlsFallbackTransport`, `InProcessTransport`, `UdsTransport` | Iroh QUIC, outbound mTLS/HTTP2 fallback, in-process, Unix socket |
| Node protocol | `NodeProtocolServer`, `IrohRemoteNodePort` | transport-neutral handshake/operations/streams/control messages |
| Secrets | `PluggableSecretStore` | descriptor-driven detection/check/rekey commands |
| Topology | `TopologyRendererRegistry` | open format id renderers |
| Audit | `PrivateAuditStore`, `LocalAuditStore`, `DaemonAuditStore` | signed JSONL chain, head anchor, daemon-first client |
| State | JSON/file stores and atomic shared/private helpers | `<state>/private` (`0700`), `<state>/shared` (`2770`) |

### Presentation layer

- `src/commands/` contains thin CLI command adapters and the catalog-driven MCP
  server; `cli_policy.rs` classifies every CLI leaf exhaustively.
- `crates/nod-node/src/daemon/` owns the daemon runtime, event bus/journal,
  ownership preflight, control socket, transport/artifact lifecycle and
  background audit forwarding.
- `crates/nod-node/src/local_api.rs` exposes the local Unix-socket JSON-RPC
  control protocol (peer-credential/policy authorization).
- `src/ui/` contains the Ratatui dashboard.
- `nod-coordinator` binary helpers (`nod-test-harness`) are test infrastructure
  only, not product commands.

## Data flow

A remote deployment (`nod switch target`) resolves targets, evaluates/builds
closures through node capabilities, and routes each capability request to the
target's local executor over the Iroh node protocol (or the optional TLS
fallback). The target verifies the signed request, policy, approvals, plan hash
and authority epoch, acquires `/run/nod/deploy.lock`, activates, verifies
health and records signed audit. Artifacts move through content-addressed
signed manifests and `iroh-blobs` chunks with BLAKE3 and Nix signature checks.
A node's effective capabilities are its configured capabilities intersected
with verified runtime preconditions and local policy. Coordinator workers use
the same engine and node protocol to manage presence, desired-state queues,
leases, routing and audit collection; their snapshot is observable through
read-only catalog operations and the CLI.

## Security, storage and transport boundaries

- **Policy**: strict conjunction of mandatory system policy
  (`/etc/nod/policy.toml`), local policy (`--policy`/`NOD_POLICY`/`.nod.toml`)
  and a signed versioned platform layer; atomic fail-closed reload; approvals
  are daemon-mediated/single-use with platform-signed assertion support.
- **Audit**: daemon-private Ed25519-signed SHA-256 hash chain with a signed
  head anchor and public key file; `nod audit --verify`; bounded forwarding
  outbox with acknowledged batches.
- **State**: root `0750`; daemon-private `private/` `0700`/`0600`; shared
  operational state `shared/` `2770`/`0660`; one current layout, legacy files
  rejected.
- **Transport**: Iroh QUIC (UDP only) with explicit relay modes (public relays
  only by explicit `default`), self-hosted relay TLS roots, direct/LAN and
  holepunching; optional outbound TLS/HTTP2 fallback; no SSH and no inbound TCP
  listener except the explicit opt-in HTTP Nix binary-cache compatibility
  frontend (`[cache.http]`, off by default). Bootstrap/enrollment-token
  delivery/rescue stay out of band.
- **Cache**: I10a self-hosted namespace cache engine (FastCDC/BLAKE3 chunk
  store, redb index, Nix HTTP read/write compatibility, signing, trust,
  conflicts, pins/GC, quotas, export/delete/rebuild) and I10b1 peer serving
  (Tier 0 on-demand local-store serving with GC-root leases, bounded Tier 1
  staging, explicit peer grants, multi-source fetch and explicit upstream HTTP
  read-through), I10b2 Tier 1b/wave seeding/rollout hints and I10c-1
  policy-gated build-through/key rotation/revocation plus I10c-2 optional
  S3-compatible object storage, non-destructive scrub/approval-gated repair,
  failure-injection/property/model/fuzz tests, `vm-cache-fleet` and benchmarks
  are implemented; cache TLS termination stays at a reverse proxy.
- **Product boundary**: generic ports/worker library and self-hosted parity
  only; no multi-tenant SaaS API/UI/auth/billing/database/hosted gateway is
  implemented in this repository.

## Dependency rule

Dependencies point inward: presentation → application → domain. Infrastructure
implements domain ports; application depends on adapters only through ports and
`AppContext`. The protocol crate is transport-neutral; Iroh/TLS types stay in
infrastructure. No vendor or SaaS product logic lives in `domain/` or
`application/`.

## Related documents

- [Agent guide](../agent-guide.md)
- [Configuration and contract reference](../reference/configuration.md)
- [Verification matrix](../verification-matrix.md)
- [Iroh performance baseline](../performance/iroh-baseline.md)
- [ADRs](../adr/) and [specifications](../spec/)
