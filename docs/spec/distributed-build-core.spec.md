# Distributed Build Core

Status: implemented (D1–D2, extended D3–D4; schema 2/store closures per
ADR-084). Related: ADR-080, ADR-081, ADR-082, ADR-083, ADR-084, ADR-053,
ADR-064, ADR-077, ADR-078,
[build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md),
[gitops-distributed-build.spec.md](gitops-distributed-build.spec.md),
[build-rebuild-verification.spec.md](build-rebuild-verification.spec.md),
[build-federation-and-shared-builders.spec.md](build-federation-and-shared-builders.spec.md).

## Graph, plan and fallback core

Pure domain types in `crates/nod-domain/src/build/` and
`ports/build.rs` model open adapter descriptors, pinned source identity,
content-addressed `BuildGraph`/`BuildStep`/`ActionEnvelope`, canonical graph
digest and plan hash, typed `build.*` failures, signed `BuildLease`/result
messages, campaign/builder state and pure scheduler primitives (deterministic
topological order, ready/blocked steps, requirement grouping/batching,
cached-output decisions, candidate selection/retries, lease expiry, stable
seeds). No Nix types, paths, commands or payload semantics live in the core.

`DistributedBuildPlanner` assembles and validates a `BuildPlan` from a
`BuildRequest` and adapter descriptor. Preview (`nod plan`, `nod sync
--plan/--dry-run`, `nod build --plan`, `build_plan`) performs
evaluation/graph extraction only and never invokes an executor/verifier or
activates. The plan hash is `sha256:<hex>` over canonical deterministic fields
(source, adapter/descriptor, graph digest, targets, verification, normalized
pool/candidates, trust, authority, limits, bounded metadata) and excludes
timestamps, measured durations, live load and dynamic assignments/leases.

`DistributedBuildMode` is `off` (no distributed path), `auto` (try distributed
and deterministically fall back to the existing single-builder closure path
before any build for fallback-eligible errors under trusted-builder policy) or
`required` (typed refusal, never fallback). Core also enforces FOD/network
policy, sandboxed isolation and per-step verification requirements before any
step executes. Details of adapter responsibilities are in
[build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md).

## Protocol `build-graph-v2`

`nod-node/1` advertises optional feature `build-graph-v2` alongside
`store-path-v1` and `gitops-permit-v2`; `capabilities-v1` remains the only
required feature. Build messages are refused with typed
`capability.version_mismatch` when the feature was not negotiated (old peers
speaking earlier build features fail typed, never fall back to artifacts);
there is no silent downgrade. Build graph/plan/lease/result/message and
campaign/builder state schema versions are 2. Wire tags are distinct from
existing `build_request` / `build_result`:

- `build_lease` (`BuildLease`), `build_lease_ack` (`BuildLeaseAck`)
- `build_claim` (`BuildClaim`)
- `build_progress` (`BuildProgress`, heartbeat + lease renewal request)
- `build_cancel` (`BuildCancel`)
- `build_step_result` (`BuildStepResult`), `build_step_result_ack`
  (`BuildStepResultAck`)

Every message is strict canonical JSON (`deny_unknown_fields`, bounded
collections/text, 8 MiB frame limit), carries tenant/trust-domain binding,
nonce, validity window and an Ed25519 signature over canonical fields excluding
`signature`. Verification enforces signature, tenant/trust binding,
authenticated peer and builder/coordinator identity binding, epoch/sequence,
bounded clock skew (`MAX_CLOCK_SKEW_SECS`), nonce replay and active lease
fencing. Graph/evidence/log payloads stay content-addressed and are referenced
by digest rather than embedded in signed frames: native Nix inputs/outputs use
`BuildContentRef::StoreClosure` (`StoreClosureRef`), while graph documents and
opaque adapter payloads use `BuildContentRef::Artifact` through generic
artifacts. Schemas are generated under
`docs/reference/schemas/protocol/`. D4 codec/fuzz/negotiation hardening lives
in `crates/nod-protocol/tests/build_protocol_hardening.rs` and
`crates/nod-infrastructure/src/node_protocol.rs` tests.

## Builder worker and private state

Builder nodes advertise open node capability `build.execute` with no
artifacts runtime precondition. Role-aware config validation requires
`build.execute`, node identity + enabled Iroh transport, at least one
`[build].adapters` id, `store.serve` capability and
`[store.serve].enabled` for builders; `[artifacts]` is not required for
closure transfer, while cross-node graph-document/opaque adapter content
still requires it and fails typed `artifact.unavailable` during remote
dispatch/graph transfer before lease when disabled (local-only dispatch
remains possible). Coordinator-only nodes need no builder capability. The NixOS module
appends `build.execute`/`store.serve`/`store.pull` when `nod.node.build` is
rendered and asserts builder identity/Iroh.

The builder worker:

- validates lease signature/binding, authenticated coordinator peer, target
  builder id, tenant/trust-domain, epoch/sequence/fencing, nonce replay and
  optional coordinator allowlist/policy;
- enforces disk preflight (`[build].min_free_bytes`), global slots
  (`[build].slots`), explicit per-coordinator quotas
  (`[build].coordinator_quotas`, fail-closed when configured) and the
  federated one-slot fairness reservation;
- persists accepted leases write-ahead in `<state>/private/build/state.json`
  (owner-only 0600, schema version 2, bounded lease/nonce/result history) and
  rolls back in-memory state if a save fails;
- executes steps through `BuildStepExecutorPort`, publishes/signs per-output
  store closures (`BuildContentRef::StoreClosure`/`StoreClosureRef` for Nix;
  generic artifact refs for opaque adapters) with evidence, and retains
  unacknowledged signed results for idempotent resend after restart; output
  publication TTL comes from `[store.cleanup].published_root_ttl_secs`,
  accepted outputs remain published until TTL, and rejected/unservable results
  release their serving references; stale epochs/sequences, fencing
  mismatches, duplicate/conflicting results and cancelled leases are rejected;
- `BuildStepResultAck.retain_outputs = true` keeps the result unacknowledged
  and preserves builder GC-root leases/serving references until a later
  terminal acknowledgement; restart recovery revalidates unacked outputs and
  replaces unservable results with signed failures;
- marks interrupted active steps failed with signed results during restart
  recovery and expires out-of-date leases;
- supports outbound pull/claim mode (`[build].pull_mode` plus configured
  coordinator claim targets) with `BuildClaim`/`BuildProgress` renewal and
  best-effort `BuildCancel` propagation, without any inbound TCP listener.

Admission/restart semantics are covered by
`crates/nod-infrastructure/tests/build_distributed_d2.rs` and the D4
`build_hardening.rs` matrices described below.

## Coordinator campaigns

Campaign documents live under
`<state>/shared/build-campaigns/<campaign-id>.json` (atomic 0660, schema
version 2, validated on load/save) guarded by a per-campaign shared lock
(`<campaign-id>.lock`, 0660 exclusive `flock`, typed conflict when held).
Campaign state carries plan hash/graph digest/source/adapter/verification,
authority id/epoch/sequence, phase (`planned`/`running`/`paused`/`completed`/
`failed`/`cancelled`), per-step state (`pending`/`ready`/`leased`/`running`/
`output_available`/`verified`/`consumed`/`done`/`skipped_cached`/`retrying`/
`blocked`/`failed`/`cancelled`), bounded lease ledger, attempt records,
outputs/evidence, verification/rebuild records, usage, failure and GC-root
leases.

The coordinator:

- selects candidates deterministically honoring adapter/platform/feature/
  isolation/network/slot support and trust policy; batches ready steps by
  requirement group within `[build.batching]` and campaign `max_parallel`;
- prefers ready candidates with free advertised capacity so independent steps
  spread deterministically; transient slot/quota rejections keep the
  candidate eligible for retry while offline/other rejections are retried on
  the next untried candidate; execution failures consume retry budget;
- issues signed leases with plan hash/graph digest, monotonic authority
  epoch/sequence and per-campaign/per-step fencing tokens; acknowledgements
  confirm queueing only;
- skips verified cached outputs (or rebuilds untrusted/missing outputs) via
  content-ref/store-closure presence and cache checks with provenance; cached
  output reuse verifies the signed `BuildOutputEvidence` (validation/
  signature/output/step/action/canonical/ref) against plan trust and local
  identity, rebuilding legacy unsigned cached records;
- accepts signed step results only from the active lease/fence and verifies
  signed provenance, expected identities/digests, reference presence, remote
  store-closure digest/NAR streaming verification without import (or generic
  artifact verification for opaque content) and the campaign verification mode
  (`TrustedBuilder`, `ContentAddressed` or `RebuildVerify` independent
  second-builder comparison); mismatches quarantine/fail the step without
  activation. Retained `RebuildVerify` first results are acknowledged with
  `retain_outputs = true`; the final acknowledgement releases retained builder
  GC-root leases while accepted outputs stay published until TTL;
- records and releases campaign GC-root leases on completion, failure and
  cancellation (release is best-effort with logged failures);
- prunes expired terminal campaign state on new campaign creation in
  `start_campaign` (not resume/load, status reads or every tick): terminal
  campaigns (`completed`/`failed`/`cancelled`) whose
  `updated_at.or(started_at)` is strictly older than
  `[build].campaign_retention_secs` are deleted under per-campaign locks where
  configured; active campaign phases, recent/at-boundary terminal campaigns,
  missing timestamps, future timestamps, the campaign id being created and
  campaigns whose lock is busy are retained fail-closed; already-deleted
  documents are ignored; the public prune call returns the deleted count and
  cleanup errors during automatic creation cleanup are logged via `warn`
  without blocking the new campaign; there is no periodic background pruner;
- resumes matching incomplete campaigns after restart under the same authority
  (verifying persisted/available outputs, re-dispatching missing steps with new
  leases/fencing, skipping completed/verified steps); changed plan/source/
  verification or corrupt/inconsistent state is refused typed;
- supports authority takeover (`takeover_campaign`) incrementing the epoch and
  invalidating active leases/stale fencing, and cancellation
  (`cancel_campaign`) broadcasting signed cancels and marking state cancelled.

The planner normalizes both the legacy `nix derivation show` map output (Lix)
and Nix 2.34 format 4 (`derivations` wrapper with relative store-path
keys/outputs). `RemoteBuildArtifactTransfer` composes core store-path
distribution (path-level closure delta publish/pull/verify, artifacts/iroh-blobs
not involved) with optional generic artifact transfer for graph documents and
opaque adapter payloads; cross-node graph dispatch/transfer with remote
builders fails typed `artifact.unavailable` before lease when `[artifacts]` is
disabled (local-only dispatch remains possible).

## Policy, events, audit, usage and metrics

Build policy hooks use open action ids (`build.plan`, `build.lease`,
`build.claim`, `build.execute`, `build.verify`, `build.result`, `build.cancel`,
`build.status`). Catalog/CLI policy covers build capabilities and operations;
approvals bind `plan_hash`; denials/required approvals are typed. Events
include `build_plan_previewed`, `build_plan_fallback`, `build_campaign_*`,
`build_lease_*`, `build_step_*`, `build_verification_failed`,
`build_policy_denied` and `build_revoked`. Signed audit records use audit
operation `build` with bounded detail and no secrets. Usage records per
campaign/step/builder/lease/attempt track bytes in/out, outputs size/count,
wall time, attempts and cache hits. Daemon metrics expose build counters/
gauges in JSON and Prometheus (`nod_build_*_total` and
`nod_build_active_leases`/`active_steps`/`queue_depth`/`active_slots`/
`total_slots`), and `RuntimeSnapshot.build` includes worker view, active
campaign/lease/step/queue/slot counts and latest campaign id/plan hash/graph
digest/verification/phase.

## CLI, catalog and MCP

Catalog operations (single source in `nod-application/src/catalog.rs`):
`build_plan`, `build_status`, `build_cancel`, `build_builders`, `build_queue`,
`build_leases` (catalog total 58 operations, 57 MCP tools, 29 read-only tools;
`build_plan` is the 17th streaming catalog operation). `nod build` adds
`--distributed`, `--plan`, `--status`, `--cancel`, `--campaign`, `--verification`,
`--node-config`, `--adapter`, `--pool`, `--approval-id` and `--reason`:

- `--plan`/`build_plan` previews a deterministic plan without building or
  activating;
- `--status`/`build_status` and `--cancel`/`build_cancel` read/cancel
  persisted campaigns (`--cancel` requires `--campaign`, enforces destructive
  policy/approval bound to the campaign plan hash, broadcasts cancels and
  releases GC roots); `--plan`/`--status`/`--cancel` map to their read-only/
  destructive catalog operations for policy/audit;
- `--distributed` runs a coordinator campaign under CLI-only `cli_build`
  policy; mode is `required` and `--campaign` defaults to a derived campaign
  id; verification defaults to `[build].default_verification`;
- `build_builders`, `build_queue` and `build_leases` are read-only
  catalog/MCP inspection operations (no duplicate CLI leaf);
- artifact/store CLI commands bind explicit `--node-config` `state.root`
  rather than the ambient default; distributed CLI paths bind
  state/store/artifacts the same way.

## D4 hardening, agnosticism, benchmarks and coverage

- Failure injection, crash consistency and state corruption:
  `crates/nod-infrastructure/tests/build_hardening.rs` covers corrupt/
  truncated/wrong-schema/unknown-field campaign and builder state, coordinator
  crash/restart resume, builder restart recovery, write-ahead save-failure
  rollback, duplicate/lost results, cancel/epoch-takeover races, policy
  reload denial, input/output corruption, publish/fetch failures, verifier
  failures, disk-full/quota/GC-root/transport failures and wrong-peer/
  wrong-target lease admission rejection.
- Domain model properties: `crates/nod-domain/tests/build_hardening_properties.rs`
  covers dependency/blocking/batching invariants, candidate selection/retry/
  fairness/fallback, plan-hash/graph-digest normalization and tamper
  sensitivity, campaign crash boundaries/lease fencing, builder private-state
  replay/fencing/progress/history and rebuild comparison/quarantine.
- Protocol hardening: `crates/nod-protocol/tests/build_protocol_hardening.rs`
  covers signed build message round-trip/tamper/expiry/unknown fields,
  malformed/truncated/oversized/unknown frames, seeded codec fuzz and
  feature negotiation without silent downgrade.
- Second adapter and vendor isolation:
  `crates/nod-infrastructure/tests/build_adapter_agnosticism.rs`.
- Release benchmark baseline: `build_benchmark.rs` and
  [distributed-build-benchmark.md](../performance/distributed-build-benchmark.md)
  (campaign scaling, batching, cache presence, scheduler/hash primitives,
  protocol message overhead, local transfer/GC roots, real Nix
  planner/local step). Numbers are single-host loopback baselines, not WAN/
  real-build throughput; batched comparison used larger slot/max_parallel as
  documented. D4 orchestration numbers cover scheduler/hash/protocol primitives
  and local test transfer, not the real store-path transport; real path
  transport is measured in
  [store-path-benchmark.md](../performance/store-path-benchmark.md).
- Multi-node VM checks: `vm-store-path`, `vm-gitops-distributed` and
  `vm-gitops-federation` (see
  [store-path-distribution.spec.md](store-path-distribution.spec.md),
  [gitops-distributed-build.spec.md](gitops-distributed-build.spec.md) and
  [build-federation-and-shared-builders.spec.md](build-federation-and-shared-builders.spec.md));
  cross-node graph-document transfer uses `[artifacts]` with a tiny blob cap
  while closures use `store-path-v1`.
- Campaign retention pruning: `campaign_retention_prunes_only_expired_terminal_states`,
  `campaign_retention_skips_locked_campaigns` and
  `campaign_retention_runs_automatically_on_new_campaign_creation_only` in
  `crates/nod-infrastructure/tests/build_distributed_d2.rs` cover terminal
  age/boundary/active/missing/future/locked retention, idempotent re-run,
  automatic new-campaign-only pruning, exclusion of resume/load and the
  current campaign id, and cleanup failure logged without blocking creation.
- Recorded gate evidence, including the final post-documentation full gate on
  `bc721a0` (1640 workspace tests passed / 0 failed / 14 ignored, schema
  snapshots 2 passed, `nix build` output
  `/nix/store/ainy71sj7nqq3cdkflbgws0jchi26nsy-nod-5.0.3`, all 15
  `nix flake check` checks passed), is in
  [verification-matrix.md](../verification-matrix.md); acceptance gate
  commands and the `doCheck = false` package nuance are recorded there. The
  final evidence commit after that gate is docs-only.
