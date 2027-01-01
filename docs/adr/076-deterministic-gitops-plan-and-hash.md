# ADR-076: Deterministic GitOps Plan, Source Pinning and Plan Hash

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-003 (deployment state machine and plan preview), ADR-004 (configuration hierarchy), ADR-028 (GitOps reconciler semantics), ADR-051 (plan binding in policy), ADR-060 (daemon-mediated approvals), ADR-071 (evaluate once, realize once)
- **Related:** ADR-075 (optional GitOps workers), ADR-077 (build placement and distribution), ADR-078 (rollout state/authority), ADR-079 (pull permits), [gitops-v2-model-and-plan.spec.md](../spec/gitops-v2-model-and-plan.spec.md), [deployment-pipeline.spec.md](../spec/deployment-pipeline.spec.md)


> **Amended 2027-01-01 (CFG-4c, spec §21):** `GitOpsPlan` carries an
> optional `config_gate: Option<{gate_digest, base_revision, revision}>`
> field (`#[serde(default, skip_serializing_if = "Option::is_none")]`) when
> `.nod.toml [config_layer] apply_gate = "required"`. With the gate off the
> field is omitted and plans/hashes stay byte-identical; when present it is
> part of the canonical plan hash, so approvals and customer-held release
> authorizations cover the gate digest transitively. Schema version stays 2.
> See [nix-configuration-layer spec §21](../spec/nix-configuration-layer.spec.md).
>
> **Amended 2026-12-27 (ADR-084):** `GitOpsPlan` schema version is 2.
> Distribution source kinds are `target_existing`, `local_existing`,
> `executor_serve`, `builder_store` (store closure from the builder),
> `executor_pull_from_builder` and optional `earlier_wave_store`; trust
> requirements refer to `[store.trust].trusted_nodes` and store closure
> distribution instead of artifacts. Pinned source provisioning and builder
> results use store closures (`StoreClosureRef`). Distribution remains part
> of the canonical plan hash, so every existing plan hash changes and old
> approvals are invalid (`plan.mismatch`) until re-planned/re-approved.

## Context

Inspection resolved declared closures and drift without a serialized plan
document. `nod sync --plan`, `nod plan`, `deploy_apply` and approvals computed
different ad-hoc digests (or none), a rollout could resolve one revision and
build another if the checkout changed between phases, and there was no single
structure describing build candidates, distribution order, waves or authority
that previews, approvals and execution could share.

GitOps 2.0 requires a preview that is complete enough to approve and stable
enough that any changed input changes its identity: source revision/snapshot,
target closures, build candidate policy, distribution, scope and rollout
options. Approval `plan_hash` must bind to that deterministic plan and be
verified before any build, transfer or activation.

## Decision

### 1. Immutable source snapshot per rollout

`EvaluatorPort::resolve_source_snapshot(flake_path, fallback_revision)`
resolves one source identity through `nix flake metadata --json <flake>`:

- `revision`: locked `rev`, else `dirtyRevision`, else locked `dirtyRev`, else
  top-level `revision`, else a deterministic fallback. A non-empty fallback
  revision always wins over an empty one. When no Git revision exists (path
  flake), the fallback is `unpinned:<locked narHash>`, then
  `unpinned:<locked path>`, then `unpinned:<checkout path>` (a non-empty
  deterministic identity so state validation and semantic resume never see an
  empty revision).
- `source_path`: the flake's `/nix/store/...` path from metadata, marked
  `pinned: true`; when metadata reports no store path, the checkout path with
  `pinned: false`.
- `digest`: locked `narHash` (or `nar_hash`) when present.

The snapshot is created once per rollout/plan and its `source_path` is used
for resolution, remote build evaluation (ADR-077) and transfer. A rollout
never mixes revisions. Missing metadata/tooling degrades to the checkout
fallback rather than dropping source identity.

### 2. `GitOpsPlan` value model (schema version 2)

`nod-domain::gitops` defines the serializable plan carried in sync, fleet-plan
and deployment outputs:

- `schema_version` (`GITOPS_PLAN_SCHEMA_VERSION = 2`), `action` (deployment
  action name), `revision`, `source` (`remote`, `branch`, `revision`,
  `source_path`, `digest`, `pinned`), normalized `scope`
  (`ScopeSummary { targets, all, tag, role }`), and `plan_hash`.
- `targets` (sorted by host): `host`, `closure_attr`, `declared`
  (`drv_path`, `out_path`), `current_closure`, `target_closure`, `drifted`,
  `status` (`planned`|`unchanged`|`unreachable`|`failed`|`skipped`), `detail`,
  `execution` (`capability`|`pull`), `wave`, sorted `depends_on`, and ordered
  `candidates`.
- `candidates`: `kind` (`explicit_cli`|`configured_build_host`|`pool_host`|
  `pool_local`|`target_self`|`local_fallback`), optional `host`, pinned
  `node_id`, `local` and optional `selector`.
- `build_groups`: `primary`, full ordered `candidates` and sorted `targets`.
- `distribution`: per target `host`, `target_closure`, `builder`,
  `builder_node_id` and ordered `sources` (`kind`
  `target_existing`|`local_existing`|`executor_serve`|`builder_store`|
  `executor_pull_from_builder`|`earlier_wave_store`, optional `node_id`, sorted
  `requires_trust` under `[store.trust].trusted_nodes`, optional `detail`).
  `earlier_wave_store` entries are deterministic optional fallback candidates
  derived from plan waves/inventory/trust, not live availability.
- `waves`: `strategy`, `batch_size`, `concurrency`, `fail_fast`,
  `auto_rollback`, optional `canary_host`, `canary_hold_secs`,
  `require_canary_healthy`, `last_hosts` and ordered `waves` of host names.
- `authority`: `kind` (`platform`|`coordinator`|`local_gitops`, when
  configured), `authority_epoch`, `coordinator_node_id`, `tenant`.

The plan records reachability/skip state and per-target execution modality
(capability push vs pull permit), not just the drift set.

### 3. Normalization and canonical `plan_hash`

`GitOpsPlan::normalize()` sorts and deduplicates unordered collections:
`scope.targets` (cleared when `all`), target host order, each target's
`depends_on`, group targets, groups by `(primary.key(), targets)`,
distribution by host, and `last_hosts`. Wave contents preserve rollout order
(canary first) and only deduplicate. Candidate lists keep policy order because
order is fallback precedence.

`plan_hash` is `sha256:<hex>` over canonical JSON of the normalized plan with
`plan_hash` cleared (via the shared `plan_hash` canonical serializer). Any
change to source/revision/digest/pin state, target closures, scope,
declared/current drift status, candidates/candidate order, groups,
distribution order/sources/trust requirements (including store source
kinds/optional earlier-wave candidates), wave options/order, authority or
action changes the hash; volatile timestamps, durations and live events are
not plan fields. `with_hash()` normalizes and stamps the hash;
`verify_hash()` recomputes and rejects tampering.

### 4. Shared plan assembly and outputs

- `GeneratePlanUseCase` resolves closures without building, computes target
  candidates, groups, distribution, waves, source snapshot and authority
  epoch, and attaches `gitops_plan` to `DeploymentPlan`. `fleet_plan`
  (`nod plan`) returns `plan_hash` and `gitops_plan`; `deploy_plan_hash()`
  returns the GitOps `plan_hash` when a plan carries one.
- `SyncReconcilerUseCase` builds the same plan for sync previews and applies:
  `SyncReport` carries `plan_hash` and `gitops_plan` (optional but present for
  planned cycles). `sync_plan` and `sync_apply` share the assembly; only
  preview vs apply differs.
- `fleet_plan`, `sync_plan`, `sync_apply` preview paths never build or
  activate. `nod plan` and `nod sync --plan` human output prints build groups/
  candidates, distribution order and waves plus the plan hash; `--json` emits
  the full structure.
- `plan_hash` binds approvals: `deploy_apply` and `sync_apply` verify the
  supplied `--plan-hash` against the recomputed GitOps plan hash (and a
  resumed rollout's persisted hash when it matches) through the existing
  governance/destructive checks **before** any build, transfer or activation.
  A mismatch is `plan.mismatch`; a missing required plan is `plan.required`.

### 5. Determinism and checks

Plan assembly and hash have deterministic unit/integration coverage:
reordering unordered host collections leaves `plan_hash` unchanged; changing
source digest, candidate, distribution kind, wave strategy, scope or revision
changes it; recomputing the same fleet preview returns the same hash;
per-target plan resolution pins the immutable source path; sync apply rejects
a mismatched plan hash before activation. Preview errors (dirty checkout,
behind checkout) refuse without integrating or mutating state.

## Consequences

- Operators and agents can preview exactly what would be built, where, in
  which distribution order and wave, and approve its canonical hash before
  anything is mutated.
- One plan document and hash are shared by sync, fleet plan/deploy,
  inspection, approvals and rollout state (ADR-078); no second digest drifts
  from it.
- One source snapshot is pinned for the whole rollout, eliminating mixed
  revision builds and making remote builder source provisioning explicit.
- Determinism depends on normalized collection ordering; candidate and wave
  order remain semantically significant by design.
- Path flakes without Git revisions still have a non-empty deterministic
  source identity, so state validation and semantic resume never reject an
  otherwise valid local-flake rollout.

## Rejected alternatives

- **Keep per-command ad-hoc digests** — approvals would not bind to what is
  actually built/distributed, and previews could differ from execution.
- **Hash the raw unnormalized plan** — host iteration/discovery order or
  serialized map order would make identical plans hash differently.
- **Exclude authorities/waves/distribution from the hash** — a changed
  rollout policy or trust path would reuse an approval for a different
  rollout; every execution-relevant field participates.
- **Resolve the checkout path per phase** — a checkout or flake could change
  between resolve and build; one snapshot is pinned and passed to evaluators
  and builders.
- **Make plan previews build closures** — inspection must stay read-only so
  previews and drift checks are safe and cheap; buildability is proven by the
  deployment.

## Implementation

`nod-domain/src/{gitops.rs,governance.rs,closure.rs,watch.rs}`,
`nod-application/src/{gitops_plan.rs,use_cases/generate_plan.rs,use_cases/
sync_reconciler.rs,operations/fleet.rs,operations/sync.rs,use_cases/
sync_cycle.rs}`, `nod-infrastructure/src/nix/cli_evaluator.rs`,
`src/commands/{plan.rs,sync.rs,sync_status.rs}`, schema snapshots for
`fleet_plan`/`sync_plan`/`sync_apply`/`sync_status`, and tests in
`gitops.rs`, `generate_plan.rs`, `fleet.rs`, `sync_reconciler.rs` and
`cli_evaluator.rs`. See
[gitops-v2-model-and-plan.spec.md](../spec/gitops-v2-model-and-plan.spec.md).
