# nod — Architecture Roadmap

> **Status:** Current — implemented `nod` v5 capabilities: I1–I10 engineering,
> local security hardening (H1–H6), the Iroh-only transport migration, the
> complete self-hosted namespace cache/peer mesh, GitOps 2.0 (ADRs 075–079)
> and Distributed Build D0–D4 (ADRs 080–083), with docs synchronized for the
> 5.0.3 release notes in `CHANGELOG.md`. Historical SSH/agentless entries in
> older ADRs/specs are annotated as superseded.
>
> **Next:** `nod` 5.0.3 is released (2026-12-26). Nixfiles migration to the
> current `nod.node.gitops`/runtime-only/worker module options is in progress
> as a consumer follow-up outside this repository; next features (F5→F9)
> remain planned and not started. Nothing beyond the completed capabilities
> below is claimed.

## Implemented capabilities

### Lifecycle and fleet operations
- `nod switch`, `nod test`, `nod boot`, `nod build`, `nod plan`, `nod diff`,
  `nod drift`, `nod rollback`, `nod status`: target selection
  `[TARGET/GLOB] [--tag] [--role] [--all]`, rollout strategies
  (all/canary/batch), DAG dependency waves, canary gates and maintenance
  windows, milestones serialized by `/run/nod/deploy.lock`. One build-placement
  policy is shared by every build path (explicit `--builder`/configured
  `buildHost`/builder pool/self/local), inspection resolves declared closures
  without building, and deployments realize only the drift set per builder
  group before activation.

### GitOps 2.0
- Unified node runtime default for `nod daemon` with optional GitOps,
  provider-reconciliation and pull-executor workers; runtime-only nodes need no
  flake/scope/ownership/GitOps lock; separate `runtime.lock`/`sync.lock`;
  strict `[gitops]` config with normalized scopes/build pool/pull
  validation; module split (`nod.daemon` runtime-only, `node.gitops`,
  `node.providers.reconcile`); ownership derived from `node.gitops`;
  updated daemon status/control/metrics/events.
- Deterministic `GitOpsPlan` and canonical `plan_hash` with immutable source
  snapshot resolution/pinning, approval binding and build-free previews;
  `[gitops.build]` builder pool with deterministic balanced fan-out, ordered
  fallbacks, pinned source provisioning to remote builders, verified artifact
  provenance and trust-aware distribution (direct trusted builder pull or
  executor pull-and-serve fallback); typed trust/precondition refusals before
  activation.
- Persistent rollout state (`shared/gitops-rollout.json`) with semantic resume,
  changed-plan reset/refusal (`gitops.plan_changed`) and corrupt-state reset
  (`gitops.rollout_state_invalid`), durable authority epochs and monotonic
  per-target permit sequences; federation with disjoint scopes and
  `gitops.cross_scope_dependency` rejection; self-scope worker.
- Signed `gitops-permit-v1` pull permits and target pull worker: target
  verification/private queue/policy/trust/audit, local pull/activate/health/
  rollback under deploy lock, coordinator send/poll/rollback/offline retry,
  `pull_status`/`nod sync pull-status`/daemon pull snapshot and counters.
- Verification: unit/integration/property tests, module-eval fixtures,
  `vm-gitops-build` and `vm-gitops-pull`; docs/ADRs 075–079, four authoritative
  GitOps specs, README/CHANGELOG/guide/reference/matrix synchronized.
  Explicit limits: no consensus/leader election, disjoint declared scopes only,
  no split derivation across builders in GitOps 2.0 itself (provided separately
  by Distributed Build below), artifact data plane only (not cache Tier-2),
  pull targets require authority/artifacts/capabilities. Daemon permit/rollout
  counters are exposed in JSON and Prometheus (`nod_*_total`).

### Distributed Build (D0–D4)
- Generic build-system-agnostic `BuildGraph`/adapter SPI with open descriptors
  (adapters, features, platforms, verification modes), content-addressed
  graph/action/evidence model, deterministic plan/`plan_hash`, pure scheduler
  primitives and typed `build.*` errors (ADR-080–082).
- Nix adapter planner (IFD detection with disabled IFD + fresh eval cache,
  pure-only evaluation, CA/dynamic/impure typed rejection, FOD/feature/
  multi-output classification, no-build planning), local sandbox executor
  (per-output artifact/evidence, canonical NAR digests, GC roots) and verifier
  (TrustedBuilder/ContentAddressed/RebuildVerify with explicit
  `rebuild_verify_names` metadata).
- Distributed coordination: signed `build-graph-v1` leases/acks/claims/
  progress/cancel/results (optional feature, typed mismatch refusal);
  coordinator campaign state/locks/scheduling/batching/failover/retry/cache
  presence/resume/epoch takeover; runtime-only builder worker with private
  write-ahead state/admission/slots/quotas/disk preflight/cancel/resend;
  remote artifact graph/input/output transfer over Iroh blobs; explicit
  GC-root lease/release (best-effort cleanup).
- Verification/federation: `RebuildVerify` independent second-builder
  canonical digest comparison, mismatch quarantine/no activation; explicit
  per-coordinator builder grants/quotas with fail-closed admission and one-slot
  idle-coordinator fairness reservation, no double booking/consensus.
- GitOps integration: `[gitops.build].distributed` (`off|auto|required`) and
  `verification`, deterministic per-target `GitOpsDistributedBuild` embedded
  in plan/hash/approval binding, pre-build summary verification and G2/G3
  output distribution/rollout provenance; `off` parity unchanged.
- Surface/observability: `nod build --distributed|--plan|--status|--cancel/
  --campaign/--verification/--adapter/--pool/--node-config/--approval-id/
  --reason`, six catalog/MCP operations (`build_plan`, `build_status`,
  `build_cancel`, `build_builders`, `build_queue`, `build_leases`; catalog
  total 58, MCP 57 tools, 29 read-only, 17 streaming), NixOS `nod.node.build`/
  `nod.node.gitops.build.distributed|verification`, events/audit/usage/
  Prometheus `nod_build_*` metrics and daemon build snapshot fields.
- D4 hardening/proof/benchmarks: failure-injection/crash-consistency matrices,
  domain property/model tests, protocol codec/fuzz hardening, second non-Nix
  adapter end-to-end proof plus vendor-isolation guard, ignored release
  benchmark baseline (`docs/performance/distributed-build-benchmark.md`),
  full VM checks `vm-gitops-distributed` and `vm-gitops-federation`; full gate
  recorded 1462 passed / 0 failed / 13 ignored at baseline `796e195` (package
  `doCheck = false`; full suite via `cargo test --no-fail-fast --offline`).
- Limits: no splitting one atomic step/derivation across machines, no Nix
  remote-store wire protocol, no straggler speculation, no consensus/global
  fair-share scheduler, Lix CA/dynamic/impure unsupported (CppNix CI
  constraint), RebuildVerify needs explicit metadata + two eligible builders,
  GC-root release best-effort, campaign retention pruning on new campaign
  creation only (terminal states older than `campaign_retention_secs` pruned
  under per-campaign locks; active/recent/boundary/missing/future/locked
  retained; no periodic background pruner).
- Remote execution goes through capability-aware routing over the node
  protocol; activation/rollback/health/probe/store/eval/build/source/provider
  run as local node capabilities (`exec.*`, `store.*`, `git.sync`,
  `source.import`, `provider.run`). No SSH, remote shell or `nix copy --to
  ssh://` path exists.
- `nod exec` is an argv-only `exec.command` capability (disabled by default,
  policy/approval gated, audited, no PTY, not MCP-exposed).

### Node runtime, capabilities and open model
- Unified `nod` binary / `nod daemon` runtime with systemd unit, private/shared
  state permissions, UDS control socket and peer-credential authorization;
  node config (`node.toml`/NixOS `nod.node`) is strict and rejects legacy SSH
  fields, fixed host roles, old `.nod.toml` sections/aliases and `nod.toml`.
- Capability model: validated ids/descriptors/registries, runtime
  preconditions, plugin/provider capability descriptors, effective set =
  configured ∩ preconditions ∩ local policy; open roles/labels/tags, secret
  backend descriptors, format registry, init template lookup and open artifact
  kinds/transports; generic provider optional-operation invocation; open
  audit operation ids; built-in `build.execute` with artifacts precondition
  and explicit policy/catalog mappings.

### Transport and network
- Transport-neutral `nod-node/1` protocol with canonical framing, version/
  feature negotiation, replay-protected three-message Ed25519 handshake,
  idempotency journal, safe cancellation and in-flight limits.
- Iroh QUIC transport (`nod-iroh:v1` tickets, NodeId identity, configured/
  self-hosted relays with TLS roots and failover, direct loopback/LAN,
  connection/stream limits, reconnect, relay outage events), optional outbound
  mTLS/HTTP2 TLS fallback; no inbound TCP listener from transports (only the
  opt-in HTTP cache frontend, ADR-072) and no SSH adapter.
- Conformance suite runs identically over in-process, UDS, Iroh direct, Iroh
  local relay and TLS fallback transports.

### Artifacts and store
- Canonical signed content-addressed manifests, BLAKE3 chunking,
  `iroh-blobs` transfer with bounded parallel pulls, resume after partial
  failure, `nix-store` export/import adapters, closure/Nix-signature
  verification, GC roots, disk-space preflight and optional HTTP cache source.
- `store.pull`, `store.serve`, `cache.serve`, `cache.peer`,
  `cache.prefetch`, `cache.fetch`, `cache.keys`, `cache.scrub`,
  `cache.repair` and the full namespace cache catalog/CLI surface.
- I10 cache (ADRs 072–074) is complete: namespace-scoped FastCDC/BLAKE3 engine
  with canonical manifests/narinfo, embedded redb index, local and optional
  S3-compatible object storage, opt-in Nix HTTP read/write frontend, signing/
  trust/conflict/proof-of-possession and key rotation/retirement/revocation,
  Tier 0 on-demand local-store serving with GC-root leases, bounded Tier 1
  staging, optional Tier 1b bounded peer cache, Tier 2 retained cache with
  pins/closure-aware GC/export/delete/index rebuild, rollout-aware availability
  hints/source selection/fetch/prefetch, policy-gated `exec.build`
  build-through, non-destructive scrub and approval-gated repair, peer/tier
  protocols over Iroh, failure-injection/property/fuzz tests, `vm-cache*` VM
  checks and cache benchmarks. Explicit deferrals remain documented (TLS
  termination at a reverse proxy, no xz/bzip2, no multi-writer S3 coordination,
  no cargo-fuzz/soak workspace, no public discovery/DHT, no real-cloud S3
  tests, no fleet-wide replication).

### Security, policy, approvals, authority and audit
- Ed25519 node identity/enrollment/rotation/revocation lifecycle, trust
  anchors, tenant/trust-domain binding, signed requests, delegation grants,
  approval assertions, replay guards and single-use grant sets.
- Per-agent credentials (`nod agent add|list|revoke|rotate`, hashed private
  store, owner binding, `agent:` actors, `NOD_AGENT_TOKEN` via daemon
  `auth.resolve`).
- Policy composition: mandatory system policy + local policy + signed
  versioned/expiring platform policy layer, strict conjunction, principals
  including platform/node/role/agent patterns, atomic fail-closed reload for
  daemon/SIGHUP/MCP per call.
- Approvals: daemon-mediated approvals and pending requests
  (`approval_request`, `nod approve`, `nod approvals`), single-use/plan-bound,
  private state v3; cross-user flow through the daemon; consumed platform
  approval assertions.
- Signed audit: Ed25519 SHA-256 hash chain with head anchor, public key file,
  `nod audit --verify`, forward-only bounded outbox with acknowledged batches,
  offline buffering/retry and daemon background forwarding (`[audit.forward]`).
- Authority/leases with epochs, stale-epoch/version/conflict rejection and
  signed desired-state updates; revocation/trust updates audited.

### CLI policy and MCP hardening
- Exhaustive CLI leaf policy classification from one metadata registry;
  CLI-only `cli_*` capabilities (host-agnostic evaluation, approval refusal,
  mutating CLI audit) and catalog/control already-enforced mapping.
- Catalog-driven MCP: 58 catalog operations, 57 tools, 29 read-only tools
  (including `pull_status` and read-only build inspection), schema/annotation
  derivation, resources `nod://guide` and `nod://capabilities`, progress
  tokens, per-call policy reload and agent token resolution; no shell/exec/SSH/
  repl/dashboard tools, MCP Tasks or HTTP/SSE transport. 17 streaming catalog
  operations including `build_plan`; `nod build --plan/--status/--cancel` map
  to catalog build operations.

### Coordinator worker library and harness
- `nod-coordinator`: node registry/presence, versioned desired-state offline
  queue, lease/conflict tracking, fleet capability routing, audit collection,
  artifact/secret test ports, snapshot persistence and in-repo Iroh/TLS test
  harness for direct and customer-gateway topologies.
- Read-only catalog operations `coordinator_status`, `coordinator_nodes`,
  `coordinator_queue`, `coordinator_leases` and `nod coordinator ...`
  observation CLI.

### Machine interface and operations
- One catalog of 58 operations exposed through CLI and MCP (57 MCP tools, 29
  read-only, 17 streaming), standard envelopes, deterministic exit codes 0–4
  and committed JSON Schema snapshots (main and protocol suites, including
  `build_*` operations and `build-graph-v1` protocol messages).
- Daemon status/metrics/ownership/events/trigger/pause/resume/reload/drain,
  durable event journal, event notify hook, dashboard Daemon pane; snapshots
  expose optional workers/rollout/pull/build state and GitOps permit/rollout
  plus build lifecycle events and JSON/Prometheus build counters/gauges.
- Provider protocol with JSON Schema settings validation, optional operations
  and generic HTTP provider.

### Verification and performance
- Unit, deterministic property-style invariant tests, integration tests
  (2–3 nodes + coordinator over Iroh, TLS fallback, artifact
  resume/disk-full/large transfer, source bundles, distributed build
  failure-injection/crash consistency/protocol fuzz/domain properties and a
  second non-Nix adapter proof).
- Real NixOS VM checks (14 flake checks total: `providers`, `module-eval`,
  `vm-daemon`, `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`,
  `vm-gitops-distributed`, `vm-gitops-federation`, `vm-artifacts`,
  `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`,
  `vm-cache-fleet`):
  systemd/state/identity, direct and local-relay Iroh fleet deployment/
  rollback/lock, GitOps pool fan-out/fallback/source provisioning/artifact
  distribution, signed pull-permit delivery/policy/offline retry/persisted
  state, real distributed Nix graph campaigns/RebuildVerify/federation quotas,
  artifact transfer, TLS fallback, coordinator/gateway desired-state authority,
  cache HTTP/peer/rollout/build-through/fleet flows, policy/approvals/agent
  auth/audit and no-SSH package checks. Last recorded full gate at the 5.0.3
  release commit (2026-12-26): 1468 passed, 0 failed, 13 ignored (`doCheck =
  false` package; full suite via `cargo test --no-fail-fast --offline`).
- Ignored reproducible performance baselines for transport, streams,
  coordinator operations, audit/policy overhead, large `iroh-blobs` transfer,
  distributed build orchestration/planner/transfer/GC-root/protocol overhead
  and cache/HTTP-vs-native/Iroh behavior recorded in
  `docs/performance/iroh-baseline.md`,
  `docs/performance/cache-benchmark.md` and
  `docs/performance/distributed-build-benchmark.md` (plus D0 spike in
  `docs/performance/distributed-build-d0-spike.md`).
- Documentation handoff: ADRs 058–083, authoritative subsystem specs
  (including cache engine/tiers/trust specs, four GitOps 2.0 specs, distributed
  build core, adapter contract, GitOps integration, RebuildVerify and
  federation specs), `docs/reference/configuration.md`, self-hosted cache
  operations guide, cache positioning/limits, GitOps 2.0 and distributed build
  release notes in `CHANGELOG.md`, updated README/architecture/agent guide and
  verification matrix.

## Deferred / future roadmap

- **Current release status**: `nod` 5.0.3 (2026-12-26) releases GitOps 2.0 and
  Distributed Build D0–D4 (including the 5.0.1 zstd packaging fix, the 5.0.2
  NixOS-module metadata deserialization fix and the 5.0.3 CppNix/Lix
  source-snapshot materialization fix). Nixfiles
  migration to the current `nod.node.gitops`/runtime-only/worker module options
  is in progress as a consumer follow-up outside this repository; next features
  (F5→F9) remain planned and not started. Do not treat the items below as
  committed work.
- **GitOps 2.0 follow-ups**: consuming Nixfiles migration to
  `nod.node.gitops` and runtime-only/worker module options is in progress as a
  consumer follow-up outside this repository. Multi-writer consensus/leader
  election and shared rollout authority remain explicitly out of scope; a
  closure's derivation DAG can now
  be distributed across builders via Distributed Build, while one atomic step
  is not split and no Nix remote-store wire protocol is added. GitOps artifact
  transfer stays on the artifact data plane (`store.serve`/`store.pull`), not
  cache Tier-2. A full `nod sync` remote-cycle/canary VM check is an optional
  follow-up (in-process cycle/gate tests exist; daemon permit/rollout/build
  counters are rendered in JSON and Prometheus).
- **Distributed Build follow-ups (explicit limits)**: CppNix fixtures/
  compatibility for CA/dynamic/impure derivations (Lix rejects them typed),
  periodic/background campaign retention pruning (current pruning runs only
  on new campaign creation, never on resume/status/tick; active/recent/
  boundary/missing/future/locked campaigns are retained fail-closed), optional
  future Nix remote-store-over-Iroh
  adapter as a separate non-core adapter, and federated capacity policy beyond
  local grants/one-slot reservation (no consensus/global fair-share scheduler
  is claimed).
- **Cache deferred items** (I10 is implemented; documented limits are tracked
  in `docs/architecture/cache-positioning.md`, `docs/operations/cache.md` and
  `docs/verification-matrix.md`): cache TLS/mTLS termination in core (use a
  reverse proxy), xz/bzip2 codecs, multi-writer S3 coordination beyond
  single-writer-per-namespace with rebuildable index, real-cloud S3
  integration tests, cargo-fuzz workspace and long soak campaigns, public
  discovery/DHT/mDNS (deliberately absent), WAN/public-relay benchmarks, and
  an optional transparency/provenance log beyond signed manifests/audit.
- **Multi-tenant SaaS control plane** (separate service, not this repo):
  API/UI/OIDC/SSO/SCIM/RBAC, billing/quotas, hosted gateway/relay service,
  hosted artifact/build service, secret vault, policy-signing service,
  dashboards/compliance/support. Future services consume nod's generic ports,
  protocol and `nod-coordinator` worker library; core has no tenant or vendor
  logic.
- **Network hardening benchmarks**: OS-level network-change/NAT
  rebinding/CGNAT/IPv6-only harnesses, WAN/public-relay benchmarks, soak/leak
  testing and a future cargo-fuzz workspace; current tests cover loopback and
  local relay/tls fixtures only.
- **Production TLS gateway/coordinator service**: current checks use the
  in-repo `nod-test-harness` loopback gateway; no production gateway service
  is deployed.
- **Out-of-band lifecycle**: node runtime installation, enrollment-token
  delivery and rescue of unreachable machines remain external operator
  workflows; nod does not own them.
- **Documentation links**: distributed build specs/ADRs 080–083, D0 spike and
  D4 benchmark baseline are listed in [README.md](../../README.md),
  [overview.md](overview.md) and [verification-matrix.md](../verification-matrix.md).
