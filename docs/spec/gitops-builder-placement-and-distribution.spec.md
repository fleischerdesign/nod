# nod — GitOps Builder Pool Placement, Fan-out, Source Pinning and Store-Closure Distribution Specification

> Gherkin feature specification for ADR-077
> (`../adr/077-builder-pool-fanout-source-pinning-and-distribution.md`,
> refining ADR-005, ADR-066, ADR-067 and ADR-071; amended by ADR-084). It
> defines the `[gitops.build]` pool, deterministic placement/fallback, batched
> fan-out, pinned source provisioning to remote builders, result verification
> and trust-aware store-closure distribution before activation (core
> store-path distribution, no artifacts/cache dependency). The deterministic plan
> and hash are in
> [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md).
> Distributed build (`[gitops.build].distributed`/`verification`, graph plans
> scheduled to `build.execute` builders) is specified in
> [gitops-distributed-build.spec.md](gitops-distributed-build.spec.md) and the
> generic adapter protocol in
> [distributed-build-core.spec.md](distributed-build-core.spec.md); the G2
> closure pool behavior below remains for `off`, fallback targets and
> `exec.build` pool builders. One atomic derivation step is never split and no
> Nix remote-store wire protocol is used.

---

## Feature: Builder pool configuration and eligibility

```gherkin
@gitops @build @pool @adr-077
Feature: Build placement expands one validated pool policy deterministically

  Scenario: build pool defaults and validation
    Then `[gitops.build]` has `pool = []`, `allow_self_build = true`,
      `allow_local_fallback = true` and `max_parallel = 4` (>= 1)
    And pool selectors are exact host names, `tag:<tag>`, `role:<role>`,
      `local` or `target`
    And globs, missing selector values, empty selectors and duplicates fail
      config validation

  Scenario: eligible pool builders
    Given discovered inventory hosts
    When pool selectors expand
    Then a remote host is eligible only when it is not self, admits
      `exec.build`, advertises `store.serve` and has `[store.serve].enabled =
      true`, and has node identity plus enabled Iroh transport
    And a host without `exec.build`, identity/Iroh or core store serving is
      excluded
    And `[artifacts]` and `[cache]` are not required
    And `tag:`/`role:` selectors expand over matching eligible hosts sorted by
      host name
    And exact-host selectors keep their declared order
    And `local` adds the executor local candidate
    And `target` adds the target (local when self; remote target-self only
      when build-capable)
    And duplicate candidates are removed by candidate key

  Scenario: deterministic balanced assignment
    Given several eligible pool host selectors and multiple targets
    When placement is resolved
    Then targets are ranked by sorted target name
    And the primary pool host rotates by target rank modulo pool-host count
      (balanced round-robin), independent of selection order
    And each target carries the full ordered candidate list (primary first,
      remaining pool hosts as ordered fallbacks)
    And candidates are grouped by `(primary, ordered candidates)` into
      deterministic build groups sorted by primary key then targets
```

---

## Feature: Placement precedence and failure isolation

```gherkin
@gitops @build @placement @adr-077
Feature: One placement cascade governs every build path

  Scenario: precedence per target
    Then placement is resolved in order:
      | tier | source |
      | 1 | explicit CLI `--builder` / sync input `builder` (`local` or host) |
      | 2 | `.nod.toml` `[hosts.<name>.build].build_host` |
      | 3 | flake `config.nod.build.buildHost` |
      | 4 | `[gitops.build].pool` with ordered fallbacks |
      | 5 | target self-build when `allow_self_build` and advertised/eligible |
      | 6 | executor local fallback when `allow_local_fallback` and no local candidate |
    And a local candidate skips duplicate local fallback
    And an empty candidate set fails the target with a configuration error

  Scenario: configured and explicit builders
    Given a configured `buildHost` or CLI `--builder` names a host
    Then it must be a discovered fleet host advertising `exec.build`; a local
      or self selection means local build
    And an invalid/unavailable per-host configured builder fails only that
      target
    And a bad explicit `--builder` (unknown host or missing `exec.build`) fails
      the `nod build` invocation
    And `allow_self_build = false` removes target self-build
    And `allow_local_fallback = false` removes the local fallback

  Scenario: shared by every build path
    Then `nod sync`, `nod daemon`, `nod build` (`--builder`), `deploy_apply`,
      `nod switch`/`test`/`boot`, `nod plan` and the TUI switch action use the
      same candidate/grouping/distribution policy
    And direct `nod build` honors explicit `--builder` and configured
      `buildHost`/pool
```

---

## Feature: Batched fan-out and retry

```gherkin
@gitops @build @fanout @adr-077 @adr-071
Feature: Builds fan out across builder groups with bounded parallelism and fallback

  Scenario: one batched realization per group before activation
    Given drifted targets assigned to build groups
    When the build phase runs
    Then each group is realized with one batched call
    And local groups use one `nix-store --realise --keep-going` batch
    And remote groups call the builder's `exec.build` once with
      `{ flake_path: <pinned source>, requests, verbose }`
    And at most `max_parallel` groups run concurrently
    And drift-free targets are skipped without building
    And all closures are prepared before the first activation wave

  Scenario: failed builder retries only failed targets
    Given a group whose primary builder fails one target
    When the build phase retries failed targets on the next ordered candidate
    Then only the failed targets are retried
    And already realized sibling closures are not rebuilt
    And no activation happens on the failed builder
    And a target that exhausts candidates ends `Failed`

  Scenario: fail-fast and isolation
    Given a build failure without `--fail-fast`
    Then the failing host is `Failed` and healthy hosts still proceed
    Given `--fail-fast` and any build failure
    Then no host is activated and aborted hosts are reported without rollback
    And a failed build or distribution never calls activation rollback
```

---

## Feature: Pinned source provisioning and builder result verification

```gherkin
@gitops @build @source @adr-077 @adr-076
Feature: Builders build from one pinned source and return verified store closures

  Scenario: pinned source transfer to remote builders
    Given a plan's source snapshot has a `/nix/store/...` source path
    When the executor is about to build on a remote builder
    Then it publishes/serves the pinned source closure through core store
      serving (`store.serve`) with an Iroh source ticket and closure digest
    And the builder pulls it with core `store.pull` over Iroh (`store-path-v1`)
      using an idempotency key scoped to builder/source/closure digest
    And the builder must have identity/Iroh, trust the executor node id in
      `[store.trust].trusted_nodes` and hold `store.pull`; the source ticket
      is public addressing metadata, not a secret
    And the executor grants the builder `[peers.<builder>].store_serve = true`
    And the imported closure/root/digest is verified equal to the pinned source
    And missing store serving/ticket/trust fails typed before building
    Given the source is an unpinned checkout path
    Then the path is passed as-is

  Scenario: builder evaluates from the pinned source
    When `exec.build` handles a batched request with a `closure_attr`
    Then it clears caller-supplied derivation declarations and evaluates
      closures from the supplied `flake_path`
    And it checks each realized path against the requested declared output
      path
    And a mismatch returns a per-target failure and never reports success

  Scenario: batch store-closure publication and provenance
    Given a builder with core store serving enabled
    When it realizes closures
    Then it publishes each closure and returns per target: target, ok,
      closure, builder_node_id, store_closure (StoreClosureRef with root,
      closure_digest, source_node_id, source_ticket) and source_ticket (plus
      top-level builder_node_id)
    And publication failure marks that target failed
    And publication TTL uses `[store.cleanup].published_root_ttl_secs`;
      rejected/unservable outputs release publication while accepted outputs
      remain published until TTL
    And the closure is signed/served by the builder node key

  Scenario: executor verification of remote results
    When the executor consumes an `exec.build` batch result
    Then the closure path must equal the plan's declared output path
    And the builder node id must equal the intended candidate's node id
    And the store closure root must equal the realized path and its signer
      node id must equal the expected builder node id
    And the closure digest must be valid non-empty 64-hex BLAKE3
    And a target whose builder is remote (target != builder) must have a store
      closure reference and source ticket
    And missing/malformed/untrusted/wrong-node output fails that target before
      distribution or activation
```

---

## Feature: Trust-aware distribution before activation

```gherkin
@gitops @build @distribution @adr-077
Feature: Closures are delivered to targets through ordered trusted sources

  Scenario: distribution order in the plan
    Then each distribution entry records target closure, builder/builder node
      id and ordered sources with `kind`, optional node id and
      `requires_trust` entries under `[store.trust].trusted_nodes`
    And source kinds are `target_existing`, `local_existing`,
      `executor_serve`, `builder_store`, `executor_pull_from_builder` and
      optional deterministic `earlier_wave_store`
    And the plan records trust requirements and the chosen builder

  Scenario: self build or local build target
    Given the target built its own closure or is the local executor
    Then local/self closure verification requires a bound store-distribution
      service; an unbound runtime fails capability.precondition instead of
      trusting the local closure path
    And a remote self-built target is verified on the target before adoption
    And the verified closure is already present (`target_existing`) and no
      transfer runs

  Scenario: direct builder store-closure pull
    Given a remote builder realized/published the closure and the target's
      embedded node metadata lists the builder node id in
      `[store.trust].trusted_nodes`
    When distribution runs
    Then the target pulls directly from the builder store closure
      ticket/closure digest via `store.pull` over Iroh (`store-path-v1`)
    And the imported root/closure digest is verified equal to the expected
      closure
    And closure/manifest/Nix signature/trust checks apply on the target

  Scenario: executor-mediated fallback
    Given the target does not trust the builder
    And the executor's node config trusts the builder in
      `[store.trust].trusted_nodes`
    And the target trusts the executor node id in `[store.trust].trusted_nodes`
    When distribution runs
    Then the executor pulls the builder store closure into its own store via
      `store.pull` (verifying root and closure digest)
    And the executor serves the closure (`store.serve`) and the target pulls it
      via `store.pull`
    And the executor must advertise `store.serve` and the target trust the
      executor; the executor/peer grants `store_serve` to the receiver

  Scenario: optional earlier-wave store source
    Given earlier-wave inventory hosts with `store.serve` enabled and node ids
      trusted by the target
    When the plan is built
    Then deterministic `earlier_wave_store` sources are appended after primary
      builder/executor sources
    And runtime tries them only after primary/missing-path fallback; misses or
      denials are skipped without correctness loss
    And source closure digest is verified each time

  Scenario: no trust path fails before activation
    Given neither direct target->builder trust nor executor->builder plus
      target->executor trust exists (or store closure/ticket is missing)
    When distribution runs
    Then the target fails before activation with `capability.trust` or
      `capability.precondition`
    And no activation occurs and no rollback is triggered

  Scenario: policy and capability requirements
    Then store policy on executor/target must grant catalog
      `store_pull`/`store_serve` (and node `store.pull`/`store.serve`) for the
      acting peer
    And `[store.trust].trusted_nodes` on each receiver lists the serving node
      id and each server grants the receiver `store_serve = true`
    And no fleet-wide cache replication or GitOps Tier-2 cache transfer occurs
    And cache/artifacts stay disabled for the closure path

  Scenario: verification in VM
    Given `vm-gitops-build` with a controller, two runtime-only builders and
      two runtime-only targets
    Then the plan has balanced build groups and direct `builder_store`
      distribution
    And pinned source is provisioned to both builders over core store serving
    And real batched builds fan out across builders
    And target closures are pulled directly from the trusted builder and
      activated
    And stopping the primary builder retries only its target on the second
      builder
    And removing store trust refuses the target before activation
    And artifacts and cache are disabled in the VM configs
```
