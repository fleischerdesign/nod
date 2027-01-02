# nod — Architecture Overview

> **Status:** Current — describes the hexagonal architecture of `nod` v7 with
> the unified node runtime and optional GitOps/integration/pull/build workers,
> capability catalog, Iroh-only node transport, signed audit/policy/authority
> foundation, coordinator worker library, the completed I10 self-hosted
> namespace cache/peer mesh (ADRs 072–074), GitOps 2.0 (ADRs 075–079), the
> completed Distributed Build capability D0–D4 (ADRs 080–083), core
> store-path distribution (`store-path-v1`, ADR-084) shared with cache, GitOps
> and build, restart-safe activation/rollback, journal recovery and stale
> rollout supersession (ADR-085), retryable failed `store.pull` journal
> records under the same idempotency key (ADR-086), bounded service shutdown,
> persistent activation records, pull progress/default keepalive and resumed
> health/rollout reconciliation (ADR-087), and the Integration + Provider
> protocol v2 surface with rollout-coupled concurrent integration workers and
> revision-convergent rollback (ADR-088/089), availability-aware fleet
> verification and late intermittent-host convergence (ADR-090, released in
> 7.1.0), the shared-connection node-protocol accept-loop idle-accounting
> fix, the 7.1.1 patch (ephemeral one-shot Iroh client ports, typed serving
> bind-conflict errors, per-host reachability detail in `nod sync status`,
> and actionable missing-`git` PATH errors), standalone CLI serving endpoint
> port ranges with in-band ticket addressing (ADR-093, released in 7.2.0),
> graceful closure of the lazy one-shot CLI Iroh endpoint, the 7.2.1
> connection-cache/direct-only relay-safe auxiliary endpoint fix, and the
> configuration layer (ADR-094 superseded writing model; ADR-095 revision 2
> accepted with CFG-1 conditions 2026-12-31: typed intent data + vendored
> loader/anchor, paired evaluation proof, hand-written Nix first-class; CFG-1
> spike complete, CFG-2 read-only `check`/`explain` and CFG-3 greenfield
> intent compiler (`device-container` template, loader v1, `config_propose`,
> `config_check --full`, `vm-config-intents`) and CFG-4a existing-repository
> intent compiler (`config_init`/verify, evidence/commit/undo, freeze/export,
> `checks.intent-existing-repo`) and CFG-4b intent schema v2/loader v2
> (exclude-module, snapshot remove/freeze, selectors/refresh, package kind,
> `init --upgrade`) implemented off by default), the
> self-installing device image layout v1 (`nod.deviceImage`,
> M2.1, ADR-096; public trust material only, no private keys/tokens), remote
> enrollment (M2.2, ADR-092), the device-profile NixOS module
> (`nod.deviceProfile`, M2.3, ADR-097; digest-pinned Podman container profile,
> opt-in archive mode, runtime credentials and offline VM proof) and the
> M2.4 device health/rollback/readable-error/offline-catch-up slice
> (ADR-098; `/etc/nod/health.json` contract, settle window, automatic
> device-local rollback with durable state/quarantine/findings, readable
> setting-named errors with raw detail, VM proof) and the base/runtime update
> path (DEC-4, ADR-099: one signed NixOS closure update unit,
> `nod.bootAssessment` systemd-boot boot counting/check/recover fallback,
> bootspec pending-reboot reporting, opt-in auto reboot, layout pre-check,
> rollback-safe state fixtures and binding compatibility promise, product
> decisions for trusted-builder operation/build location (DEC-3, ADR-100) and
> on the remaining product questions (DEC-6); the living
> [implementation roadmap](implementation-roadmap.md) tracks open work).

## Purpose

`nod` discovers NixOS configurations from a flake, evaluates and builds closures
through node capabilities (including distributed graph builds across a builder
pool), transfers Nix store closures path-by-path over `store-path-v1` (and
opaque content through generic content-addressed artifacts), plans and
executes deterministic GitOps rollouts (including signed target-side pull
permits), activates and rolls back configurations under a target-side lock,
and reports fleet state. Domain and application logic stay independent of Nix
CLI calls, storage, the Iroh/TLS transport, the local daemon and presentation
adapters. There is no SSH transport, agentless execute path or SaaS product
logic in the core: every managed machine runs the same node runtime (with
GitOps/integration/pull/build workers optional), and multi-tenant control plane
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
                backends, store-path distribution primitives, generic
                artifacts/iroh-blobs, Iroh/TLS transport, node protocol adapter)
Protocol:       crates/nod-protocol (canonical framing, handshake, messages, semantics, schemas)
Test support:   crates/nod-testkit (transport conformance, loopback TLS gateway, Iroh fixtures)
```

### Domain core (pure)

- Entities/value objects: `HostEntity`, `NodeDescriptor`, `NodePeer`,
  capability descriptors/registry, open role/label/tag metadata, policy
  documents/`PolicySet`, principals/signed requests/grants/assertions,
  approvals/requests, signed audit and forwarding records, `NodeId`/keypair
  wrapper, enrollment/rotation/revocation state, authority/lease state,
  generic opaque artifact manifests/chunks, core store-path models
  (`StorePathManifest`, closure graph/pages/digest, `StoreClosureRef`, trust/
  limits/progress/state/errors), GitOps `GitOpsPlan` (schema v2)/source
  snapshot/build candidates/distribution/waves/authority, rollout state
  (`GitOpsRolloutState`, phases, build/host states, pending permits), signed
  pull permits/acks/private permit state (schema v2), namespace cache models
  (chunks/encodings/shared manifests/narinfo/variants/pins/leases/GC/quotas/
  trust/keys/peer tiers/build-through/scrub reports), coordinator snapshot
  models, distributed build models (open adapter descriptors, pinned source,
  content-addressed graph/steps/actions/evidence with `BuildContentRef`,
  deterministic plans/hashes, signed build leases/messages, campaign/builder
  state schema v2, scheduler/verification primitives and `build.*` errors).
- Ports: `EvaluatorPort`, `DeployerPort`, `StorePort`, `ConfigStorePort`,
  `HealthCheckerPort`, `CapabilityExecutorPort`, `RemoteNodePort`,
  `TransportPort`, `ArtifactCachePort`, `ArtifactSourcePort`, `NixStorePort`,
  `StorePathNixPort`, `StorePathSourcePort`, `StorePathServePort`,
  `StorePathDistributionPort`, `StorePathStagingPort`,
  `StorePathGcLeasePort`, `StorePathStatePort`, `StorePathLockPort`,
  `BuildPlannerPort`, `BuildStepExecutorPort`, `BuildStepVerifierPort`,
  `BuildSystemAdapter`/`BuildAdapterRegistryPort`, `BuildCampaignStatePort`,
  `BuildBuilderStatePort`, `BuildCampaignLockPort`,
  `BuildContentTransferPort`, `BuildTransportPort`,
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
  builder pool placement and evaluate-once/drift-only realization, core
  store-path distribution delta pull/serve/publication/journal (`store_path/`)
  with failed-pull retry under the same key (ADR-086) and capability progress
  forwarding (ADR-087), store-closure distribution/rollback, sync/GitOps with
  rollout persistence/resume (`rollout.rs`), stale terminal-failure
  supersession and resumed host reconciliation/fresh verification (ADR-087),
  availability-aware verification and late intermittent-host catch-up with
  shared host discovery/overrides (`host_discovery.rs`, ADR-090), sync
  status reachability detail (`SyncHostStatus.detail`),
  pull permits/target worker (`pull.rs`) with replay after journal recovery,
  integration reconciliation and rollout-coupled concurrent workers with
  name-keyed identity, desired validation, revision history/rollback and
  `sync rollback` (`use_cases/integration_execution.rs`,
  `operations/integration.rs`), generic artifact export/pull/import, namespace
  cache engine and tier/peer orchestration (`cache.rs`, `cache_peer/`),
  distributed build planning/fallback (`build.rs`), campaign coordination
  (`build_campaign.rs`), builder worker and protocol handlers
  (`build_worker.rs`, `build_protocol.rs`), GitOps distributed integration
  (`gitops_build.rs`),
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
| Deployer | `LocalDeployer`, `ExecutionRouter` | local activation/rollback under `/run/nod/deploy.lock` with detached transient-unit wrapper and durable `/run/nod/activation.json` record preserved across daemon stop/restart (ADR-085/087), fresh health probes on resumed/idempotent activation reconciled across daemon restarts; capability routing over node protocol with activation-record reconciliation; distribution before activation |
| Store path distribution | `LocalStorePathNix`, `LocalStorePathGcRoots`, `LocalStorePathStaging`, `FileStorePathState`, `FileStorePathLocks`, `StorePathIrohClient`, `StorePathServeRouter` | shared Nix/NAR/FastCDC/GC/staging state machine, persistent staging/state under `shared/store`, `store-path-v1` Iroh client/server (core and cache scope); independent of cache/artifacts |
| Generic artifacts | `LocalArtifactCache`, `IrohArtifactDataPlane`, `HttpArtifactCache` | content-addressed opaque cache, `iroh-blobs`, optional HTTP cache; graph documents and non-Nix adapter payloads only (no Nix closure semantics) |
| Build | `NixBuildAdapter` (`NixBuildPlanner`/`NixBuildExecutor`/`NixBuildVerifier`), `LocalBuildArtifactTransfer`, `RemoteBuildArtifactTransfer`, `JsonBuildCampaignStore`, `FileBuildCampaignLock`, `PrivateBuildBuilderStateStore`, `LocalNixStoreAdapter` | Nix derivation graph extraction/local sandbox execution/canonical NAR verification; `BuildContentRef` store-closure transfer via core store-path distribution plus generic graph/opaque artifacts; content-addressed build graph/blob store; shared campaign state/lock; private builder lease/fencing/result state; explicit GC-root lease/release |
| GitOps/build/integration state | `JsonSyncStateStore`, `JsonGitOpsRolloutStore`, `PrivatePullPermitStore`, integration state stores, build stores above | shared `state.json` schema v3 (0660, bounded `verified_history`), shared `gitops-rollout.json` schema v3 (0660, schema 2 migrated, integration node states), shared `integrations/` ownership/plan/lock and `<name>.revisions.json` verified declaration history schema v1 (legacy `shared/providers/` read/migrated), private `pull-permits.json` schema v2 (0600), shared `build-campaigns/<id>.json`+lock schema v2 (0660), private `build/state.json` schema v2 (0600) |
| Locks | `FileRuntimeLock`, `FileSyncLock` | `shared/runtime.lock` for any daemon; `shared/sync.lock` for GitOps writers/one-shot apply |
| Namespace cache | `CacheService`/`CachePeerService` over `LocalCacheStorage`, `RedbCacheIndex`, `LocalCacheNixExport`, shared `LocalStorePathNix`/staging/GC primitives, `FileCacheSigner`/`FileCacheKeyStateStore`, `HttpBinaryCacheServer`, `LocalCacheStaging`, `LocalPeerCache`, `IrohCachePeerClient`, `HttpUpstreamCache`, `S3ObjectBackend` | local sharded objects or optional S3-compatible objects, embedded redb index schema v2, shared `StorePathManifest`, NAR export/import + GC roots via shared adapter, opt-in Nix HTTP frontend, `store-path-v1` cache scope, key lifecycle |
| Config | `TomlConfigStore`, node config loader | `.nod.toml`, flake metadata, strict node TOML |
| Identity/trust | `FileNodeKeyStore`, `FileIdentityStateStore`, `Private*Store` | `<state>/private` with `0600` files |
| Security state | `PrivateApprovalStore`, `PrivateAuthorityStore`, `PrivatePlatformPolicyStore`, `FileAgentCredentialStore` | private state stores |
| Transport | `IrohTransport`, `TlsFallbackTransport`, `InProcessTransport`, `UdsTransport` | Iroh QUIC, outbound mTLS/HTTP2 fallback, in-process, Unix socket |
| Node protocol | `NodeProtocolServer`, `IrohRemoteNodePort`, `NodeProtocolBuildTransport` | transport-neutral handshake/operations/streams/control messages; optional `store-path-v1`, `gitops-permit-v2` and `build-graph-v2` feature-gated messages; bidirectional active-stream accounting keeps shared connections alive for long outbound operations and reaps idle connections; lazy outbound-only Iroh clients bind an ephemeral local port and are gracefully closed by one-shot CLI commands before process exit while the daemon keeps the configured fixed port (typed address-in-use config error on conflict, no fallback) and standalone CLI serving runtimes bind the first free port in an optional bounded `standalone_port_range` (or the configured fixed port when unset) with their actual endpoint ticket carried in-band and typed exhaustion errors |
| Secrets | `PluggableSecretStore` | descriptor-driven detection/check/rekey commands |
| Topology | `TopologyRendererRegistry` | open format id renderers |
| Audit | `PrivateAuditStore`, `LocalAuditStore`, `DaemonAuditStore` | signed JSONL chain, head anchor, daemon-first client |
| State | JSON/file stores and atomic shared/private helpers | `<state>/private` (`0700`), `<state>/shared` (`2770`) |

### Presentation layer

- `src/commands/` contains thin CLI command adapters (including `nod build`
  plan/status/cancel/distributed flags) and the catalog-driven MCP
  server; `cli_policy.rs` classifies every CLI leaf exhaustively.
- `crates/nod-node/src/daemon/` owns the daemon runtime, event bus/journal,
  ownership preflight, control socket, transport/store-path/artifact/cache
  lifecycle, optional GitOps/provider/pull worker loops and background audit
  forwarding.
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
health and records signed audit. Nix closures move path-by-path over
`store-path-v1` (signed closure pages/manifests, FastCDC/BLAKE3 chunks, strict
NAR/CA verification, trust and identity-lifecycle checks, disk preflight and
GC-root leases); generic artifacts move opaque content through
content-addressed signed manifests and `iroh-blobs` chunks. `store.pull`,
remote builders and GitOps pull targets require node identity plus enabled
Iroh; `nod store serve`/MCP `store_serve` route through a running local daemon
with one-shot fallback. GitOps adds
a deterministic plan schema v2 (source pin, normalized scope, targets, builder
pool/candidates, distribution, waves, authority, plan hash); build groups fan
out in batches, remote builders receive the pinned source closure and return
verified `StoreClosureRef`s, and closures are distributed before activation
(direct trusted `builder_store` pull, executor-mediated `executor_serve`
fallback or optional trusted `earlier_wave_store` sources). Rollouts persist
shared schema-v2 state and resume matching plans after restart; pull-executed
targets receive signed `GitOpsPermit` messages (`gitops-permit-v2`, closure
digest + store sources) and execute them locally with policy/trust/health under
the target deploy lock. Cache nodes add the namespace cache engine and peer
tiers: stock Nix clients use the opt-in HTTP frontend, nod nodes
fetch/prefetch from authorized Tier 0/Tier 1b/Tier 2 peers or explicit
upstream caches over the same Iroh endpoint using `store-path-v1` cache scope,
and Tier 2/object storage retains pinned closures, signs shared manifests/
narinfos and can build through trusted `exec.build` builders. Distributed
build adds a build-system-agnostic graph path: the coordinator extracts a
deterministic `BuildGraph` through the adapter SPI, schedules independent ready
steps in parallel/batches over signed `build-graph-v2` leases to runtime-only
builders, transfers native inputs/outputs through core store-path distribution
(and graph documents/opaque adapter content through generic artifacts) with
GC-root leases, verifies outputs via trusted/content-addressed/independent-
rebuild modes, verifies signed cached-output evidence (rebuilding legacy
unsigned records), retains accepted outputs across `RebuildVerify`
acknowledgements via `retain_outputs` until final ack, verifies local/self
closures through a bound store-distribution service, persists schema-v2
campaign and builder state for resume/fencing, and feeds verified final
outputs back into the existing G2/G3 distribution/rollout paths. Cross-node
graph builds with remote builders fail typed `artifact.unavailable` during
dispatch/transfer when `[artifacts]` is disabled. A node's effective capabilities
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
  `pull-permits.json` v2, `pull-local-rollback.json` v1,
  `boot-assessment.json` v1 with `.bak`, and `build/state.json` v2); shared operational state
  `shared/` `2770`/`0660` (including `gitops-rollout.json` v3 with host
  `current_closure_digest`/`current_store_sources` provenance and integration
  node states, `integrations/` name-keyed ownership/plan/lock/revision
  history with legacy `providers/` read/migrated, core
  `shared/store/` staging/chunks/ops (owner/pid/expiry records plus
  `.lock`)/tmp/leases/roots/locks (`root-*`, `path-*`, `published.lock`)/
  `published.json` with non-destructive dead-pid/TTL cleanup
  (`staging.ttl_secs`, `cleanup.temp_ttl_secs`,
  `cleanup.stale_lease_ttl_secs`, `cleanup.published_root_ttl_secs`), generic
  `artifacts/`, `build-campaigns/` v2, `cache/` schema v2, `runtime.lock`,
  `sync.lock`); one current layout, legacy files/old cache formats rejected.
- **Store-path trust/authority**: core `[store.trust]` trusted source nodes/
  Nix keys/revoked keys, local source identity-lifecycle checks, strict CA
  binding/content-proof validation and peer `store_serve` grants gate
  `store-path-v1`; `store.pull`/GitOps targets/builders require identity and
  enabled Iroh. GitOps remote builders/targets use
  `[store.trust].trusted_nodes` and store capabilities (not artifacts);
  pull permits are signed by the configured authority, verified for
  tenant/domain/target/action/epoch/sequence/expiry/nonce on the target,
  enforced under local policy with actor `node:<signer>`, and persisted
  privately; rollback permits are populated from stored host
  `current_closure_digest`/`current_store_sources` provenance; rollout
  authority epochs and per-target permit sequences are monotonic. Store
  stream writes time out after 30 seconds, active streams keep connections
  open, and stale reused client connections retry once; denial events are
  bounded and rate limits precede denial accounting. Iroh endpoint tickets
  are public addressing metadata, not private keys; no secrets appear in
  plans/permits/events/audit/logs, and there is no consensus/multi-writer
  claim beyond disjoint declared scopes.
- **Device update and boot assessment (DEC-4, ADR-099)**: the customer-signed
  NixOS closure is the only update unit; pull permits and the deployment lock
  apply it with ADR-098 health/local rollback. `nod.bootAssessment` configures
  upstream systemd-boot boot counting, `nod-boot-check.service` before
  `boot-complete.target` (required units stable for `settleSecs`, panic
  reboot parameters), `nod-boot-recover.service` on `nod-daemon` failure and
  optional watchdog/opt-in auto reboot. On daemon start the reconciler
  classifies booted/profile/loader entries: fallback quarantines the failed
  closure in existing `pull-local-rollback.json`, records a bounded outcome
  in new `private/boot-assessment.json` v1, emits `boot_fallback`/audit
  `rollback`/`nod_boot_fallback_total` and activates the booted closure. Pull
  status exposes additive `boot_assessment { state, boot_change_pending,
  last_outcome }`; boot-relevant changes are reported by bootspec comparison
  (`PendingReboot`/`/run/reboot-required` unchanged). `/etc/nod/device-layout.json`
  changes are refused before activation (`gitops.pull_layout_incompatible`);
  unreadable boot state fails closed with
  `gitops.boot_assessment_state_invalid`. Compatibility promises N/N-1
  coordinator/signer skew, rollback-safe state (7.2.1 fixtures), option
  renames, bootCounting-capable nixpkgs and updateable layout v1; limits and
  recovery ladder are in the
  [upgrade guide](../operations/upgrade-path.md) and ADR-099.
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
  quarantine without activation. Cached output reuse verifies signed
  `BuildOutputEvidence` against plan trust/local identity and rebuilds legacy
  unsigned records; `retain_outputs` keeps accepted outputs leased/served
  through retained RebuildVerify acknowledgements until final ack; local/self
  closure verification requires a bound store-distribution service and remote
  self-built targets are verified on the target. Builder fleet capacity is
  shared without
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
  node runtime (ADR-072–074, amended by ADR-084): FastCDC/BLAKE3 two-level
  chunk store, shared `StorePathManifest` (namespace external)/narinfo,
  embedded redb index schema v2, local sharded objects or optional
  S3-compatible objects, opt-in Nix HTTP read/write frontend, shared Nix
  trust/revocation and strict CA/content-proof verification,
  signing/conflict/proof-of-possession and key
  rotation/revocation, Tier 0 on-demand local-store serving with GC-root
  leases over `store-path-v1` cache scope, bounded Tier 1 staging, optional
  Tier 1b bounded peer cache, Tier 2 retained cache with pins/closure-aware
  GC/export/delete/index rebuild, rollout-aware availability hints/source
  selection/prefetch/fetch, policy-gated `exec.build` build-through,
  non-destructive scrub and approval-gated repair. Cache HTTP is plain HTTP
  behind a TLS-terminating reverse proxy; there is no xz/bzip2, public
  discovery/DHT, fleet-wide replication, multi-writer S3 coordination or SaaS
  logic in core. Verification: cache integration/property/failure/fuzz tests,
  `vm-cache*` VM checks and `docs/performance/cache-benchmark.md`.
- **Core store-path distribution**: implemented across `domain::store_path`,
  `application::store_path` and `infrastructure::store_path` with signed
  closure/manifest/chunk verification, deterministic SCC/delta planning,
  bounded spool/plan metadata and persistent staging, GC-root leases,
  cross-process locks/publication registry, serving/pull support for
  deployments and GitOps, shared per-path export cache, bounded
  transport/protocol limits and explicit trust/CA/revocation;
  independent of cache/artifacts. Verification: domain/application/
  infrastructure/failure-injection/real-Iroh tests, `vm-store-path` (plus
  optional `legacyPackages.<system>.vm-store-path-heavy`) and
  `docs/performance/store-path-benchmark.md`; `tests/store_path_cli.rs`
  covers daemon reload, daemon-routed serve/pull over real Iroh, replay/leak
  checks and the one-shot CLI mount, without live CLI Ctrl-C or MCP
  live-daemon end-to-end coverage. Limits: Lix 2.95.4 tested (CppNix not
  live-tested; JSON shapes handled), no WAN/public relay benchmark, shared
  per-path export cache postdates the historical per-stream-export benchmark
  (not re-run), membership/manifest/SCC state stays in memory within
  configured bounds, publication ownership is root-keyed without per-consumer
  refcount, some application modules still use direct filesystem I/O, MCP
  pulls have no external cancel trigger, retry backoff is fixed exponential
  without jitter or source-advertised capacity negotiation, no automatic source
  rebuild on missing path, optional heavy >8 GiB check.
- **Distributed build verification**: domain model/property, failure-injection/
  crash-consistency, protocol codec/fuzz, second non-Nix adapter and vendor-
  isolation tests; `vm-gitops-distributed`/`vm-gitops-federation` VM checks;
  D4 release benchmark baseline in
  `docs/performance/distributed-build-benchmark.md` (single-host loopback,
  documented methodology/limits); limits include Lix CA/dynamic/impure
  unsupported, no Nix remote-store wire protocol or consensus, GC-root
  release is best-effort, unacked retained results persist until final ack/
  restart validation/state bounds; campaign retention pruning runs only on
  new campaign creation (terminal states older than the window; active/recent/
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

- [Implementation roadmap](implementation-roadmap.md)
- [Agent guide](../agent-guide.md)
- [Configuration and contract reference](../reference/configuration.md)
- [Device images and profiles spec](../spec/device-images-and-profiles.spec.md), [ADR-096](../adr/096-self-installing-device-image.md) (self-installing image layout v1, M2.1), [ADR-097](../adr/097-device-profile-module.md) (device-profile module, M2.3), [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md) (container health, local rollback, readable errors and offline catch-up, M2.4) and [ADR-099](../adr/099-device-base-and-runtime-update-path.md) (base/runtime update path, boot assessment, compatibility promise, DEC-4)
- [Customer-held deployment authority spec](../spec/customer-held-deployment-authority.spec.md), [ADR-091](../adr/091-customer-held-deployment-authorization.md) and [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) — customer-held release authorization and trusted-builder operation/build location (DEC-3): customer-owned builder/CI default, one dedicated single-customer builder per pilot when none, operated binary cache allowed without replacing builder trust, no shared multi-tenant build farm (Phase 2 deferred with trigger), trusted-builder statement contract unchanged
- [Device base and runtime update operations guide](../operations/upgrade-path.md)
- [Core store-path distribution operations guide](../operations/store-distribution.md) and [spec](../spec/store-path-distribution.spec.md)
- [GitOps 2.0 model and plan spec](../spec/gitops-v2-model-and-plan.spec.md), [builder placement/distribution](../spec/gitops-builder-placement-and-distribution.spec.md), [rollout state/authority](../spec/gitops-rollout-state-and-authority.spec.md) and [pull permits](../spec/gitops-pull-permits.spec.md)
- [Distributed build core spec](../spec/distributed-build-core.spec.md), [adapter contract](../spec/build-system-adapter-contract.spec.md), [GitOps integration](../spec/gitops-distributed-build.spec.md), [RebuildVerify](../spec/build-rebuild-verification.spec.md) and [federation/shared builders](../spec/build-federation-and-shared-builders.spec.md)
- [Self-hosted cache operations guide](../operations/cache.md)
- [Cache comparison and limits](cache-positioning.md)
- [Verification matrix](../verification-matrix.md)
- [Store-path benchmark](../performance/store-path-benchmark.md), [Iroh performance baseline](../performance/iroh-baseline.md), [cache benchmark baseline](../performance/cache-benchmark.md) and [distributed build D0 spike](../performance/distributed-build-d0-spike.md)/[D4 benchmark](../performance/distributed-build-benchmark.md)
- [ADRs](../adr/) (including cache ADRs 072–074, GitOps 2.0 ADRs 075–079, distributed build ADRs 080–083, store-path distribution ADR-084, restart-safe activation/stale rollout recovery ADR-085, failed `store.pull` journal retry ADR-086, bounded shutdown/persistent activation/resumed rollout ADR-087, integrations/provider protocol v2 ADR-088, integration rollout workers/revision-convergent rollback ADR-089, availability-aware verification/late host convergence ADR-090, customer-held deployment authorization ADR-091, remote device enrollment ADR-092, standalone serving endpoint port range/in-band ticket addressing ADR-093, customer-held deployment authority ADR-091 and remote enrollment ADR-092 accepted 2026-12-31, configuration-layer ADR-094 writing model superseded by accepted ADR-095 revision 2 with CFG-1 conditions, self-installing device image ADR-096, device profile ADR-097, device-local health/rollback/readable errors ADR-098, trusted-builder operation and build location ADR-100) and [specifications](../spec/)
