# ADR-081: Distributed Build Leases, Fencing, Protocol Feature and Configuration

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-050 (fleet ownership and deployment locks), ADR-063 (capability model and open taxonomies), ADR-064 (node protocol and Ed25519 identity), ADR-068 (remote trust, policy, approvals and authority), ADR-075 (unified runtime and optional workers), ADR-076 (deterministic plan and hash), ADR-077 (builder pool and distribution), ADR-078 (rollout state, authority and federation), ADR-079 (signed pull permits)
- **Related:** ADR-053 (observability, streaming and metrics), ADR-060 (daemon-mediated approvals and state layout), ADR-066 (artifacts), ADR-071 (evaluate once, realize once), ADR-080 (graph protocol and adapter SPI), ADR-082 (verification modes and rebuild verification), ADR-083 (builder federation and shared builders), [distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md), [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md)


> **Amended 2026-12-27 (ADR-084):** `BuildLease.input_refs`,
> `BuildOutputEvidence.reference`, input materialization and cached presence
> carry `BuildContentRef` (`StoreClosure` for native Nix closures, `Artifact`
> for opaque generic content). Schema versions for lease/messages/graph/plan/
> step result and builder/campaign state are 2; the optional protocol feature
> is `build-graph-v2`. Builder role validation requires `store.serve`
> capability + `[store.serve].enabled`, node identity and enabled Iroh
> transport (not artifacts); Nix outputs are published store closures with
> signed closure refs/evidence, GC-root leases and remote closure-digest
> verification. Cross-node graph builds with remote builders still need
> `[artifacts]` enabled for the graph document/opaque adapter content and fail
> typed `artifact.unavailable` during dispatch/remote transfer when disabled.
> `BuildStepResultAck.retain_outputs` keeps retained RebuildVerify outputs
> leased/served until the final ack; output publication TTL is
> `[store.cleanup].published_root_ttl_secs`; accepted outputs stay published
> until TTL while rejected/unservable outputs release references. Cached output
> reuse verifies signed `BuildOutputEvidence` against plan trust/local identity
> and rebuilds legacy unsigned records.

## Context

Distributed build needs one campaign authority per campaign, many concurrent
per-step assignments across builders, replay/stale-work rejection, a new
optional protocol feature and message set, a builder capability/config
surface, and catalog/policy/audit/events/metrics/usage integration. D0
validated the proposed design against the existing nod primitives and found
concrete constraints that shaped the final implementation:

- the node protocol already defines `build_request`/`build_result` messages;
- the existing authority lease is a single desired-state lease, not a
  multi-step campaign lease;
- the existing node capability policy mapping fell back to `fleet_status` for
  unknown capability ids;
- the existing CLI artifact commands did not consistently bind `--node-config`
  state/config paths;
- the artifact port had no GC-root release operation and artifact manifests
  carry a timestamp;
- generic usage/metering existed only for the cache engine, and events/metrics
  were additive structures with hardcoded catalog/MCP counts.

D0–D4 implemented the final design below; the implementation status,
hardening and benchmarks are recorded in ADR-080/082/083, the four specs and
[distributed-build-benchmark.md](../performance/distributed-build-benchmark.md).

## Decision

### 1. Campaign authority, per-step leases and fencing

- **One authority per campaign, no consensus.** A campaign has one
  coordinator authority identity and a persisted monotonic `authority_epoch`
  and `authority_sequence` in campaign state; takeover increments the epoch
  and invalidates outstanding leases/fencing tokens. Builders reject stale
  epochs/sequences and old fencing tokens (`build.stale_fencing`,
  `build.authority_lost`, `build.lease_expired`).
- **Per-step signed leases.** `BuildLease` is a signed, time-bounded offer
  for one step or a bounded batch of steps containing campaign id,
  `plan_hash`, graph digest and step refs, input digests/refs, requirements,
  verification mode, coordinator/builder ids, authority identity, epoch,
  sequence, a monotonic fencing token, nonce, issued/expiry timestamps,
  bounded policy constraints, optional content-addressed graph ref and an
  Ed25519 signature. `BuildLeaseAck` confirms queueing/acceptance only, never
  completion. `BuildClaim` is the authenticated builder pull-mode request;
  responses are signed leases or typed refusal.
- **Fencing and idempotency.** A result is accepted only from the currently
  active lease/fencing token. Duplicate/late/stale results are rejected or
  recorded idempotently without overwriting newer outputs; lease expiry uses
  bounded clock-skew tolerance (`MAX_CLOCK_SKEW_SECS = 60` in
  `nod-domain/src/trust.rs`). Cancellation/epoch change invalidates
  outstanding leases via cancel/expiry/fencing; builders stop best-effort.
  The builder validates signature/binding, authenticated coordinator peer,
  builder id target, tenant/trust-domain, epoch/sequence/fencing, nonce replay
  and policy before admission.
- **Builder admission is authoritative.** Builders persist accepted lease and
  execution state write-ahead before ack/build; global slots, disk preflight
  (`min_free_bytes`/`build.disk_full`) and explicit per-coordinator
  quotas/grants are enforced locally. Multiple federated coordinators share a
  builder only through explicit config/policy grants and quotas; there is no
  cross-coordinator double booking or consensus/CRDT claim (ADR-083).
- **State layout.** Coordinator campaign documents live under shared state
  (`<state>/shared/build-campaigns/<campaign-id>.json`, atomic shared write,
  mode `0660`, schema version 2, validated on load/save, bounded lease ledger and
  failure detail) with a per-campaign lock (`<campaign-id>.lock`, `0660`,
  non-blocking exclusive `flock`, typed conflict when held). Builder lease/
  fencing/result replay state lives in private state
  (`<state>/private/build/state.json`, atomic owner-only `0600`, schema version 2,
  bounded lease history 512, nonce history 4096, result history 512). Local
  content-addressed build graphs/blobs use
  `<state>/shared/build-artifacts/{graphs,blobs}`. These follow the existing
  `state/shared.rs` helpers and `PrivatePullPermitStore` pattern. On creation
  of a new campaign in `start_campaign` (not resume/load), the coordinator
  prunes expired terminal campaign documents per `[build].campaign_retention_secs`
  under per-campaign locks where configured (see Known limits).
- **Existing authority primitive is not reused as a multi-lease store.**
  `AuthorityState`/`DesiredStateLease` in `nod-domain/src/authority.rs`
  models one active desired-state lease with epoch/sequence checks, renew
  (never shorten expiry), revoke and stale-epoch rejection. Its invariants
  are reused, but distributed build has typed campaign/builder lease/fencing
  state with many concurrent per-step leases and replay history; desired-state
  lease semantics and messages stay separate.
- **Crash/resume semantics.** Coordinator restart with matching
  plan/graph/source/adapter/verification resumes incomplete campaigns,
  re-verifies persisted/available outputs, re-dispatches missing steps under
  new leases/fencing, skips completed/verified steps and never duplicates
  active execution/activation. Changed plan/verification or corrupt/
  inconsistent state is refused typed (`build.resume_mismatch`,
  `build.state_inconsistent`); old fencing tokens are rejected. Builder
  restart expires out-of-date leases, marks interrupted active steps
  failed/cancelled with signed results and resends already completed signed
  results idempotently until acknowledged. A failed write-ahead save rolls
  back in-memory builder state instead of admitting phantom slots/leases.

### 2. Protocol feature `build-graph-v2` and message constraints

- The optional node-protocol feature `build-graph-v2`
  (`nod-protocol/src/lib.rs:21`) is advertised alongside `store-path-v1` and
  `gitops-permit-v2`; `capabilities-v1` remains the only required feature so
  base `nod-node/1` compatibility is preserved. The protocol server/client require
  feature negotiation before sending or accepting build messages and reject
  unnegotiated peers with typed `capability.version_mismatch` and no silent
  downgrade (same pattern as `require_gitops_permit_feature`).
- **Distinct message names and wire tags.** Existing `Message::BuildRequest`
  and `Message::BuildResult` keep their wire tags `build_request`/
  `build_result` and schema snapshots. Distributed build uses:
  `BuildLease` (`build_lease`), `BuildLeaseAck` (`build_lease_ack`),
  `BuildClaim` (`build_claim`), `BuildProgress` (`build_progress`),
  `BuildCancel` (`build_cancel`), `BuildStepResult` (`build_step_result`) and
  `BuildStepResultAck` (`build_step_result_ack`). Existing
  `LeaseRenew`/`LeaseRevoke`/`LeaseAck` remain desired-state authority lease
  messages; build lease renewal is carried by `BuildProgress`.
- Messages use canonical JSON strict fields/limits (`deny_unknown_fields`,
  8 MiB frame maximum, depth/string/collection bounds, bounded step lists),
  Ed25519 signature over canonical fields excluding `signature`, tenant/
  trust-domain and authenticated-peer binding, nonce/expiry/clock-skew
  validation and bounded collections. Large graphs, evidence, logs and
  content-addressed graph documents are referenced by digest through generic
  artifacts and native closures through `StoreClosureRef` rather than embedded
  inline (`graph_ref`/content-addressed stores): graph documents/opaque
  adapter content through the generic artifact plane and native store closures
  through `StoreClosureRef`.
  Every new message has validation, protocol schema snapshots under
  `docs/reference/schemas/protocol/` and D4 codec/fuzz hardening tests
  (`crates/nod-protocol/tests/build_protocol_hardening.rs`).
- Verification on receipt follows the `accept_gitops_permit` pipeline
  (`nod-application/src/remote_security.rs`): configured build runtime/adapter,
  structural validation, signature/expiry/skew, tenant/trust-domain binding,
  authorized signer (authority/grant/trust anchor), authenticated peer
  binding, duplicate id/stale epoch/sequence/fencing/nonce replay checks,
  persisted private/public state write-ahead before ack/execution, and
  audit/event emission. Rejected leases/results never mutate state. Results
  carry signed provenance/output `BuildContentRef`/status/usage and are verified
  under the campaign's verification mode before acceptance; secrets never
  appear in messages, leases, results, plans, events, audit or logs.
- Remote transport remains the node protocol over Iroh (optional outbound TLS
  fallback); no SSH, no new inbound listener, no public DHT dependency.
  Optional builder pull/claim mode uses outbound Iroh claims (`BuildClaim`)
  and progress/renewal; no inbound listener is required.

### 3. Capability, catalog, policy, audit and observability

- `build.execute` is a builtin open capability id
  (`nod-domain/src/capability.rs`, advertised via `NodeDescriptor`; no
  artifacts feature precondition). Builders require `build.execute`, an
  adapter, node identity + enabled Iroh transport, `store.serve` capability
  and `[store.serve].enabled = true`; the NixOS builder helper and module
  append build/store capabilities when builder config is rendered and assert
  identity/Iroh. `[artifacts]` remains required only for cross-node
  graph-document/opaque content transport and fails typed
  `artifact.unavailable` during remote dispatch/transfer when disabled. Open
  adapter/feature/platform metadata stays in descriptors, never closed enums.
- **Policy mapping is explicit.** `policy_capability_for_node` and governance
  mappings include build capability/operation names (`build.execute`,
  `build.plan`, `build.status`, `build.cancel`) instead of falling through to
  `fleet_status`. Policy actors are open patterns; remote node principals
  require explicit grants, approvals bind `plan_hash`, and `plan_required`
  refuses missing plan hashes. Builder slots/quotas are enforced by builder
  config/state and explicit grants, not inferred from policy. Build policy
  hooks use open action ids (`build.plan`, `build.lease`, `build.claim`,
  `build.execute`, `build.verify`, `build.result`, `build.cancel`,
  `build.status`).
- Catalog remains the single source of truth in
  `nod-application/src/catalog.rs`: `build_plan`, `build_status`,
  `build_cancel`, `build_builders`, `build_queue` and `build_leases` are
  registered with typed DTOs, policy/approval metadata and schema snapshots
  for both suites (`docs/reference/schemas/build_*.json`). Current surface
  after distributed build: 60 catalog operations, 59 MCP tools, 30 read-only
  tools, 18 streaming operations (`build_plan` added).
- Audit uses the open `AuditOperation` id with `AuditOperation::build()`
  records for plan/approval binding, lease/completion verification and final
  results through the signed hash chain/forwarding without secrets. Events
  are the additive `Event::Build*` lifecycle kinds (`build_plan_previewed`,
  `build_plan_fallback`, `build_campaign_*`, `build_lease_*`,
  `build_step_*`, `build_verification_failed`, `build_policy_denied`,
  `build_revoked`). `RuntimeMetrics` adds build campaign/lease/step/retry/
  fallback/verification/bytes counters and active lease/step/queue/slot
  gauges; Prometheus renders `nod_build_*_total` counters and gauges from
  `src/commands/daemon.rs`. `RuntimeSnapshot` carries optional
  `BuildRuntimeSnapshot`, `RuntimeWorkersSnapshot.build`, and campaign/build
  status fields. Usage records per campaign/step/builder/lease/attempt cover
  bytes in/out, outputs size/count, wall time, attempts and cache hits.

### 4. Configuration and NixOS module

- `NodeConfig` is strict `deny_unknown_fields`. `[build]` (`BuildConfig`,
  `nod-domain/src/build/config.rs`) is the generic distributed builder/
  coordinator section:
  - `adapters` (open adapter ids such as `nix`; duplicate/oversized rejected;
    empty disables distributed build and preserves the existing path; unknown
    runtime adapters fail closed at plan/apply/daemon runtime),
  - `slots` (1..=1024, default 1), `lease_ttl_secs` (1..=604800, default 60),
    `lease_renew_interval_secs` (default 20, >0 and < TTL), `max_parallel`
    (1..=1024, default 4), `max_retries` (0..=64, default 2),
    `step_timeout_secs` (1..=604800, default 1800), `min_free_bytes`
    (default 256 MiB, <=2^60), `campaign_retention_secs` (1..=31536000,
    default 604800), `pull_mode` (default false), `default_verification`
    (`trusted-builder`|`content-addressed`|`rebuild-verify`, default
    `trusted-builder`), `batching {enabled=false,max_steps_per_batch=16,
    max_total_slots=8}` (bounds 1..=1024), `coordinator_quotas` (<=1024
    explicit keys -> 1..=1024 slots), `platforms` (<=16 unique open labels;
    remote candidates must declare platforms explicitly), `features` (<=64
    unique open labels) and `adapter_settings` (bounded open metadata, max 64
    entries, secret-like keys rejected, Nix `rebuild_verify_names` opt-in).
  - Build lease timing lives under `[build]`, distinct from top-level
    `[lease]` desired-state authority lease config. Strict cross-field
    validation fails closed with typed config errors. Role-aware validation
    requires a builder (`build.execute` capability or `pull_mode`) to have
    `build.execute`, node identity + enabled Iroh transport, a non-empty
    adapter list, `store.serve` capability and `[store.serve].enabled = true`;
    coordinator-only nodes need no builder capability. Artifacts are not
    required for closure transfer; remote graph transport requires
    `[artifacts]` and fails typed `artifact.unavailable` otherwise.
  - `[gitops.build]` extends with `distributed = off|auto|required` (default
    `off`; `auto` falls back deterministically to the existing single-builder
    closure build before build when the graph is not distributable or
    policy/eligible candidates are absent; `required` fails typed) and
    `verification = trusted-builder|content-addressed|rebuild-verify`
    (default `trusted-builder`; TOML values kebab-case). A non-default
    verification with `distributed = "off"` is rejected as a no-op;
    `auto`/`required` require non-empty `[build].adapters` and a runtime
    adapter registry. `auto` fallback is limited to trusted-builder
    verification; stronger verification never silently downgrades.
    `[gitops.pull]`, rollout and existing placement fields stay unchanged;
    `off` preserves the GitOps 2.0 plan/hash/behavior exactly.
  - NixOS module (`modules/nixos/default.nix`) mirrors `nod.node.build`
    (camelCase: `adapters`, `slots`, `leaseTtlSecs`, `leaseRenewIntervalSecs`,
    `maxParallel`, `maxRetries`, `stepTimeoutSecs`, `minFreeBytes`,
    `campaignRetentionSecs`, `pullMode`, `defaultVerification`, `batching`,
    `coordinatorQuotas`, `platforms` default `[hostPlatform.system]`,
    `features`, `adapterSettings`) and `node.gitops.build.distributed`/
    `verification`. `nodeCapabilitiesEnabled` appends `build.execute`,
    `store.serve` and `store.pull` when `node.build` is set; assertions
    require non-empty adapters, store serving (not artifacts) and identity/Iroh
    for builders, `store.pull`/target pulls and `build.execute` nodes;
    distributed modes require `node.build`, and non-default verification
    requires `distributed`.
    `nod.node.build` is distinct from the flake per-host `options.nod.build`
    (`buildHost`/substituters/etc.). `nod.daemon` remains the single runtime
    service/process; module-eval fixtures cover builder node, distributed
    GitOps controller, non-participating runtime node and invalid
    combinations. Old daemons reading a new `node.toml` with `[build]` fail
    closed via `deny_unknown_fields`: deploy the daemon/build config in a
    compatible order.
- **CLI state/config binding fixed.** `nod build --node-config/--status/
  --plan/--cancel/--distributed` binds the configured node-config
  `state.root` through `governance.with_state_dir` and
  `production_with_node_config` (and store-path runtime/optional artifact
  runtime where execution needs it), rather than relying on the ambient default
  state directory. Store/artifact CLI commands accept `--node-config` with the
  same state binding; the D0 gap is closed for build/plan/status/cancel paths.

### 5. Verification policy, store-closure transfer and GC roots

- Verification modes are recorded in ADR-080/082 and
  `build-rebuild-verification.spec.md`. Core store-path trust checks (pinned
  source, signed closure pages/manifests, Nix signature/revocation/CA policy,
  closure digest/NAR hashes) cover `TrustedBuilder` and `ContentAddressed`
  (`[store.trust].trusted_nodes` for builder ids); `RebuildVerify` verifies
  the remote closure digest/NAR stream without import and compares canonical
  content/NAR digests on an independent eligible second builder, never a
  silent downgrade or timestamped manifest hash. Policy can strengthen modes;
  unsupported combinations fail typed.
- Store-closure lifecycle is implemented: explicit GC-root lease/release
  port (`GcRootLeasePort`/`GcRootLease`, per-campaign lease records),
  per-output `BuildOutputEvidence.reference = BuildContentRef::StoreClosure`
  packaging (Nix) or `Artifact` (opaque adapters), content-addressed local
  graph/blob store, and `RemoteBuildArtifactTransfer` composing core store
  distribution with the generic artifact service for graph documents and
  opaque content. GC roots are acquired for materialized campaign inputs/
  outputs and released on completion, failure and cancellation.
  `BuildStepResultAck.retain_outputs` preserves retained builder results,
  GC-root leases and serving references until the final acknowledgement (a
  duplicate retained first result continues to request retention); accepted
  outputs stay published until `[store.cleanup].published_root_ttl_secs` while
  rejected/unservable results release their serving references. Cached output
  reuse verifies signed `BuildOutputEvidence` against plan trust and local
  identity, rebuilding legacy unsigned cached records.
- **Best-effort GC-root cleanup limit.** `cleanup_gc_roots` clears the
  campaign's recorded root leases and logs release failures; if release fails
  (for example the builder/store is unavailable), root links may remain and
  require manual cleanup. The campaign still reaches its terminal phase.
- Deadlines/timeouts/cancellation use the existing safe-cancellation critical
  sections (`Build`, `Import`, `ArtifactVerify`) and idempotency journal;
  campaign/build failure remains pre-activation and never triggers rollout
  rollback (ADR-071/077/078). Final closures are served through existing
  `store.serve`/`store.pull` and target trust checks.

### 6. Catalog, CLI and GitOps surface

- `nod build` adds `--distributed`, `--plan`, `--status`, `--cancel`,
  `--campaign <ID>`, `--node-config <PATH>`, `--verification <MODE>`,
  `--adapter <ID>`, `--pool <SELECTOR>` (repeatable), `--approval-id <ID>`
  and `--reason <TEXT>` alongside existing target selection/global flags.
  `--plan` previews a deterministic plan without building/activating (read-
  only `build_plan`); `--status` reads persisted campaign status (`build_status`);
  `--cancel` requires `--campaign`, enforces destructive policy/approval
  bound to the campaign plan hash, broadcasts signed cancels and releases GC
  roots (`build_cancel`); `--distributed` runs the coordinator campaign under
  CLI-only `cli_build` policy. `build_builders`, `build_queue` and
  `build_leases` are catalog/MCP read-only inspection operations. No duplicate
  or contradictory operations exist.
- GitOps `distributed`/`verification` integration embeds per-target
  `GitOpsDistributedBuild` in `GitOpsPlan` (covered by the GitOps plan hash/
  approval binding), verifies recomputed policy/plan/fallback decisions
  before any build/transfer/activation, runs daemon-shared coordinator
  campaigns, and feeds verified outputs into existing G2/G3 distribution and
  rollout provenance (`gitops-distributed-build.spec.md`).
- D4 verification and baseline evidence:
  `crates/nod-infrastructure/tests/build_hardening.rs` (state corruption,
  crash/resume, save failure rollback, duplicate/lost results, cancel/epoch
  races, policy reload denial, input/output corruption, disk/quota/GC-root/
  transport failures, wrong-peer/wrong-target admission),
  `crates/nod-domain/tests/build_hardening_properties.rs`,
  `crates/nod-protocol/tests/build_protocol_hardening.rs`,
  `crates/nod-infrastructure/tests/build_adapter_agnosticism.rs`,
  `crates/nod-infrastructure/tests/build_benchmark.rs` and
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md),
  plus VM checks `vm-gitops-distributed` and `vm-gitops-federation`.

## Consequences

- The build-graph protocol composes with `nod-node/1` feature negotiation,
  Ed25519 identity/permit verification, core store-path trust/transfer,
  generic artifact transfer and existing policy/approval/audit conventions
  without a second transport or listener.
- Dedicated campaign/builder lease/fencing state and message set coexist with
  desired-state authority leases and legacy `build_request`/`build_result`
  messages untouched.
- The capability/catalog/event/metrics/config surfaces have explicit tested
  policy mappings, CLI/MCP/schema coverage, module fixtures and both schema
  snapshot suites.
- The Nix adapter and distributed CLI use explicit state/config binding,
  per-output store-closure evidence packaging and GC-root lease release; D4
  hardening tests cover the observed failure/crash windows and benchmark
  numbers document orchestration overhead.
- Known limits: GC-root release is best-effort; campaign retention pruning is
  enforced only when a new campaign is created in `start_campaign` (terminal
  states `completed`/`failed`/`cancelled` whose `updated_at.or(started_at)` is
  strictly older than `campaign_retention_secs` are deleted under per-campaign
  locks where configured; active phases, recent/at-boundary terminal
  campaigns, missing/future timestamps, the campaign id being created and
  busy-locked campaigns are retained fail-closed; already-deleted documents
  are ignored; cleanup errors are logged via `warn` without blocking creation;
  no pruning runs on resume/load, status reads or every tick, and there is no
  periodic background pruner); external/global consensus and Nix remote-store
  protocol are deliberately absent.

## Rejected alternatives

- **Reuse `Message::BuildResult`/`build_result` for the new step result** —
  wire tag already exists in `nod-node/1` and schema snapshots; duplicate
  enum tags cannot be added without breaking existing protocol contracts.
- **Reuse `AuthorityState`/`DesiredStateLease` as the campaign lease store** —
  it models one desired-state lease, not many concurrent per-step leases,
  fencing tokens or per-step result histories.
- **Rely on the `policy_capability_for_node` fallback for `build.execute`** —
  unknown capabilities map to `fleet_status` without explicit mappings, which
  would authorize build execution under the wrong policy capability.
- **Put build lease settings under `[lease]`** — top-level `[lease]` is
  already the desired-state authority lease configuration.
- **Rely on cache-only usage events as the build usage model** — cache usage
  is namespace/cache-engine specific and not a generic campaign/step/builder
  counter model; a generic build usage extension is implemented.
- **Let node config/CLI infer state and trust from ambient defaults** —
  fail-closed configuration and explicit node-config binding are required;
  the D0 CLI gap is fixed for build/plan/status/cancel and store/artifact commands.

## Implementation status

D0 established the spike and ADR decisions (ADR-080, ADR-081, this ADR's
primitives and the D0 spike notes). D1 implements domain graph/plan/hash/state/
lease/scheduler primitives, the strict `[build]` config section, plan
assembly/fallback without network, the Nix adapter planner/local executor/
verifier with per-output store closure publication/evidence and explicit
GC-root lease/release, and atomic campaign state. D2 originally implemented the signed canonical protocol (`build-graph-v1`,
now replaced by `build-graph-v2` per ADR-084), builder worker admission/private state, coordinator
campaign state/locks/scheduling/verification/store-closure/GC-root lifecycle,
explicit build policy mappings, `build_*` catalog/CLI/MCP operations, CLI
node-config state binding, role-aware `[build]` validation and build
events/metrics/usage (`distributed-build-core.spec.md`); ADR-084 updates the
wire/state schema to version 2 and moves Nix closure transfer to `store-path-v1`. D3 adds GitOps plan/
hash/approval integration and daemon campaigns, independent-builder
`RebuildVerify`, federated shared grants/fairness, `nod.node.build`/module
fixtures and the `vm-gitops-distributed`/`vm-gitops-federation` checks
(`gitops-distributed-build.spec.md`, `build-rebuild-verification.spec.md`,
`build-federation-and-shared-builders.spec.md`). D4 adds hardening/failure-
injection/crash-consistency/property/fuzz tests, the second non-Nix adapter
and vendor-isolation guard, release benchmarks, GC-root/worker/protocol
hardening fixes and the full documentation pass (README, agent guide,
configuration reference, verification matrix, architecture/roadmap,
CHANGELOG, benchmark and ADR/specs 080–083). Package `nix build .#default`
now skips the duplicate release test compile (`doCheck = false`) while the
full suite runs through `cargo test --no-fail-fast --offline`; `nix flake
check` covers 15 checks including both distributed VM checks and
`vm-store-path`.
