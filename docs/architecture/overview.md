# nod — Architecture Overview

> **Status:** Current — describes the hexagonal architecture of `nod` v4 with
> the unified node runtime and optional GitOps/provider/pull/build workers,
> capability catalog, Iroh-only node transport, signed audit/policy/authority
> foundation, coordinator worker library, the completed I10 self-hosted
> namespace cache/peer mesh (ADRs 072–074), GitOps 2.0 (ADRs 075–079) and the
> completed Distributed Build capability D0–D4 (ADRs 080–083).

## Purpose

`nod` discovers NixOS configurations from a flake, evaluates and builds closures
through node capabilities (including distributed graph builds across a builder
pool), transfers content-addressed artifacts, plans and
executes deterministic GitOps rollouts (including signed target-side pull
permits), activates and rolls back configurations under a target-side lock,
and reports fleet state. Domain and application logic stay independent of Nix
CLI calls, storage, the Iroh/TLS transport, the local daemon and presentation
adapters. There is no SSH transport, agentless execute path or SaaS product
logic in the core: every managed machine runs the same node runtime (with
GitOps/provider/pull/build workers optional), and multi-tenant control plane
services remain a separate future consumer of generic ports.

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
  artifacts/manifests, GitOps `GitOpsPlan`/source snapshot/build candidates/
  distribution/waves/authority, rollout state (`GitOpsRolloutState`, phases,
  build/host states, pending permits), signed pull permits/acks/private permit
  state, namespace cache models (chunks/encodings/manifests/narinfo/variants/
  pins/leases/GC/quotas/trust/keys/peer tiers/build-through/scrub reports),
  coordinator snapshot models, distributed build models (open adapter
  descriptors, pinned source, content-addressed graph/steps/actions/evidence,
  deterministic plans/hashes, signed build leases/messages, campaign/builder
  state, scheduler/verification primitives and `build.*` errors).
- Ports: `EvaluatorPort`, `DeployerPort`, `StorePort`, `ConfigStorePort`,
  `HealthCheckerPort`, `CapabilityExecutorPort`, `RemoteNodePort`,
  `TransportPort`, `ArtifactCachePort`, `ArtifactSourcePort`, `NixStorePort`,
  `BuildPlannerPort`, `BuildStepExecutorPort`, `BuildStepVerifierPort`,
  `BuildSystemAdapter`/`BuildAdapterRegistryPort`, `BuildCampaignStatePort`,
  `BuildBuilderStatePort`, `BuildCampaignLockPort`,
  `BuildArtifactTransferPort`, `BuildTransportPort`,
  `BuildProtocolHandlerPort`, `BuildPolicyPort`, `BuildUsagePort`,
  `BuildEventSinkPort`,
  `GitOpsRolloutStatePort`, `PullPermitStatePort`, `SyncLockPort`,
  `RuntimeLockPort`, `CacheIndexPort`, `CacheStoragePort`, `CacheDataPort`,
  `CacheNixExportPort`, `CacheNixSignerPort`, `CacheKeyStatePort`,
  `CacheTrustSourcePort`, `CacheUsageSinkPort`, `CacheClockPort`,
  `CachePeerDiscoveryPort`, `CacheStagingPort`, `CachePeerCachePort`,
  `CachePeerClientPort`, `CachePeerServePort`, `CacheUpstreamHttpPort`,
  `CacheAvailabilityHintPort`, `CacheBuildExecutorPort`,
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
  operations, audit operation ids, build-system adapters/features/platforms)
  are open and descriptor/label driven. Build graph/scheduler/verification
  code is build-system-agnostic and contains no Nix types or vendor logic
  (guarded by the D4 agnosticism test).

### Application layer

- `nod-application/src/catalog.rs` is the single source of truth for
  machine-facing operation metadata, schemas, annotations, approval metadata
  and CLI-only operation metadata; `operations/` implements the typed
  operations shared by CLI, MCP and daemon adapters.
- `AppContext` / `OperationsContext` bind ports and governance state;
  `nod-engine::wiring` is the composition root.
- Use cases own fleet semantics: planning, deterministic GitOps plan/plan
  hash (`gitops_plan.rs`), rollout waves/canary, deployment state machine,
  builder pool placement and evaluate-once/drift-only realization, artifact
  distribution, rollback, sync/GitOps with rollout persistence/resume
  (`rollout.rs`), pull permits/target worker (`pull.rs`), provider
  reconciliation, artifact export/pull/import, namespace cache engine and
  tier/peer orchestration (`cache.rs`, `cache_peer/`), distributed build
  planning/fallback (`build.rs`), campaign coordination (`build_campaign.rs`),
  builder worker and protocol handlers (`build_worker.rs`,
  `build_protocol.rs`), GitOps distributed integration (`gitops_build.rs`),
  build catalog operations (`operations/build.rs`), health verdicts, audit,
  policy/approval enforcement and capability execution routing.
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
| Evaluator | `NixCliEvaluator` | Nix CLI; source snapshot via `nix flake metadata --json`; batched resolve/realize |
| Deployer | `LocalDeployer`, `ExecutionRouter` | local activation under `/run/nod/deploy.lock`; capability routing over node protocol; distribution before activation |
| Store/artifacts | `LocalNixStoreAdapter`, `LocalArtifactCache`, `IrohArtifactDataPlane`, `HttpArtifactCache` | Nix store, content-addressed cache, `iroh-blobs`, optional HTTP cache; source/closure provisioning and artifact pull |
| Build | `NixBuildAdapter` (`NixBuildPlanner`/`NixBuildExecutor`/`NixBuildVerifier`), `LocalBuildArtifactTransfer`, `RemoteBuildArtifactTransfer`, `JsonBuildCampaignStore`, `FileBuildCampaignLock`, `PrivateBuildBuilderStateStore` | Nix derivation graph extraction/local sandbox execution/canonical NAR verification; content-addressed build graph/blob store and remote Iroh transfer; shared campaign state/lock; private builder lease/fencing/result state; explicit GC-root lease/release |
| GitOps/build state | `JsonGitOpsRolloutStore`, `PrivatePullPermitStore`, build stores above | shared `gitops-rollout.json` (0660), private `pull-permits.json` (0600), shared `build-campaigns/<id>.json`+lock (0660), private `build/state.json` (0600), schema v1 |
| Locks | `FileRuntimeLock`, `FileSyncLock` | `shared/runtime.lock` for any daemon; `shared/sync.lock` for GitOps writers/one-shot apply |
| Namespace cache | `CacheService`/`CachePeerService` over `LocalCacheStorage`, `RedbCacheIndex`, `LocalCacheNixExport`, `FileCacheSigner`/`FileCacheKeyStateStore`, `HttpBinaryCacheServer`, `LocalCacheStaging`, `LocalPeerCache`, `IrohCachePeerClient`, `HttpUpstreamCache`, `S3ObjectBackend` | local sharded objects or optional S3-compatible objects, embedded redb index, Nix NAR export/import + GC roots, opt-in Nix HTTP frontend, Iroh cache-peer protocol, key lifecycle |
| Config | `TomlConfigStore`, node config loader | `.nod.toml`, flake metadata, strict node TOML |
| Identity/trust | `FileNodeKeyStore`, `FileIdentityStateStore`, `Private*Store` | `<state>/private` with `0600` files |
| Security state | `PrivateApprovalStore`, `PrivateAuthorityStore`, `PrivatePlatformPolicyStore`, `FileAgentCredentialStore` | private state stores |
| Transport | `IrohTransport`, `TlsFallbackTransport`, `InProcessTransport`, `UdsTransport` | Iroh QUIC, outbound mTLS/HTTP2 fallback, in-process, Unix socket |
| Node protocol | `NodeProtocolServer`, `IrohRemoteNodePort`, `NodeProtocolBuildTransport` | transport-neutral handshake/operations/streams/control messages; optional `gitops-permit-v1` and `build-graph-v1` feature-gated messages |
| Secrets | `PluggableSecretStore` | descriptor-driven detection/check/rekey commands |
| Topology | `TopologyRendererRegistry` | open format id renderers |
| Audit | `PrivateAuditStore`, `LocalAuditStore`, `DaemonAuditStore` | signed JSONL chain, head anchor, daemon-first client |
| State | JSON/file stores and atomic shared/private helpers | `<state>/private` (`0700`), `<state>/shared` (`2770`) |

### Presentation layer

- `src/commands/` contains thin CLI command adapters (including `nod build`
  plan/status/cancel/distributed flags) and the catalog-driven MCP
  server; `cli_policy.rs` classifies every CLI leaf exhaustively.
- `crates/nod-node/src/daemon/` owns the daemon runtime, event bus/journal,
  ownership preflight, control socket, transport/artifact/cache lifecycle,
  optional GitOps/provider/pull worker loops and background audit forwarding.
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
GitOps adds a deterministic plan (source pin, normalized scope, targets,
builder pool/candidates, distribution, waves, authority, plan hash); build
groups fan out in batches, remote builders receive the pinned source and
return verified artifact metadata, and closures are distributed before
activation (direct trusted builder pull or executor-mediated serve/pull).
Rollouts persist shared state and resume matching plans after restart;
pull-executed targets receive signed `GitOpsPermit` messages and execute them
locally with policy/trust/health under the target deploy lock. Cache nodes add
the namespace cache engine and peer tiers: stock Nix clients use the opt-in
HTTP frontend, nod nodes fetch/prefetch from authorized Tier 0/Tier 1b/Tier 2
peers or explicit upstream caches over the same Iroh endpoint, and Tier 2/
object storage retains pinned closures, signs manifests/narinfos and can build
through trusted `exec.build` builders. Distributed build adds a
build-system-agnostic graph path: the coordinator extracts a deterministic
`BuildGraph` through the adapter SPI, schedules independent ready steps in
parallel/batches over signed leases to runtime-only builders, transfers graph/
input/output artifacts over the artifact plane/GC-root leases, verifies outputs
via trusted/content-addressed/independent-rebuild modes, persists campaign and
builder state for resume/fencing, and feeds verified final outputs back into
the existing G2/G3 distribution/rollout paths. A node's effective capabilities
are its configured capabilities intersected with verified runtime preconditions
and local policy. Coordinator workers use the same engine and node protocol to
manage presence, desired-state queues, leases, routing, TTL-bound cache
availability hints and audit collection; their snapshot is observable through
read-only catalog operations and the CLI.

## Security, storage and transport boundaries

- **Policy**: strict conjunction of mandatory system policy
  (`/etc/nod/policy.toml`), local policy (`--policy`/`NOD_POLICY`/`.nod.toml`)
  and a signed versioned platform layer; atomic fail-closed reload; approvals
  are daemon-mediated/single-use with platform-signed assertion support.
- **Audit**: daemon-private Ed25519-signed SHA-256 hash chain with a signed
  head anchor and public key file; `nod audit --verify`; bounded forwarding
  outbox with acknowledged batches.
- **State**: root `0750`; daemon-private `private/` `0700`/`0600` (including
  `pull-permits.json`); shared operational state `shared/` `2770`/`0660`
  (including `gitops-rollout.json`, `runtime.lock`, `sync.lock`); one current
  layout, legacy files rejected.
- **GitOps trust/authority**: remote builders/targets require explicit
  artifact `trusted_nodes` and store capabilities; pull permits are signed by
  the configured authority, verified for tenant/domain/target/action/epoch/
  sequence/expiry/nonce on the target, enforced under local policy with actor
  `node:<signer>`, and persisted privately; rollout authority epochs and
  per-target permit sequences are monotonic. No secrets appear in
  plans/permits/events/audit/logs, and there is no consensus/multi-writer
  claim beyond disjoint declared scopes.
- **Distributed build trust/federation**: builder admission is local and
  authoritative (signature/peer/tenant/epoch/fencing/nonce, optional
  allowlist/policy, disk preflight, global slots, explicit
  `[build].coordinator_quotas` grants with fail-closed unlisted coordinators
  and a one-slot idle-coordinator fairness reservation); each campaign has one
  coordinator authority/epoch/sequence. Verification is policy-selected and
  never silently downgraded (`TrustedBuilder` explicit trust,
  `ContentAddressed` expected content/NAR identity, `RebuildVerify` explicit
  adapter/step metadata plus independent second builder comparing canonical
  NAR/content digests, never timestamped manifest hashes); mismatches
  quarantine without activation. Builder fleet capacity is shared without
  consensus or rollout authority; GC-root release is best-effort. State:
  `shared/build-campaigns/<id>.json`+lock (0660) and private
  `private/build/state.json` (0600), shared `shared/build-artifacts/` blobs/
  graphs. Build code keeps Nix/vendor specifics in `infrastructure` and out
  of `domain`/`application` (enforced by the D4 vendor-isolation test); no
  arbitrary command execution, unsandboxed builds or secret provisioning into
  steps; no secrets in graphs/plans/leases/evidence/events/audit/logs.
- **Transport**: Iroh QUIC (UDP only) with explicit relay modes (public relays
  only by explicit `default`), self-hosted relay TLS roots, direct/LAN and
  holepunching; optional outbound TLS/HTTP2 fallback; no SSH and no inbound TCP
  listener except the explicit opt-in HTTP Nix binary-cache compatibility
  frontend (`[cache.http]`, off by default). Bootstrap/enrollment-token
  delivery/rescue stay out of band.
- **Cache**: implemented as a namespace-scoped capability preset on the same
  node runtime (ADR-072–074): FastCDC/BLAKE3 two-level chunk store, canonical
  manifests/narinfo, embedded redb index, local sharded objects or optional
  S3-compatible objects, opt-in Nix HTTP read/write frontend, signing/trust/
  conflict/proof-of-possession and key rotation/revocation, Tier 0 on-demand
  local-store serving with GC-root leases, bounded Tier 1 staging, optional
  Tier 1b bounded peer cache, Tier 2 retained cache with pins/closure-aware
  GC/export/delete/index rebuild, rollout-aware availability hints/source
  selection/prefetch/fetch, policy-gated `exec.build` build-through,
  non-destructive scrub and approval-gated repair, and the Iroh cache-peer
  protocol on the shared endpoint. Cache HTTP is plain HTTP behind a
  TLS-terminating reverse proxy; there is no xz/bzip2, public discovery/DHT,
  fleet-wide replication, multi-writer S3 coordination or SaaS logic in core.
  Verification: cache integration/property/failure/fuzz tests, `vm-cache*` VM
  checks and `docs/performance/cache-benchmark.md`.
- **Distributed build verification**: domain model/property, failure-injection/
  crash-consistency, protocol codec/fuzz, second non-Nix adapter and vendor-
  isolation tests; `vm-gitops-distributed`/`vm-gitops-federation` VM checks;
  D4 release benchmark baseline in
  `docs/performance/distributed-build-benchmark.md` (single-host loopback,
  documented methodology/limits); limits include Lix CA/dynamic/impure
  unsupported, no Nix remote-store wire protocol or consensus, GC-root
  release is best-effort; campaign retention pruning runs only on new
  campaign creation (terminal states older than the window; active/recent/
  boundary/missing/future/locked retained; no periodic background pruner).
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
- [GitOps 2.0 model and plan spec](../spec/gitops-v2-model-and-plan.spec.md), [builder placement/distribution](../spec/gitops-builder-placement-and-distribution.spec.md), [rollout state/authority](../spec/gitops-rollout-state-and-authority.spec.md) and [pull permits](../spec/gitops-pull-permits.spec.md)
- [Distributed build core spec](../spec/distributed-build-core.spec.md), [adapter contract](../spec/build-system-adapter-contract.spec.md), [GitOps integration](../spec/gitops-distributed-build.spec.md), [RebuildVerify](../spec/build-rebuild-verification.spec.md) and [federation/shared builders](../spec/build-federation-and-shared-builders.spec.md)
- [Self-hosted cache operations guide](../operations/cache.md)
- [Cache comparison and limits](cache-positioning.md)
- [Verification matrix](../verification-matrix.md)
- [Iroh performance baseline](../performance/iroh-baseline.md), [cache benchmark baseline](../performance/cache-benchmark.md) and [distributed build D0 spike](../performance/distributed-build-d0-spike.md)/[D4 benchmark](../performance/distributed-build-benchmark.md)
- [ADRs](../adr/) (including cache ADRs 072–074, GitOps 2.0 ADRs 075–079 and distributed build ADRs 080–083) and [specifications](../spec/)
