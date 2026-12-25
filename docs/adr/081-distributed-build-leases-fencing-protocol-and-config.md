# ADR-081: Distributed Build Leases, Fencing, Protocol Feature and Configuration

- **Status:** Accepted
- **Date:** 2026-12-25
- **Deciders:** maintainers
- **Refines:** ADR-050 (fleet ownership and deployment locks), ADR-063 (capability model and open taxonomies), ADR-064 (node protocol and Ed25519 identity), ADR-068 (remote trust, policy, approvals and authority), ADR-075 (unified runtime and optional workers), ADR-076 (deterministic plan and hash), ADR-077 (builder pool and distribution), ADR-078 (rollout state, authority and federation), ADR-079 (signed pull permits)
- **Related:** ADR-053 (observability, streaming and metrics), ADR-060 (daemon-mediated approvals and state layout), ADR-066 (artifacts), ADR-071 (evaluate once, realize once), ADR-080 (graph protocol and adapter SPI), [distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md)

## Context

Distributed build needs one campaign authority per campaign, many concurrent
per-step assignments across builders, replay/stale-work rejection, a new
optional protocol feature and messages, a new builder capability/config
surface, and catalog/policy/audit/events/metrics/usage integration. D0
validated this proposed design against the existing nod primitives and found
several concrete constraints that must be recorded before D1/D2 product code:

- the node protocol already defines `build_request`/`build_result` messages;
- the existing authority lease is a single desired-state lease, not a
  multi-step campaign lease;
- the existing node capability policy mapping falls back to `fleet_status`
  for unknown capability ids;
- the existing CLI artifact commands do not consistently bind `--node-config`
  state/config paths;
- the artifact port has no GC-root release operation and artifact manifests
  carry a timestamp;
- generic usage/metering exists only for the cache engine, and events/metrics
  are closed/additive structures with hardcoded catalog/MCP counts.

## Decision

### 1. Campaign authority, per-step leases and fencing

- **One authority per campaign, no consensus.** A campaign has one
  coordinator authority identity and a persisted monotonic `authority_epoch`
  and `sequence` in campaign state; takeover/new authority increments the
  epoch. Builders reject stale epochs/sequences and old fencing tokens.
- **Per-step signed leases.** `BuildLease` is a signed, time-bounded offer
  for one step (or a bounded batch of steps) containing campaign id,
  `plan_hash`, graph/step refs and input digests/refs, requirements,
  verification mode, coordinator/builder ids, authority identity, epoch,
  sequence, a per-campaign/per-step monotonic fencing token, nonce,
  issued/expiry timestamps, policy constraints and an Ed25519 signature.
  `BuildLeaseAck` confirms queueing/acceptance only, never completion.
  `BuildClaim` is the authenticated builder pull-mode request; responses are
  signed leases or typed refusal.
- **Fencing and idempotency.** A result is accepted only from the currently
  active lease/fencing token. Duplicate/late/stale results are rejected or
  recorded idempotently without overwriting newer outputs; lease expiry uses
  bounded clock-skew tolerance (consistent with `MAX_CLOCK_SKEW_SECS = 60`
  in `nod-domain/src/trust.rs`). Cancellation/epoch change invalidates
  outstanding leases via cancel/expiry/fencing; builders stop best-effort.
- **Builder admission is authoritative.** Builders persist accepted lease
  and execution state write-ahead before ack/build; global slots, disk
  preflight/storage guards and per-coordinator quotas are enforced locally.
  Multiple federated coordinators share a builder only through explicit
  config/policy grants and quotas; there is no cross-coordinator double
  booking or consensus/CRDT claim.
- **State layout.** Coordinator campaign documents live under shared state
  (`<state>/shared/build-campaigns/<campaign-id>.json`, atomic shared write,
  mode `0660`, schema-versioned, per-campaign lock/retention); builder lease/
  fencing/result replay state lives in private state
  (`<state>/private/build/leases.json` or equivalent, atomic owner-only
  `0600`, bounded result/lease history). These follow the existing
  `state/shared` atomic helpers and `PrivatePullPermitStore` pattern
  (`nod-infrastructure/src/state/shared.rs`, `state/pull_permit.rs`).
- **Existing authority primitive is not reused as a multi-lease store.**
  `AuthorityState`/`DesiredStateLease` in `nod-domain/src/authority.rs`
  models one active desired-state lease with epoch/sequence checks, renew
  (never shorten expiry), revoke and stale-epoch rejection. Its invariants
  are reused, but build campaigns need many concurrent per-step leases,
  fencing tokens and replay history, so D2 adds typed build lease/campaign
  state rather than overloading desired-state lease semantics.

### 2. Protocol feature `build-graph-v1` and message constraints

- Advertise optional node-protocol feature `build-graph-v1` alongside
  `cache-peer-v1` and `gitops-permit-v1`; `capabilities-v1` remains the only
  required feature so `nod-node/1` compatibility is preserved. The Nix
  protocol server/client must require feature negotiation before sending or
  accepting build messages and reject unnegotiated peers with typed
  `capability.version_mismatch` and no silent downgrade (same pattern as
  `require_gitops_permit_feature` and the `GitOpsPermit` dispatch in
  `nod-infrastructure/src/node_protocol.rs:59-63,82-93,716-792`).
- **Message naming conflict found in D0.** `Message::BuildRequest` and
  `Message::BuildResult` already exist with wire tags `build_request` and
  `build_result` and schema snapshots
  (`nod-protocol/src/messages.rs:1452,1487`; `docs/reference/schemas/protocol/
  build_request.schema.json`, `build_result.schema.json`). The proposed new
  build message set therefore cannot reuse `BuildResult`/`build_result`.
  D0 proposes distinct build-graph variants: `BuildLease`,
  `BuildLeaseAck`, `BuildClaim`, `BuildProgress`, `BuildCancel`,
  `BuildStepResult` and `BuildStepResultAck` (serde tags
  `build_lease`, `build_lease_ack`, `build_claim`, `build_progress`,
  `build_cancel`, `build_step_result`, `build_step_result_ack`). Existing
  `LeaseRenew`/`LeaseRevoke`/`LeaseAck` (`messages.rs:1731-1897`) remain the
  desired-state authority lease messages and are not reused for per-step build
  leases; build lease renewal is carried by `BuildProgress`. This naming
  refinement is approved and folded into the binding design brief for D2.
- Messages use canonical JSON strict fields/limits (`nod-protocol/src/codec.rs`,
  8 MiB frame maximum, depth/string/collection bounds), Ed25519 signature over
  canonical fields excluding `signature`, tenant/trust-domain and
  authenticated-peer binding, nonce/expiry/clock-skew validation, bounded
  collections and pagination/chunking. Large graphs, evidence, logs and
  content-addressed outputs are referenced by digest through the artifact
  plane rather than embedded inline. Every new message has validation and
  JSON Schema snapshots under `docs/reference/schemas/protocol/`.
- Verification on receipt follows the `accept_gitops_permit` pipeline
  (`nod-application/src/remote_security.rs:524-606`): configured build
  runtime/adapter, structural validation, signature/expiry/skew, tenant/
  trust-domain binding, authorized signer (authority/grant/trust anchor),
  authenticated peer binding, duplicate id/stale epoch/sequence/fencing/nonce
  replay checks, persisted private state write-ahead before ack/execution,
  and audit/event emission. Rejected leases/results never mutate state.
  Results carry signed provenance/output artifact refs/status/usage and are
  verified under the campaign's verification mode before being accepted;
  secrets never appear in messages, leases, results, plans, events, audit or
  logs.

### 3. Capability, catalog, policy, audit and observability extensions

- Add builtin `build.execute` (open capability identifier, namespaced
  descriptor in `nod-domain/src/capability.rs`, advertised via
  `NodeDescriptor` with effective preconditions such as Nix availability),
  plus open adapter/feature/platform metadata in descriptors; no closed
  enums for build systems/features/platforms. Builder config validation
  requires `build.execute`, `[artifacts].enabled` and `store.serve` where
  output serving is used.
- **Policy mapping must be explicit.** `policy_capability_for_node`
  (`nod-application/src/governance.rs:187-205`) currently maps unknown
  capabilities to `fleet_status` (the `_ => FleetStatus` fallback). Adding
  `build.execute` without an explicit mapping would authorize it through the
  wrong policy capability; D2 must add explicit build capability mappings
  (lease/claim/execute/verify/result/cancel/status as defined in the
  catalog) and policy coverage tests. Policy actors are open patterns; remote
  node principals require explicit grants, approvals bind `plan_hash`
  (`ApprovalAssertion`, `trust.rs:622+`; `LocalCapabilityHandler` checks
  capability/plan hash/approval in `execution.rs`), and `plan_required`
  refuses missing plan hashes. Existing policy rules support capability
  globs/actors/host scopes/windows/`max_hosts` but no quota/rate fields
  (`domain/governance.rs:223-325`); builder slots/quotas are enforced by
  builder config/state and explicit grants, not inferred from policy.
- Catalog remains the single source of truth in
  `nod-application/src/catalog.rs`: register plan/status/builders/leases/
  queue/cancel operations and typed DTOs centrally, expose CLI/MCP via the
  existing catalog-driven adapters, with policy coverage and schema
  snapshots for both suites. D0 notes hardcoded surface tests that must move
  with new operations: catalog MCP count 51 (`catalog.rs:1706-1718`), MCP
  tool/read-only counts (`src/commands/mcp.rs:470,488`), CLI policy coverage,
  and `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots` for both suites.
- Audit `AuditOperation` is an open validated operation id
  (`domain/audit.rs:28-120`; existing constructors include store/pull/
  authority); add a build constructor/usage and record plan/approval binding,
  lease issuance/expiry, verification and final results through the existing
  signed audit chain/forwarding without secrets. `Event` is a closed enum
  (`domain/event.rs:99`, `as_str` lines 604-641) and `RuntimeMetrics`
  /`RuntimeWorkersSnapshot` are additive serde structures
  (`domain/control.rs:275-339,343-353`); adding build lifecycle events,
  counters/gauges, worker snapshot and Prometheus rendering
  (`src/commands/daemon.rs:858+`) is required product work and updates
  daemon/control schemas. Exact cache usage events/sink
  (`domain/cache/model.rs:1535-1670`, `ports/cache.rs:109+`) are
  cache-namespace-specific; build usage needs a generic typed build-usage
  counter/event port/extension for per-campaign/step/builder bytes, wall time,
  attempts and cache hits; no secrets in usage/events.

### 4. Configuration and NixOS module validation

- `NodeConfig` is strict `deny_unknown_fields` (`node_config.rs:35-83`) and
  has no `[build]` section today. D1 adds a generic strict `BuildConfig`
  section `[build]` with:
  - `adapters` enabled (open adapter ids, e.g. `["nix"]`; validated
    non-empty when a builder/coordinator uses build, unknown ids fail closed),
  - builder `slots` (default 1, bounded positive), lease TTL/renewal/retry/
    timeout defaults, disk/min-free guard, optional campaign retention/pruning,
    optional pull/claim mode, adapter-local validated settings,
  - scheduler defaults (`max_parallel`, default verification mode, retry
    budget/batching policy) overridable where defined.
  Build lease timing fields must live under `[build]` (for example
  `lease_ttl_secs`/`lease_renew_interval_secs` or `[build.lease]`), not the
  existing top-level `[lease]` section, which is the desired-state authority
  lease config (`LeaseConfig`, `node_config.rs:1642-1680`). Strict
  cross-field validation fails closed with typed config errors; builder
  config requires `build.execute` in `capabilities.enabled`,
  `[artifacts].enabled`, and `store.serve` where output serving is used.
  Local policy grants for coordinator actors are enforced fail-closed by the
  runtime/policy layer (a node config cannot assert arbitrary policy file
  content); policy denials/reloads deny new leases and revoke per policy.
- `GitOpsBuildConfig` (`node_config.rs:1417-1505`) currently has `pool`,
  `allow_self_build`, `allow_local_fallback`, `max_parallel`; D1/D3 extends
  it with:
  - `distributed = off|auto|required` (default `off`; `auto` falls back
    deterministically to the existing single-builder closure build before any
    build starts when the graph is not distributable or policy/eligible
    candidates are absent; `required` fails typed, never silently falls
    back),
  - `verification = trusted-builder|content-addressed|rebuild-verify`
    (default `trusted-builder`; TOML values kebab-case, Rust enum mapping
    must match; strict validation rejects contradictory
    `auto`/`required`/verification config without adapter/policy support).
  Existing `[gitops.pull]`, rollout and placement fields stay unchanged;
  `off` preserves GitOps 2.0 build behavior.
- NixOS module (`modules/nixos/default.nix`) must mirror the new fields:
  `nod.node.gitops.build.distributed`/`verification` alongside the existing
  submodule at lines 2664-2703 and rendered mapping at lines 377-382, and a
  new `nod.node.build` runtime builder config mapped to top-level `[build]`
  in generated `node.toml`. The existing `options.nod.build` at line 491 is
  the flake per-host build option (buildHost/substituters/etc.), distinct
  from `nod.node.build`; naming must stay unambiguous. `nodeCapabilitiesEnabled`
  (lines 57-60) currently appends only `desired.gitops`; extend it to append
  `build.execute` when builder config is rendered and assert required
  artifacts/store capabilities and state/trust layout. Module-eval fixtures
  (`flake.nix` moduleCheck) need new/updated cases for builder node,
  distributed GitOps controller, non-participating runtime node and invalid
  combinations (D3); existing exact assertions on rendered capability arrays
  and node.toml will be updated with the module change. `nod.daemon` remains
  the single runtime service/process; no new service unit or binary. Old
  daemons reading a new node.toml with `[build]` fail closed via
  `deny_unknown_fields`: deploy daemon/config in a compatible order
  (documented rollout note).
- **CLI wiring finding.** In D0, `nod store serve`/`pull` with an explicit
  `--node-config` state.root under `/tmp` failed as an unprivileged user with
  `cannot prepare state layout /var/lib/nod`; `governance.production` builds
  the application context from the default state dir (`NOD_STATE_DIR`) and
  does not pass `--node-config` (`src/commands/artifacts.rs:81-93`,
  `nod-engine/src/wiring.rs:297-333`), while `start_runtime` correctly uses
  the node config (`src/commands/artifacts.rs:50-77`). Setting
  `NOD_STATE_DIR` worked. D2/D3 product work that adds distributed build
  CLI/runtime paths (`nod build`, plan/status/cancel) must bind the node
  config consistently for state/artifact/trust/identity rather than relying
  on ambient default state; this is a validation gap, not changed in D0.

### 5. Verification policy and artifact-plane validation

- Trust/verification modes are recorded in ADR-080. Existing artifact trust
  checks (`ArtifactTrustPolicy`: trusted serving nodes, signed manifests,
  Nix signatures for non-content-addressed paths, content-address exemption)
  cover `TrustedBuilder` and `ContentAddressed`; `RebuildVerify` is a
  coordinator workflow comparing canonical NAR/content digests and is not a
  silent downgrade. Policy can strengthen modes; unsupported combinations
  fail typed (`build.verification_unsupported`, `build.builder_untrusted`,
  `build.output_corrupt`/`build.verification_failed`).
- Artifact-plane gaps to close in D1/D2:
  - `NixStorePort` (`nod-domain/src/ports/artifact.rs:130-180`) exposes
    export/import/`has_store_path`/closure verification/available bytes but
    no GC-root release; import always registers a GC root
    (`nod-infrastructure/src/artifacts/nix.rs:648-665`). Campaign GC-root
    leases and release on success/failure/cancel need a new port/adapter
    operation (or explicit root lifecycle management), otherwise roots leak.
  - `ArtifactManifest` has a single root `nix_store_path`/`nix` closure and a
    `created_at` timestamp (`domain/artifact.rs:446-476`). Multi-output steps
    need per-output artifact references or an explicit multi-root extension;
    artifact manifests for the same content have a different `manifest_hash`
    on each export because `created_at` changes. Plans/results must use
    canonical content/output/NAR digests for output identity and
    verification, not timestamped manifest hashes; idempotency keys are
    separate. This packaging choice is approved: one artifact per output/
    closure with evidence listing all output refs and an explicit GC-root
    lease/release API implemented in D1.
- Deadlines/timeouts/cancellation use the existing safe-cancellation critical
  sections (`Build`, `Import`, `ArtifactVerify`) and idempotency journal;
  campaign/build failure remains pre-activation and never triggers rollout
  rollback (ADR-071/077/078).

## Consequences

- The build-graph protocol composes with `nod-node/1` feature negotiation,
  Ed25519 identity/permit verification, artifact trust/transfer and existing
  policy/approval/audit conventions without introducing a second transport or
  listener.
- D2 can add a dedicated build campaign/lease state model and message set
  while leaving desired-state authority leases and legacy `build_request`/
  `build_result` messages untouched.
- New capability/catalog/event/metrics/config surfaces require explicit,
  tested updates to policy mapping, MCP/CLI counts, module fixtures and both
  schema snapshot suites; nothing is silently inferred from the existing
  `fleet_status`/`exec.build` paths.
- The Nix adapter and distributed CLI must fix the observed state/config
  binding and add GC-root lease release/multi-output handling before campaign
  scale use; D0 documents these as required product work and keeps the repo
  docs-only.

## Rejected alternatives

- **Reuse `Message::BuildResult`/`build_result` for the new step result** —
  wire tag already exists in `nod-node/1` and schema snapshots; duplicate
  enum tags cannot be added without breaking existing protocol contracts.
- **Reuse `AuthorityState`/`DesiredStateLease` as the campaign lease store** —
  it models one desired-state lease, not many concurrent per-step leases,
  fencing tokens or per-step result histories.
- **Rely on the `policy_capability_for_node` fallback for `build.execute`** —
  unknown capabilities map to `fleet_status` today, which would authorize
  build execution under the wrong policy capability.
- **Put build lease settings under `[lease]`** — top-level `[lease]` is
  already the desired-state authority lease configuration.
- **Rely on cache-only usage events as the build usage model** — cache usage
  is namespace/cache-engine specific and not a generic campaign/step/builder
  counter model; a generic build usage extension is needed.
- **Let node config/CLI infer state and trust from ambient defaults** —
  fail-closed configuration and explicit node-config binding are required;
  the D0 spike reproduction exposed the current CLI gap.

## Implementation

D0 adds only this ADR, ADR-080 and
[distributed-build-d0-spike.md](../performance/distributed-build-d0-spike.md);
no Rust/Nix/module/schema code changes are included. D1 implements the
domain graph/plan/hash/state/lease/scheduler primitives, the strict `[build]`
config section, application plan assembly/fallback without network, the Nix
adapter planner/local executor/verifier hooks with per-output artifacts and
the explicit GC-root lease/release API, and the atomic campaign state
repository. D2 implements the `build-graph-v1` feature/messages, signed canonical
schemas, builder worker admission/private state, coordinator campaign
state/locks/scheduling/verification/artifact-GC-root lifecycle, explicit build
policy mappings and `build.*` catalog/CLI/MCP operations, CLI node-config
state binding, role-aware `[build]` validation and build metrics/events
(`docs/spec/distributed-build-core.spec.md`). D3 adds GitOps plan/hash
approval integration and daemon campaigns, independent-builder
`RebuildVerify`, federated shared grants/fairness, `nod.node.build`/module
fixtures and the multi-node VM check
(`gitops-distributed-build.spec.md`,
`build-rebuild-verification.spec.md`,
`build-federation-and-shared-builders.spec.md`).
