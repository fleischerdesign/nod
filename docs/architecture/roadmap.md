# nod — Architecture Roadmap

> **Status:** Current — implemented `nod` v4 capabilities: I1–I10 engineering,
> local security hardening (H1–H6), the Iroh-only transport migration, the
> complete self-hosted namespace cache/peer mesh and GitOps 2.0 (ADRs 075–079),
> with docs synchronized for the release notes in `CHANGELOG.md`. Historical
> SSH/agentless entries in older ADRs/specs are annotated as superseded.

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
  no split derivation across builders, artifact data plane only (not cache
  Tier-2), pull targets require authority/artifacts/capabilities. Daemon
  permit/rollout counters are exposed in JSON and Prometheus
  (`nod_*_total`).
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
  audit operation ids.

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
- Catalog-driven MCP: 52 catalog operations, 51 tools, 24 read-only tools
  (including `pull_status`), schema/annotation derivation, resources
  `nod://guide` and `nod://capabilities`, progress tokens, per-call policy
  reload and agent token resolution; no shell/exec/SSH/repl/dashboard tools,
  MCP Tasks or HTTP/SSE transport.

### Coordinator worker library and harness
- `nod-coordinator`: node registry/presence, versioned desired-state offline
  queue, lease/conflict tracking, fleet capability routing, audit collection,
  artifact/secret test ports, snapshot persistence and in-repo Iroh/TLS test
  harness for direct and customer-gateway topologies.
- Read-only catalog operations `coordinator_status`, `coordinator_nodes`,
  `coordinator_queue`, `coordinator_leases` and `nod coordinator ...`
  observation CLI.

### Machine interface and operations
- One catalog of 52 operations exposed through CLI and MCP (51 MCP tools, 24
  read-only), standard envelopes, deterministic exit codes 0–4 and committed
  JSON Schema snapshots (main and protocol suites).
- Daemon status/metrics/ownership/events/trigger/pause/resume/reload/drain,
  durable event journal, event notify hook, dashboard Daemon pane; snapshots
  expose optional workers/rollout/pull state and GitOps permit/rollout events
  and JSON counters.
- Provider protocol with JSON Schema settings validation, optional operations
  and generic HTTP provider.

### Verification and performance
- Unit, deterministic property-style invariant tests, integration tests
  (2–3 nodes + coordinator over Iroh, TLS fallback, artifact
  resume/disk-full/large transfer, source bundles).
- Real NixOS VM checks (`providers`, `module-eval`, `vm-daemon`, `vm-fleet`,
  `vm-gitops-build`, `vm-gitops-pull`, `vm-artifacts`, `vm-cache`,
  `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`):
  systemd/state/identity, direct and local-relay Iroh fleet deployment/
  rollback/lock, GitOps pool fan-out/fallback/source provisioning/artifact
  distribution, signed pull-permit delivery/policy/offline retry/persisted
  state, artifact transfer, TLS fallback, coordinator/gateway desired-state
  authority, cache HTTP/peer/rollout/build-through/fleet flows,
  policy/approvals/agent auth/audit and no-SSH package checks.
- Ignored reproducible performance baselines for transport, streams,
  coordinator operations, audit/policy overhead, large `iroh-blobs` transfer
  and cache/HTTP-vs-native/Iroh behavior recorded in
  `docs/performance/iroh-baseline.md` and
  `docs/performance/cache-benchmark.md`.
- Documentation handoff: ADRs 058–079, authoritative subsystem specs
  (including cache engine/tiers/trust specs and four GitOps 2.0 specs),
  `docs/reference/configuration.md`, self-hosted cache operations guide, cache
  positioning/limits, GitOps 2.0 release notes in `CHANGELOG.md`, updated
  README/architecture/agent guide and verification matrix.

## Deferred / future roadmap

- **GitOps 2.0 follow-ups**: consuming Nixfiles must migrate to
  `nod.node.gitops` and runtime-only/worker module options in a separate
  follow-up. Multi-writer consensus/leader election and splitting one Nix
  derivation closure across builders remain explicitly out of scope; GitOps
  artifact transfer stays on the artifact data plane (`store.serve`/
  `store.pull`), not cache Tier-2. A full `nod sync` remote-cycle/canary VM
  check is an optional follow-up (in-process cycle/gate tests exist; daemon
  permit/rollout counters are rendered in both JSON and Prometheus).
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
