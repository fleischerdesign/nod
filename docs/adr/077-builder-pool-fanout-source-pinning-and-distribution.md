# ADR-077: Builder Pool Placement, Fan-out, Source Pinning and Store-Closure Distribution

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-066 (artifacts, iroh-blobs and Nix store transfer), ADR-067 (SSH-free execution and capability routing), ADR-071 (evaluate once, realize once)
- **Related:** ADR-068 (remote trust), ADR-075 (optional GitOps workers), ADR-076 (deterministic plan and hash), ADR-078 (rollout state), ADR-079 (pull permits), ADR-080 (distributed build graph protocol/adapter SPI), ADR-083 (builder federation), [gitops-builder-placement-and-distribution.spec.md](../spec/gitops-builder-placement-and-distribution.spec.md), [gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md)

> **Amended 2026-12-25 (ADR-080–ADR-083, Distributed Build):** the G2
> closure-level pool/fan-out/distribution below remains the behavior for
> `[gitops.build].distributed = "off"`, fallback targets and `exec.build`
> pool builders. Distributed graph builds (`auto|required`) additionally
> extract the closure's derivation DAG and schedule independent steps to
> builders advertising `build.execute` with signed leases, as specified in
> [gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md)
> and [distributed-build-core.spec.md](../spec/distributed-build-core.spec.md);
> a derivation DAG can therefore be built across builders without a Nix
> remote-store protocol, while one atomic step is not split.


> **Amended 2026-12-27 (ADR-084):** builder eligibility and trust use core
> store serving (`store.serve` capability + `[store.serve].enabled`,
> `[store.trust].trusted_nodes`), not `[artifacts]`; pinned source
> provisioning, builder results and target distribution use store closures
> (`StoreClosureRef`/closure digest) over core `store.serve`/`store.pull`
> (`store-path-v1`). Distribution source kinds are `builder_store`,
> `executor_pull_from_builder`, `executor_serve` and optional deterministic
> `earlier_wave_store` candidates; no whole-closure artifact or manifest hash
> is used for closures. `source_ticket` is public addressing metadata, not a
> secret. Remote builders and GitOps pull targets require identity/Iroh;
> local/self closure verification requires a bound store-distribution service
> (`capability.precondition` otherwise) and remote self-built targets are
> verified on the target. Cache and artifacts are optional.
> Quotas/pool placement/fan-out and pre-activation failure semantics are
> unchanged; the G2 closure path below is superseded accordingly (see the
> Distributed Build amendment for graph builds).

## Context

Build placement had a single `buildHost`/self/local choice per target. A fleet
with several builders could not fan out closures, order fallbacks or select
builders by tags/roles; a remote builder received only a flake attribute and
no pinned source; and a closure built on a remote builder had no defined path
to the target except local executor serving. Source identity, builder
provenance and closure trust were not part of the deployment plan.

GitOps 2.0 needs deterministic, explainable placement and transfer: one
placement policy for every build path, a builder pool with ordered fallback,
batched fan-out bounded by parallelism, pinned source provisioning to remote
builders, verified signed store closures, and trust-aware distribution before
activation.

## Decision

### 1. `[gitops.build]` pool configuration

`NodeConfig.gitops.build` (and `options.nod.node.gitops.build`):

- `pool`: ordered selectors; each is an exact host name, `tag:<tag>`,
  `role:<role>`, `local` (executor) or `target` (target self). Validation
  rejects empty values, globs, duplicates and unknown selector shapes.
- `allow_self_build` (default true): the target's own `exec.build` may be
  appended when no explicit builder/pool candidate applies (or after pool
  candidates).
- `allow_local_fallback` (default true): the executor's local build is the
  final candidate.
- `max_parallel` (default 4, >= 1): maximum concurrent builder groups.

A pool expands deterministically over discovered inventory:

- `tag:<tag>` / `role:<role>` expand to eligible hosts sorted by host name;
  exact-host selectors keep their declared order; duplicates are removed by
  candidate key.
- A pool-eligible remote host is not self, admits `exec.build` (target build
  requirement plus advertised/config `exec.build`), has node identity plus
  enabled Iroh transport, and for remote export has `store.serve` capability
  and `[store.serve].enabled`. Remote builders without identity/Iroh or core
  store serving are excluded from the pool; artifacts/cache are not required.
- `target` adds the target (local when self, else its remote build candidate
  only when `exec.build` is advertised/available).
- Pool host primaries are balanced across sorted target names: target rank
  modulo pool-host count rotates which host is primary; remaining hosts follow
  in deterministic order. Every target carries its full ordered fallback list.

### 2. Placement precedence and grouping

Per target, highest tier first:

1. explicit invocation override: `nod build --builder`, `nod sync [daemon]
   --builder`, or `SyncRunInput.builder` (`local` or host name);
2. `.nod.toml [hosts.<name>.build].build_host`, then flake
   `config.nod.build.buildHost`;
3. `[gitops.build].pool` expansion with balanced primary and ordered
   fallbacks;
4. target self-build (`target_self`, when `allow_self_build` and eligible);
5. executor local fallback (`local_fallback`, when `allow_local_fallback` and
   no local candidate is already present).

A configured explicit builder (`buildHost` or CLI) must be a discovered host
advertising `exec.build`; an invalid/unavailable explicit candidate fails only
that target for per-host config, while a bad explicit `--builder` fails the
command. Pool selectors are ordered fallbacks, not hard failures.

Targets sharing the same `(primary, ordered candidates)` form one builder
group. Groups are sorted deterministically and each carries all its requests
for one batched `exec.build` call. `DeploymentOptions.build_max_parallel` /
`gitops.build.max_parallel` bounds concurrent builder groups through a
semaphore; Nix parallelizes within one group/closure.

### 3. Source pinning and batch realization

- A plan pins one source snapshot (ADR-076); its `source_path` is the
  `flake_path` passed to resolution and to every builder.
- Before a remote builder is called for the first time in a group, the
  executor ensures the pinned source store path is available on it:
  when the path is a `/nix/store/...` path, the executor publishes/serves it
  through core store serving (`store.serve`) and the builder pulls it with
  core `store.pull` over Iroh (`store-path-v1`) using an idempotency key
  scoped to builder/source/closure digest, then verifies the expected source
  path/closure digest. The builder must trust the executor node id in
  `[store.trust].trusted_nodes` (and hold `store.pull`); the executor must
  grant the builder `[peers.<builder>].store_serve = true`; missing store
  service/ticket/trust fails with a typed capability/trust error before
  building. Checkout-path (unpinned) sources are passed as-is.
- Local executor realizations are batched: `nix-store --realise --keep-going`
  and per-target validity attribution (ADR-071). Remote realizations call the
  builder's `exec.build` capability once per group with
  `{ flake_path: <pinned source>, requests: [...], verbose }`.
- Builder execution evaluates requested closures from the supplied source
  (clearing caller-provided `declared` when a `closure_attr` is present) rather
  than trusting a caller derivation; the realized output is checked against the
  declared output path. Batch output returns per-target
  `results { target, ok, closure, builder_node_id, store_closure?,
  source_ticket?, error? }` plus top-level `builder_node_id`, where
  `store_closure` is the signed `StoreClosureRef` (root, closure_digest,
  source_node_id, source_ticket).
- Builders with core store serving publish each realized closure through
  `StoreDistributionService::publish_closure` (TTL from
  `[store.cleanup].published_root_ttl_secs`, default 86,400 s) and attach the
  signed closure reference/public addressing ticket; accepted outputs remain
  published until TTL while rejected/unservable outputs release publication;
  local executor builds publish only for distribution through `store.serve`.
- The executor verifies every remote result before distribution: target
  closure must equal the plan's declared output path, reported builder node id
  must equal the intended candidate, closure root must equal the realized
  path and the closure signer node id must equal the builder node id, and the
  closure digest must be valid. A remote target needs a store closure
  reference and source ticket (public addressing metadata, not a secret);
  missing/malformed/untrusted output fails that target without activation. A
  local/self closure requires a bound store-distribution service
  (`capability.precondition` otherwise); a remote self-built target is verified
  on the target before adoption.
- Build failures retry only the failed targets on the next ordered candidate
  (recording warnings/events and skipping already realized closures). A
  drift-free target is not built. Build/distribution failures are
  pre-activation failures and never trigger activation rollback.

### 4. Distribution before activation

`ExecutionRouter::distribute_closure` ensures the closure is on the target
before activation, in the order recorded by `GitOpsDistribution`:

1. target == builder (target self-build) or local build on a self target:
   the closure is verified locally using the bound store-distribution service
   (unbound runtimes fail `capability.precondition`; remote self-built targets
   are verified on the target) and then already present (`target_existing`);
2. local executor build for a remote target: executor publishes/serves its
   local closure and target pulls via `store.pull` (`executor_serve`); both
   executor serving and target `[store.trust]` checks apply;
3. remote builder store closure: if the target's embedded node metadata
   (`host.nod_config.node.store.trust.trusted_nodes`) includes the builder node
   id, the target pulls directly from the builder store closure reference/ticket
   with `store.pull` (`builder_store`);
4. otherwise, if the executor's node config trusts the builder, the executor
   pulls the builder closure into its own store (`store.pull`, verified root
   and closure digest) and serves it to the target (`executor_pull_from_builder`
   followed by `executor_serve`), requiring the target to trust the executor;
5. if no trust path exists, the target fails before activation with
   `capability.trust` (or `capability.precondition` for missing closure
   reference/ticket).
6. optional degraded fallback: deterministic `earlier_wave_store` candidates
   from the plan (earlier-wave hosts advertising `store.serve` enabled and
   trusted by the target) may be appended after primary builder/executor
   sources; misses/denials are skipped without correctness loss.

Every pull verifies root and closure digest and uses idempotency keys; store
checks/GC roots/disk preflight/staging come from core store-path
distribution. There is no fleet-wide cache replication and GitOps does not
depend on cache Tier-2. Distribution order and trust requirements are part of
the plan and its hash; the plan records `builder_store` as the preferred source,
executor-mediated fallback, and optional earlier-wave candidates.

### 5. Shared policy across build paths

The same candidate/grouping/distribution machinery is shared by `nod sync`,
`nod daemon`, `nod plan`/deploy (`deploy_apply`), `nod switch`/`test`/`boot`
where the deployment pipeline runs, `nod build` and the TUI switch action.
`nod build --builder` and sync `--builder` override placement; other paths use
the configured `buildHost`/pool cascade. Policy on executor/target nodes must
grant the catalog capabilities `store_pull`/`store_serve` (and node
capabilities `store.pull`/`store.serve`); receivers list serving/builder node
ids in `[store.trust].trusted_nodes` and the serving peer grants the receiver
`[peers.<receiver>].store_serve = true`. Manifest/Nix signature/revocation
checks are enforced by core store-path distribution (ADR-084).

### 6. Verification

Unit/mock tests cover pool expansion/eligibility, deterministic round-robin
grouping, explicit builder precedence and failure isolation, per-group batch
realization, max-parallel bound, retry of only failed targets on the next
candidate, builder output/provenance/store-closure verification (wrong path,
malformed closure reference, wrong builder node), local/self closure
verification with bound/unbound services, distribution trust paths and typed
refusals. The real five-VM check `vm-gitops-build` verifies pool plan
output, pinned source provisioning, real batched `exec.build` fan-out across
two builders, direct `store.pull` distribution/activation, fallback to the
next builder when the primary stops, and pre-activation refusal when no store
trust path exists.

## Consequences

- Fleet builds fan out deterministically across eligible builders while
  retaining ordered fallback and bounded concurrency.
- Remote builds use one pinned source and return verified signed store-closure
  references; targets receive closures directly or through the executor based
  on explicit trust rather than implicit reachability.
- Distribution failures are typed and occur before activation; no rollback is
  triggered for a machine that was never touched.
- Builders are ordinary runtime-only nodes advertising `exec.build` and
  `store.serve`; artifacts/cache are not required; no SSH or Nix
  remote-builder protocol is introduced.
- Targets that trust neither builder nor executor cannot be served and fail
  closed with an actionable capability/trust error.

## Rejected alternatives

- **Split one Nix derivation closure across multiple builders** — would
  require a Nix remote-store protocol over Iroh; in G2, fan-out is across
  closures, groups and builders while Nix parallelizes within a closure.
  *Amended by ADR-080/083*: Distributed Build now splits a closure's
  derivation DAG across builders through the generic graph protocol without a
  Nix remote-store protocol; one atomic step is still not split.
- **Let builders fetch arbitrary flake inputs themselves** — breaks source
  pinning and trust; the executor provisions the exact pinned source path
  through core store-path serving/pulling.
- **Distribute only through executor store.serve** — forces every target to
  trust the executor and doubles transfer; direct trusted builder pulls are
  preferred with executor mediation as the trust-aware fallback.
- **Fallback to a different builder for already-realized targets** — wastes
  builds and can mix builder provenance; retry only failed targets.
- **Silent local build when a pool/builder fails** — hides broken builders;
  fallback only happens when policy explicitly ordered or allowed it.
- **Activation rollback on build/distribution failure** — nothing was
  activated; rolling back would downgrade an untouched host.

## Implementation

`nod-domain/src/{node_config.rs,gitops.rs,closure.rs,plan.rs}`,
`nod-application/src/{build_placement.rs,gitops_plan.rs,execution.rs,use_cases/
{deploy_fleet.rs,sync_reconciler.rs,generate_plan.rs},operations/fleet.rs}`,
`nod-infrastructure/src/{execution.rs,nix/cli_evaluator.rs}`, artifact runtime
wiring in `nod-engine/src/wiring.rs` and `src/main.rs`, VM check
`tests/nixos/vm-gitops-build.nix`, and tests in `build_placement.rs`,
`execution.rs`, `deploy_fleet.rs` and `operations/fleet.rs`. D3 adds
distributed graph builds inside GitOps (`[gitops.build].distributed` /
`verification`) on top of the same pool/trust/distribution semantics while
keeping single-closure fan-out unchanged; see
[gitops-builder-placement-and-distribution.spec.md](../spec/gitops-builder-placement-and-distribution.spec.md)
and [gitops-distributed-build.spec.md](../spec/gitops-distributed-build.spec.md).
