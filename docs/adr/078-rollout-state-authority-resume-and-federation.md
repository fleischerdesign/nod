# ADR-078: Persistent Rollout State, Authority Epoch, Resume and Federated Scopes

- **Status:** Accepted
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-025 (DAG dependency rollouts), ADR-028 (GitOps reconciler semantics), ADR-048 (daemon runtime), ADR-050 (fleet ownership and deployment locks), ADR-052 (enforceable daemon ownership), ADR-060 (private/shared state layout), ADR-068 (authority epochs and leases), ADR-076 (plan hash)
- **Related:** ADR-075 (optional workers), ADR-077 (build/distribution), ADR-079 (pull permits), [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md), [deployment-pipeline.spec.md](../spec/deployment-pipeline.spec.md), [daemon-ownership.spec.md](../spec/daemon-ownership.spec.md)

> **Amended 2026-12-28 (ADR-085):** a successful no-change reconciliation
> where every host is settled supersedes a stale terminal `failed`/`aborted`
> rollout with a fresh completed state for the current plan (next authority
> epoch, preserved permit sequence watermarks); stale terminal state forces a
> full evaluation so the unchanged fast path cannot preserve it. Incomplete
> rollouts continue to use semantic resume and are not replaced. Active or
> unsettled cycles never overwrite rollout state. The document schema is
> unchanged.
>
> **Amended 2026-12-28 (ADR-087):** on a matching incomplete-rollout resume,
> every saved host whose fresh observation shows its current closure equals
> the target closure is reconciled to a settled state (`Unchanged` preserved,
> otherwise `Deployed`) with current/target closures, cleared detail/error and
> freshly probed health — including the `changed_hosts`-empty completion path
> where every host already matches. Resume forces fresh fleet health
> verification even before `HEALTH_REFRESH_SECS` elapses, so `last_verified_rev`
> is set immediately once every always-on and present intermittent host is
> healthy (absent intermittent hosts excused, ADR-090). Hosts still needing
> work deploy through the normal wave path.
>
> **Amended 2026-12-29 (ADR-090):** fleet-settled/`applied` and verified
> semantics are availability-aware: absent intermittent hosts are pending and
> non-blocking; unreachable/misconfigured always-on hosts block applied and
> verification, and a late returning intermittent host catches up without a
> new rollout state, plan hash or authority epoch (the completed rollout stays
> completed).

## Context

GitOps cycles kept only probe memory in `shared/state.json` and an
`in_progress` marker. A daemon restart mid-rollout had no durable record of
which hosts had been deployed, which closures were built, which wave was
active or which pull permits were pending; resuming could re-activate hosts or
mix a new plan with an old one. Rollout authority existed as a general
desired-state/lease concept but GitOps did not bind an epoch to plan
execution, and per-target permit sequences were not persisted across
restarts.

Federation allowed multiple GitOps workers only by operational convention: a
startup overlap refusal existed, but there was no documentation-level
validation that a configured worker's DAG dependencies stayed inside its
scope. A `dependsOn` target outside a federated scope was silently ignored
instead of failing plan creation.

## Decision

### 1. Shared rollout state document

Each real GitOps apply/rollout persists a strict schema-version-2 document at
`<state-dir>/shared/gitops-rollout.json` (atomic shared write, mode `0660`):

- `schema_version`, `revision`, `plan_hash`, normalized `scope`,
  `authority_epoch` (> 0), `phase`
  (`planned`|`building`|`activating`|`rolling_back`|`completed`|`failed`|
  `aborted`), `wave_index`, `build_groups`, `build_results` keyed by host
  (`state` `pending`|`succeeded`|`failed`|`skipped`, closure path, builder/
  store-closure provenance, failure), and `hosts` keyed by host (`state`
  `pending`|`building`|`prepared`|`activating`|`permit_pending`|`deployed`|
  `unchanged`|`rolled_back`|`failed`|`skipped`|`unreachable`, current/target
  closures, `current_closure_digest`, `current_store_sources`, detail, last
  health verdict, `last_permit_sequence`).
- `pending_permits` keyed by host (`host`, signed `GitOpsPermit`, optional
  `GitOpsPermitAck`), `waves`, a full persisted `plan` snapshot for semantic
  resume matching, `last_error`, `started_at` and `updated_at`.

`GitOpsRolloutState::validate()` fails closed with
`gitops.rollout_state_invalid` on schema version mismatch, missing revision/
plan hash, zero epoch, invalid plan snapshot/hash, wave index beyond persisted
waves, build-result key/target mismatch, pending permit host binding mismatch,
invalid permit fields/ack, invalid host closure digest/store sources, pending
sequence exceeding the host watermark, or duplicate/empty executed permit ids
in target state. `current_closure_digest`/`current_store_sources` record the
verified closure provenance of the live deployment (carried forward only when
the observed current closure is unchanged) and feed sync status and rollback
permit pre-population; older state without provenance remains valid with
empty values and skips the optional rollback preflight until the next
successful deployment records it. Saves normalize scope
targets and validate before atomic replacement. State is written before the
first build/activation and updated as phases/waves/build results/hosts change;
a completed rollout records `completed`; failed rollouts record `failed` with
`last_error`; previews do not write rollout state.

### 2. Authority epoch and monotonic permit sequence

`plan_authority_epoch(saved, revision, scope)` chooses the epoch for a
recomputed plan:

- no saved state: epoch 1;
- saved rollout is incomplete (`planned`/`building`/`activating`/
  `rolling_back`), same revision and equal normalized scope: keep the saved
  epoch so a semantically matching plan can resume;
- otherwise (completed/failed/aborted, different revision or scope): next
  epoch = saved epoch + 1, fencing stale permits/plans.

Per-target permit sequence numbers are monotonic across epoch and plan
changes: `GitOpsRolloutState::from_plan_after(plan, previous, now)` carries
forward each host's `last_permit_sequence` watermark (including the highest
pending permit sequence in previous state) while never reusing previous
pending permits or build results. `RolloutRecorder::next_permit_sequence`
reserves and persists the next sequence before issuing a permit.

### 3. Resume, changed plan and corrupt state

On a new rollout (`SyncReconcilerUseCase` or `deploy_apply`), if saved state is
incomplete:

- **Matching plan**: `GitOpsRolloutState::resumes_plan(recomputed)` compares
  revision, normalized scope, action, source snapshot, authority, wave options
  (strategy, batch size, concurrency, fail-fast, auto-rollback, canary hold/
  health, last_hosts), per-target closure attribute/declared/target closure/
  execution/depends_on/candidates for targets still needing work, active build
  groups/primary candidates, and distribution entries for active build targets.
  Live progress markers (current closure, drift/status, per-wave execution)
  may differ after a partial rollout. When the saved plan snapshot is absent,
  the full deterministic hash is compared. A match emits `RolloutResumed
  { revision, plan_hash, authority_epoch, phase, wave_index }`, keeps the
  saved plan/hash and epoch, skips hosts already `deployed`/`unchanged`,
  reuses persisted `succeeded` build results whose closure still matches the
  declared output, and continues remaining work/waves idempotently under the
  target deploy lock (never duplicate activation). Saved hosts observed at the
  target closure are settled with fresh health even when they no longer appear
  in `changed_hosts` (including an all-hosts-already-matching completion), so
  stale `prepared`/`failed` entries/old closures do not survive; resumed
  cycles force fresh health verification and set `last_verified_rev`
  immediately once all always-on and present intermittent hosts are healthy
  with absent intermittent hosts excused (ADR-087, ADR-090).
- **Changed plan**: emit `RolloutReset { code: "gitops.plan_changed", ... }`,
  mark the saved rollout `aborted` with `last_error` naming
  `gitops.plan_changed`, clear pending permits, and return typed
  `gitops.plan_changed` (apply does not build/activate; preview returns the
  error without mutating). Revisions are never mixed.
- **Corrupt/inconsistent state**: loading fails
  `gitops.rollout_state_invalid`; the cycle emits `RolloutReset` with that
  code, resets the store, and continues with a fresh rollout in apply paths;
  a preview returns the typed error without mutating state. `deploy_apply`
  resets the store and proceeds with a new rollout (previews do not load/mutate
  rollout state).

Resumed build results are converted back into realized closures with
provenance; completed host states are reported as completed/skipped and are
not activated again. `rollout_resumed` / `rollout_reset` events and
`rollout_resumes` / `rollout_resets` metrics expose both paths. `status`
(daemon `rollout` summary and `sync_status.rollout` + `rollout_error`) shows
revision, plan hash, phase, wave index, authority epoch, pending permits and
per-host states.

### 4. Federation and cross-scope validation

- Multiple GitOps workers are allowed only with disjoint normalized scopes.
  Startup preflight (ADR-075) refuses an undeclared/mismatched self scope
  (`ownership.scope_mismatch`) and conservative overlap
  (`ownership.overlap`) among enabled `node.gitops` declarations; runtime-only/
  builder/pull hosts never participate. Two controllers with disjoint exact or
  tag/role-disjoint scopes pass.
- `validate_depends_on_scope` runs before plan creation/build: every selected
  host's declared `dependsOn` (preferring `rollout.depends_on`, else
  `nod_config.depends_on`) must name a different host in the selected GitOps
  scope. A dependency outside the scope, on self, or unknown/invalid fails
  plan creation with typed `gitops.cross_scope_dependency` instead of
  silently ignoring ordering. The check applies to sync and fleet plan/deploy
  paths.
- A single node with `node.gitops` scope `[self]` runs the same pull-based
  worker without a coordinator; single-node behavior is unchanged and
  ownership accepts the self scope.
- No consensus/leader-election or multi-writer CRDT/raft claim is made:
  single-writer per `(repo, branch, scope)` is declaration + preflight +
  owner GitOps lock/epochs; disjoint federated scopes are the supported
  multi-controller topology.

### 5. Preserved rollout semantics

Waves (`all`/`canary`/`batch`), DAG `dependsOn` ordering, `last_hosts`,
concurrency, canary gate (`canary_hold_secs`, `require_canary_healthy`),
fail-fast, auto-rollback/health verification, revisions/signature/downgrade
checks, audit/events/metrics and approval plan binding keep their existing
semantics. Rollout state is additive persistence/resume around them.

## Consequences

- A daemon restart mid-rollout can safely continue the same plan without
  duplicating activation, rebuilding realized closures or resetting authority
  epochs/sequences; a changed plan or corrupt state is refused/reset with
  typed events instead of mixing revisions.
- Federated controllers must declare disjoint scopes and keep dependencies
  inside their own scope; misconfiguration fails before any build/activation.
- Authority epochs and per-target permit sequences are durable, fencing stale
  permits after plan changes/restarts.
- State files grow with persisted plan/build/host/permit records but are
  bounded by fleet size and bounded permit/result histories (ADR-079).

## Rejected alternatives

- **Keep rollout progress only in memory/state.json** — a restart loses host
  completion/build results and can double-activate or mix revisions.
- **Resume by revision alone** — a changed scope/rollout option/source closure
  under the same revision would execute a different plan under an old
  approval; semantic plan comparison is required.
- **Delete corrupt state silently** — hides state corruption from operators;
  emit a typed `rollout_reset` event while resetting.
- **Silently ignore cross-scope `dependsOn`** — DAG ordering would be violated
  for pull targets and operators would not know a federated dependency is
  wrong; fail plan creation.
- **Leader election/consensus for multi-controller coordination** — introduces
  a consensus service and false multi-writer guarantees; declared disjoint
  scopes with ownership preflight are sufficient and deterministic.
- **Reuse permit sequence numbers on a new rollout** — targets reject
  non-monotonic sequences; carry per-target watermarks forward.

## Implementation

`nod-domain/src/{rollout.rs,gitops.rs,daemon_ownership.rs}`,
`nod-application/src/{rollout.rs,gitops_plan.rs,use_cases/sync_reconciler.rs,
operations/fleet.rs,operations/sync.rs,use_cases/deploy_fleet.rs}`,
`nod-infrastructure/src/state/gitops_rollout.rs`, `nod-node/src/daemon/
{ownership.rs,runtime.rs,event_bus.rs}`, schema snapshots for
`sync_status`/`daemon_status`/`daemon_events`/`daemon_metrics`, and unit/
integration tests in `rollout.rs`, `sync_reconciler.rs`, `fleet.rs`,
`operations/sync.rs`, `daemon_ownership.rs` and `event_bus.rs`. D3 extends
campaign federation with explicit builder grants/quotas and fair admission
([build-federation-and-shared-builders.spec.md](../spec/build-federation-and-shared-builders.spec.md))
while preserving disjoint rollout scope semantics. See
[gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md).
