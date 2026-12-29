# nod — Store over Iroh and Remote Environments Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-072](../adr/072-cache-engine-chunks-index-and-nix-http.md),
> [ADR-080–083](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [store-path distribution](store-path-distribution.spec.md),
> [cache engine/HTTP](cache-engine-and-http.spec.md),
> [cache peer/tiers](cache-peer-serving-and-tiers.spec.md),
> [cache trust/keys](cache-trust-build-through-and-keys.spec.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [Iroh transport](iroh-transport-and-network.spec.md),
> [distributed build core](distributed-build-core.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md).

## Context and motivation

`store-path-v1` already transfers closures path-by-path over Iroh with signed
closure graphs/manifests, FastCDC/BLAKE3 chunks, delta pulls skipping locally
valid paths, strict NAR/CA/content verification, trust/revocation, staging,
GC-root leases and bounded parallel fetch. The cache subsystem adds an opt-in
stock-Nix-compatible HTTP binary-cache frontend and namespace peer tiers. That
covers durable fleet distribution well, but it leaves gaps for the wider Nix
audience:

- **Lazy access**: a consumer often needs a subset of a store path or tree
  (source tree, selected files, build inputs, `nix develop`/evaluation
  materialization) rather than downloading every chunk of every missing path.
  There is no lazy NAR/tree index, chunk-on-demand streaming or bounded
  read-ahead session; pulls eagerly fetch complete paths.
- **Remote environments**: running `nix develop`/CI/remote builds against a
  trusted node today relies on full closure transfer or external SSH/CI
  systems. There is no declared, policy-gated remote environment descriptor
  or execution model integrated with nod's node protocol, store distribution
  and trust.
- **Lightweight client**: non-fleet users on Linux/macOS should be able to use
  a trusted nod node for verified cache access, remote builds or remote
  environments without running the full NixOS module/daemon/fleet stack.
- **Nix protocol compatibility**: stock Nix reaches nod over the opt-in HTTP
  binary-cache frontend; the roadmap explicitly keeps a Nix
  remote-store-over-Iroh adapter as a separate non-core follow-up, not a core
  transport.

This direction proposes **store over Iroh beyond `store-path-v1`**: verified
lazy NAR/tree streaming and chunk-on-demand, a lightweight cross-platform
client, declared remote environments for trusted-node CI/build/dev flows, and
an optional non-core Nix remote-store adapter while preserving explicit grants,
verification-before-materialization and stock Nix compatibility boundaries.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **`store-path-v1` transfer** ([store-path-distribution.spec.md](store-path-distribution.spec.md),
  [ADR-084](../adr/084-store-path-distribution.md)) remains the canonical
  identity/manifest/chunk/NAR/CA/staging/GC/trust implementation. Lazy
  streaming uses the same signed manifests/closure bindings/chunks and strict
  validation; it adds an optional index/session layer, not a second manifest
  format or trust model. Existing delta pull stays the default for deployment
  and activation.
- **Cache HTTP frontend and peer tiers** (ADR-072–074) remain the stock-Nix
  HTTP compatibility surface and namespace cache. Lazy/remote-environment work
  does not duplicate cache tiers, S3, GC, pins or HTTP server semantics.
- **Node protocol and Iroh transport** (ADR-064/065) remain the only remote
  transport/identity/handshake/feature-negotiation mechanism. New optional
  protocol features (working names `store-stream-v1`, `env-session-v1`) are
  negotiated and fail typed on mixed peers; no SSH, no public discovery/DHT/
  mDNS, no new default listener.
- **Distributed build and store-path distribution** are the build execution
  and artifact movement substrate for remote builds/environments; pinned
  source/input closures and outputs travel via existing store-path/build
  mechanisms. No split of one atomic derivation, no new consensus/scheduler.
- **Provenance** ([supply-chain-provenance.spec.md](supply-chain-provenance.spec.md)):
  remote materialization/environment/builder inputs can be policy-gated on
  provenance later; provenance is not required for baseline `store-path-v1`.
- **Identity/boundaries**: lightweight clients reuse node identity/trust
  anchors/revocation and explicit peer grants; bootstrap/enrollment-token
  delivery stays out of band (roadmap limit). No SaaS tenant/billing/identity
  logic in core.

Existing explicit limits preserved: no public discovery/DHT/mDNS, no SSH, no
default inbound TCP listener, no Nix remote-store wire protocol in core, no
multi-writer state/consensus, and Lix 2.95.4 is the tested Nix runtime until
CppNix compatibility is live-tested.

## Goals and non-goals

### Goals

1. Add **verified lazy NAR/tree streaming and chunk-on-demand** sessions over
   Iroh, using signed content-addressed indexes bound to existing path
   manifests/NAR hashes, bounded read-ahead, resumable staging and fail-closed
   verification.
2. Provide a **lightweight cross-platform client** (Linux/macOS) that uses a
   trusted nod node without requiring NixOS systemd, a flake/GitOps checkout or
   fleet membership, with explicit grants/trust and local Nix integration.
3. Define **remote environment descriptors** for trusted-node
   `nix develop`-style materialization, CI and remote builds: pinned source/
   closure, platform/features, declared environment/resources/budget,
   argv-only job execution through existing opt-in capabilities, and no
   arbitrary shell exposure through MCP.
4. Support **remote build/dev acceleration** where the client runs Nix locally
   against verified fetched/built closures, or trusted nodes run declared
   jobs/builds and return verified closures via store-path distribution.
5. Keep **explicit grants, trust and policy**: configured peers/trust anchors,
   no public discovery, revocation, least authority, approvals and audit for
   elevated operations; no hash-only oracle or arbitrary path lookup.
6. Preserve **stock Nix compatibility**: existing HTTP binary-cache frontend
   stays the stock client baseline; an optional **non-core** Nix
   remote-store-over-Iroh adapter is a separate adapter/binary with its own
   compatibility matrix and live tests, never a core dependency.

### Non-goals and limits

- Not a replacement for `store-path-v1` eager delta pulls or cache tiers; not
  a new content-addressed store, chunking format or NAR verifier.
- Not an interactive remote shell/PTY product in core and not an MCP
  shell/exec/SSH/repl tool. Interactive `nix develop` experience is delivered
  by running Nix locally on the lightweight client; remote CI/build jobs are
  argv-only declared operations through existing opt-in capabilities. An
  optional interactive-session adapter would be separate, explicitly gated and
  never MCP-exposed.
- No Nix remote-store wire protocol in `domain/`/`application/` or core
  protocol dependency; the adapter is optional/non-core and may require a
  local Nix store backend/plugin/shim whose feasibility is upstream-dependent.
- No public DHT/mDNS/discovery, no relay-as-authority, no inbound listener by
  default, no SaaS/hosted client registry.
- Lazy access does not weaken verification: no unverified bytes become valid
  Nix store paths; full path import still requires full NAR hash/size and
  metadata verification. Lazy readers operate on verified chunks/indexes and
  quarantine on mismatch.
- macOS/Linux client support is limited to what is actually tested and
  recorded; Nix installation/permissions (root/daemon vs single-user store)
  remain environmental constraints.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`LazyPathIndex`** (`StorePathStreamDescriptor`) — versioned canonical
  content-addressed index for a store path/tree, bound to `store_path`,
  `nar_hash`/`nar_size`, manifest hash, chunk map and source/serving identity.
  Maps logical paths/NAR byte ranges to ordered chunk ranges/offsets and
  verifies against the signed manifest; any index inconsistent with the
  path/manifest fails typed. Tree/lazy-tree traversal metadata is adapter
  data; no Nix-specific fields in domain beyond generic path/range/chunk
  descriptors.
- **`StreamSession` / `LazyReadRequest` / `ChunkDemand`** — bounded session
  identity, closure/path binding, requested ranges/chunks, read-ahead window,
  concurrency/timeout/byte limits, resume cursor, cancellation and quarantine
  state. Demand is authorized only inside a published closure binding and
  explicit peer grant, never arbitrary lookup.
- **`RemoteEnvironmentDescriptor`** — open versioned descriptor for a remote
  environment/job on a trusted node: pinned source revision/closure digest
  (or explicit build request reference), platform/architecture/feature labels,
  declared non-secret environment variables and secret references, working
  directory/mount constraints, network policy reference, argv-only entrypoint
  for CI/build jobs (no shell string), resource limits (CPU/memory/disk/
  timeout/concurrency), TTL and declared outputs/store roots, required
  capabilities/features, policy/approval hints. Open validated descriptors for
  environment kinds/runners; no vendor/cloud/hypervisor enums.
- **`ClientProfile`** — minimal identity/trust/state/limits configuration for
  lightweight clients: node identity key reference, trust anchors/tenant/trust
  domain, server peer id/ticket references, explicit grants, local Nix store
  adapter selection and cache/state paths. No GitOps scope, NixOS module or
  fleet ownership requirement.
- **`RemoteBuildRequest/Result`** — binds existing build plan/campaign
  semantics (source pin, adapter, verification) to a trusted node; results
  return verified `StoreClosureRef`s through store-path distribution, not a
  parallel build result format.
- **`MaterializationDecision`** — verification/trust/policy result for
  serving/importing a path or streaming frame; typed deny/quarantine on any
  mismatch.

Ports: `LazyIndexPort` (build/fetch/verify signed path/tree index adapters),
`LazyChunkSourcePort`/`LazyChunkServePort` (demand fetch/stream adapters over
Iroh node protocol), `StagingMaterializerPort` (reuse/coordinate core
store-path staging, chunk verification, GC leases, NAR assembly/import),
`RemoteEnvironmentPort` (declare/validate/run jobs on trusted nodes through
existing capability/routing ports), `LightweightStorePort` (local Nix store
integration on Linux/macOS: local CLI/daemon/adapter boundary),
`ClientIdentityPort`/`TrustPort` (existing identity/trust ports in a minimal
profile), `EnvironmentRunnerPort` (open runner adapter: declared argv job,
sandbox/isolation descriptor; no hardcoded container/VM/cloud implementation
in core), `NixRemoteStoreAdapterPort` (boundary for optional external adapter;
not required by core). Adapters: `store-path-v1` Iroh client/server extended
with streaming feature, local Nix store adapter, filesystem client state,
environment runner adapter(s) (test/local adapters first, external non-core
adapters later), optional Nix protocol shim.

### Open descriptors and protocol contracts

- **Protocol**: extend `nod-node/1` optional features (working names
  `store-stream-v1` and `env-session-v1`) negotiated with `capabilities-v1`;
  messages are strict canonical JSON (`deny_unknown_fields`, bounds), signed/
  authenticated through the existing handshake, tenant/trust-domain bound,
  request IDs/idempotency, expiry where mutating, and progress/cancel
  semantics. Mixed peers lacking the feature fail typed
  (`store.unavailable.feature`/capability version mismatch); no fallback to
  unverified streaming or automatic HTTP exposure.
- **Lazy index contract**: index descriptor type/version + canonical hash;
  signed by the serving node and/or bound to the signed manifest/closure
  digest; includes chunk/range map and path tree mapping with strict bounds
  (entry count/size/depth/references); reads are range/chunk requests with
  expected hash and manifest/index hash. The server only serves chunks inside
  a published closure binding and granted peer scope; no arbitrary path/hash
  oracle. Index generation/consumption is adapter-level (NAR/tree parser);
  domain validates structure/bindings generically.
- **Remote environment contract**: environment descriptor kind/version open,
  validated structurally (strict unknown-field rejection, bounded strings/
  collection, secret-like metadata rejection), referencing existing source
  pin/closure/build plan and existing capabilities (`build.execute`,
  optional `exec.command` argv-only, store capabilities). Execution requires
  an explicit runner adapter descriptor (isolation/sandbox/network/platform
  features) and platform/feature match; unsupported runner/platform fails
  typed. No free-form script/shell field.
- **Stock Nix compatibility**: existing opt-in `[cache.http]` frontend remains
  the stock-Nix HTTP binary-cache surface. The optional remote-store adapter
  translates a stock Nix remote-store backend/local shim onto an explicit
  nod peer grant and signed protocol; its wire/store semantics live outside
  core and must be live-tested against supported Lix/CppNix versions before
  any compatibility claim. Any local client HTTP bridge (if accepted for
  `substituters`) is loopback-only, explicit/off-by-default and documented as
  an opt-in listener decision—not silently enabled.
- **Lightweight client config**: reuse strict config types where possible in a
  minimal standalone profile; no NixOS module required; unknown fields/
  legacy fields rejected; ticket/NodeId explicit, trust anchors and grants
  explicit; no discovery dependencies.

### State, consistency and idempotency

- **Sessions and staging**: lazy chunk downloads reuse core store-path staging
  (content-addressed chunks, refcounted reservations, quotas, disk preflight,
  TTL, locks, non-destructive cleanup, GC-root leases). No new chunk format;
  verification boundaries are per-chunk hash/length, index/manifest
  signature/binding, and final NAR hash/size on path completion.
- **Materialization ordering**: a local Nix store path is imported/registered
  only after full NAR assembly and strict verification; partial/lazy data
  lives in staging/quarantine or an explicitly non-store reader namespace.
  Readers that consume frames before full path completion are adapter-scoped,
  verify every chunk/frame against the signed index/manifest, and quarantine
  on mismatch; they never make an incomplete path visible as a valid store
  path. On failure, complete valid paths remain, staged verified chunks can
  resume within TTL, corrupt data is evicted/quarantined, no partial import.
- **Idempotency**: stream reads are idempotent by content; retries/reconnects
  resume from verified staging with bounded backoff; environment job submission
  uses deterministic request/plan hashes and idempotency keys, with existing
  build campaign/operation journal semantics where applicable. Duplicate job
  submission replays result/status or rejects conflicting request typed.
- **Client state**: lightweight client state directory (user-scoped default,
  file permissions restrictive) holds identity key reference, trust config,
  bounded chunk/cache state and session journals; no secrets in reports/logs;
  cleanup/pruning bounded; cross-platform path/config adapters isolate OS
  differences. No multi-writer shared state/consensus; one client process
  coordinates its own staging via existing locks.
- **Environment lifecycle**: TTL/budget enforced; cancellation cooperative and
  leaves no running orphan where runner supports it; outputs are published via
  existing store-path publication/GC leases; runner cleanup/quarantine
  semantics documented; no hidden persistent remote session state in core.
- **Resume/compat**: protocol session state is ephemeral/bounded; index/session
  schema and protocol features are versioned; old descriptors/state fail typed
  without migration shims.

### Trust, security, policy, approvals and audit

- **Grants and authorization**: explicit peer grants (`[peers.<name>]`
  `store_serve`/namespace scope and new feature grants/limits in strict config)
  and local trust policy (`[store.trust]`) gate serving/pulling; lightweight
  client server entries are explicit NodeId/ticket/trust anchors; no public
  discovery/DHT/mDNS, no wildcard serving or hash-only lookup. Rate limits,
  concurrency/bandwidth caps, denial events and revocation checks extend the
  existing serving model. Revoked/expired keys/nodes fail closed.
- **Lazy verification threat model**: malicious/corrupt source, poisoned or
  mismatched index, truncated/extra chunks, range overlap/gap, path traversal
  or symlink tricks in tree index, replay/stale manifest, serving-node
  equivocation, denial of service, local staging tampering. Mitigations:
  signature/binding verification of index to manifest/closure, strict NAR/tree
  parser validation, per-chunk hash/length checks, bounded read-ahead/total
  bytes, quarantine and source fallback/quarantine map, final full NAR hash,
  no partial import, trust/revocation, bounded denial accounting.
- **Remote environments**: trusted-node execution uses existing capability
  routing/policy/approvals/audit; explicit authorization for source/closure
  inputs and job execution; secret values never in descriptors; secret
  references only via existing secret mechanisms; declared argv job only (no
  shell string), isolation/network policy descriptor enforced by runner
  adapter and fails closed if unsupported; resource/timeouts/disk preflight
  prevent exhaustion; outputs verified before serving/publication; audit
  records job identity, source pin/closure digest, policy/approval, outcome
  without args/env secrets.
- **Lightweight client**: identity lifecycle/key storage in private state
  (0600/0700), explicit enrollment/pairing out-of-band, no implicit root or
  full-fleet privileges; least capability grants; local Nix store permissions
  respected (no privilege escalation; if local store requires root/daemon the
  adapter reports typed permission/precondition failure). No secrets in argv/
  logs/state/events/audit; tickets are public addressing metadata and omitted
  from reports/events/audit/metrics as in core.
- **No shell boundary**: MCP exposes no shell/exec/SSH/repl regardless of
  remote environment capability. Interactive remote shell is out of core
  scope; any future opt-in remote session adapter is separate, explicitly
  approved by ADR, never exposed via MCP, and not required for `nix develop`
  local acceleration or CI argv jobs.
- **Policy/approvals**: store streaming/pull follows existing policy/approval
  rules; remote environment jobs that execute builds/argv commands require
  policy authorization and approvals as existing capabilities demand; optional
  provenance gate can require valid attestations for source/closure before
  materialization/execution (integration point only).

### CLI, catalog, MCP and schemas

- Proposed catalog operations (working names; finalize in ADR): read-only
  stream/session/status inspection where useful; lazy fetch/import is an
  extension of `store_pull`/local client commands rather than a second path
  transfer tool, with explicit `--lazy`/stream options or a dedicated
  capability/operation if semantics differ; remote environment `env_plan`/
  `env_status`/`env_run`/`env_cancel` (approval-gated, argv-only) using
  existing catalog/envelope patterns; lightweight client CLI can work without
  daemon for local/offline verification and with local daemon if present.
- MCP: read-only status/plan/inspection may be exposed; job execution only via
  existing/approved catalog operations with destructive/open-world annotations
  and approvals; never a shell/exec/SSH/repl or interactive PTY tool. No new
  transport; existing progress/cancellation limits documented (MCP pulls lack
  an external cancel trigger today—design streaming cancels accordingly or
  document limit).
- Schemas: new DTOs/descriptors/protocol messages get committed JSON Schema
  snapshots (main and protocol suites), strict versioning; CLI policy table
  exhaustive coverage for new leaves; command behavior follows deterministic
  exit codes/envelopes.
- Stock Nix surfaces remain opt-in and documented: HTTP cache frontend
  unchanged; optional non-core remote-store adapter has its own CLI/package
  surface outside core catalog claims (or explicitly separate adapter binary).

### NixOS module and configuration

- Server/node: strict `[store]` extensions (for example bounded
  `[store.lazy]`/feature grant fields or peer grant feature descriptors) and
  `[environment]`/runner descriptors, off by default; matching
  `nod.node.*` module options; reuse existing identity/Iroh/trust/store
  config. Existing configs unaffected unless enabling new features.
- Lightweight client: standalone strict config profile (CLI `--config`/default
  user config path) with validation shared where possible; no NixOS module,
  systemd unit, flake, GitOps scope or root requirement claimed; optional OS
  packaging (Linux/macOS) keeps binary single and cross-platform, OS-specific
  service integration (launchd/systemd user units) optional and adapter-level,
  not core runtime requirement.
- Module/config validation rejects invalid/unknown fields, relative durable
  paths, dangerous listener/runner combos, unbounded limits and grant
  contradictions; module-eval fixtures cover options.

### Observability and errors

- Stable typed errors extending existing store/environment codes (for example
  `store.stream.*`/`store.lazy.*`, `env.descriptor_invalid`,
  `env.unsupported`, `env.denied`, `env.limit`, `env.runner_unavailable`) via
  `NodError`/protocol error bodies with bounded secret-free details.
- Events/metrics for lazy sessions (chunks/bytes/read-ahead hits/quarantines/
  fallbacks), streaming latency/errors, client materialization outcomes,
  environment job lifecycle/limits/denials, audit for mutating/session
  operations; low-cardinality bounded labels (path hashes, not tickets/
  secrets). Conditions/progress reuse existing operation progress and
  cancellation semantics.
- Honest reporting of unsupported stock-Nix versions/features and untested
  platforms; benchmark/verification entries required before compatibility
  claims.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; claims follow
live tests and verification-matrix entries.

### Slice 1 — Lazy index/session model and protocol feature

- Domain indexes/session/request/limit/quarantine models, canonical signing/
  binding to manifest/closure, protocol codec messages and feature negotiation
  (working `store-stream-v1`); no eager replacement of `store-path-v1`.
- Proof: unit/property tests for index canonical hash, boundary/range/chunk
  map validation, traversal/overlap/gap rejection, session limits and hash
  chaining; codec/fuzz hardening and mixed-peer negotiation typed refusal
  tests; fake source adapter tests.
- Acceptance: indexes deterministically bind to existing signed manifests/
  closure digests; malformed/mismatched index fails typed; no regression to
  `store-path-v1` schemas/state; old peers fail typed.

### Slice 2 — Verified lazy chunk streaming, staging and materialization

- Implement chunk-on-demand serving/pull in core store-path adapters reusing
  staging/locks/GC leases; bounded read-ahead, resume, quarantine/fallback,
  final NAR verification and import; optional lazy-tree reader adapter for
  local/test consumers; no partial store visibility.
- Proof: unit/integration tests for demand reads, read-ahead bounds, resume
  after drop, corrupt/truncated/missing chunks, disk-full preflight, concurrent
  streams and source failover; failure-injection matrix; real-Iroh test and
  VM extension (cache/artifacts disabled) with Lix 2.95.4, verifying
  materialized path equals eager pull result and tamper is rejected; property
  tests for staging invariants.
- Acceptance: no path becomes valid before full NAR/metadata verification;
  chunk tampering quarantines/fails closed; resume reuses verified staging;
  bounded memory/disk verified; failed streams leave no corrupt store path.

### Slice 3 — Lightweight client and remote environment jobs on trusted nodes

- Standalone client profile/identity/trust config, local Nix store adapter on
  Linux/macOS, explicit peer grants/pairing (out-of-band), direct verified
  materialization and local `nix develop`/build acceleration; remote
  environment descriptor + argv-only job execution on trusted nodes using
  existing build/exec capabilities, output return via store-path distribution
  and audit/policy/approval integration. Add catalog/CLI/schema snapshots and
  NixOS module options for server-side features.
- Proof: integration tests over in-process/Iroh transport for client
  pull/materialize/revocation/denial/no-public-discovery; CLI/envelope tests;
  VM test with lightweight client VM (or Linux container fixture) fetching from
  a trusted node without NixOS-module/fleet config; failure injection for
  offline server, revoked client, expired ticket/trust, permission failure,
  job timeout/cancel; macOS compile/CLI smoke evidence if a runner exists,
  otherwise mark macOS untested in verification matrix (no false claim).
- Acceptance: client works without daemon/fleet/flake checkout and verifies
  all manifests/closure/chunks/NAR before local store materialization;
  explicit grants/trust/revocation enforced; remote jobs are descriptor/
  capability-gated, argv-only, audited and never MCP-shell; schemas/config
  validated.

### Slice 4 — Optional non-core Nix remote-store adapter and compatibility matrix

- Separate non-core adapter/crate/binary mapping a stock Nix remote-store
  backend interface/local shim to explicit nod grants and signed protocol,
  with its own versioned descriptor, limits and compatibility fixtures; keep
  core protocol free of Nix store wire types and no dependency added to core.
  Evaluate any loopback HTTP bridge decision explicitly; no default listener.
- Proof: offline protocol fixture tests plus live tests against supported
  Lix/CppNix builds in dedicated VMs where available; conformance matrix
  recorded (version, operations supported, failures); failure-injection for
  grant/trust/denial/limits; security review of no-path-oracle/authorization
  boundaries; existing cache HTTP frontend regression tests remain green.
- Acceptance: adapter works only with explicit grants/trust and never bypasses
  `store-path-v1` verification; unsupported Nix versions/operations fail typed;
  no Nix protocol coupling in core/domain/application; documentation states
  what is live-tested and what remains unverified.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Interactive remote `nix develop`/shell vs no-shell boundary | Run `nix develop` locally on the lightweight client with verified store/build acceleration; remote CI/build jobs are argv-only catalog capabilities. No interactive remote shell/PTY in core; any future interactive adapter is separate, explicit, never MCP-exposed. |
| Lazy verification vs Nix store validity | Never register a partial path in the Nix store; verify per-chunk/signed index into staging/quarantine and verify full NAR before import. Lazy readers are adapter-scoped and fail closed on any mismatch. |
| Stock Nix remote-store adapter feasibility | Keep it optional/non-core, start only after upstream store backend/shim design is validated; use existing HTTP binary-cache frontend as the supported stock-Nix baseline until live tests exist. |
| Local HTTP bridge for stock `substituters` on lightweight clients | Prefer direct local store import; if a loopback HTTP frontend is added, make it explicit/off-by-default, bind loopback only and update the "only opt-in listener" invariant documentation rather than enabling silently. |
| Client identity/pairing UX | Explicit trust anchor + server NodeId/ticket/one-time out-of-band pairing token; no discovery/DHT/mDNS; revocation immediate; no implicit fleet membership or GitOps scope. |
| Client state/cache location and permissions | User-scoped state directory with restrictive permissions by default; optional system-wide config for shared machines; bounded cache with explicit quota/prune commands. |
| Remote job security/resource limits | Argv-only descriptors, runner isolation/network policy descriptor validated and matched, approval per policy, bounded CPU/memory/disk/time/output, no secrets in descriptors, outputs published with GC leases. |
| macOS/Linux test coverage | Linux is first-class VM/integration tested; macOS claims only after CI/runner evidence, otherwise documented as untested limit; avoid OS-specific logic in domain/application. |
| Packaging boundary for client/remote-store adapter | Lightweight client can be a `nod` profile/subcommand in this repo if it stays small; remote-store adapter stays separate non-core crate/project to protect core boundary. |
