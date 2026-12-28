# nod — Deployment Pipeline Specification

> Gherkin feature specification for the resilient deployment pipeline, rollback
> engine and fleet orchestration (ADR-003 `003-deployment-state-machine.md`,
> ADR-005 `005-fleet-concurrency.md`, ADR-071
> `071-evaluate-once-realize-once.md`, refined by ADR-085 restart-safe
> activation/rollback and GitOps 2.0 ADRs 076–079:
> deterministic plans, builder pool/distribution, rollout state/federation and
> pull permits). Each `Feature` is behavior-observable against **mock adapters** —
> no real Nix/network is required. Plan/builder/distribution details live in
> [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md) and
> [gitops-builder-placement-and-distribution.spec.md](gitops-builder-placement-and-distribution.spec.md);
> rollout state/federation in
> [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md);
> pull permits in [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md).

---

## Feature: Deployment State Machine — Forward Progress

```gherkin
@pipeline @state-machine
Feature: A host advances through guarded, linear deployment stages

  Scenario: a healthy host deploys to completion
    Given a host prepared for deployment
    When the pipeline begins evaluation
    And evaluation reports Ok
    And build reports Ok
    And transfer reports Ok
    And switch reports Ok
    And verification reports Ok
    Then the host state is `Prepared`
    And the host advances through `Evaluating`, `Building`, `Transferring`,
      `Switching`, `Verifying`
    And the host ends in `Completed`

  Scenario: every advancing event is guarded
    Given a host in `Building`
    When the pipeline supplies the only legal successor event
    Then the host advances to the successor
    When the pipeline supplies any other event
    Then the transition is rejected as an invariant violation

  Scenario: a completed host refuses further transitions
    Given a host in `Completed`
    When the pipeline tries to advance it again
    Then the transition is rejected
```

---

## Feature: Failure and Auto-Rollback Transitions

```gherkin
@pipeline-state-machine @rollback
Feature: A failing host reverts through an explicit rollback stage

  Scenario: switch failure triggers rollback recovery
    Given a host in `Switching`
    When the switch step reports a genuine failure (e.g. detached
      `switch-to-configuration` exits non-zero)
    Then the activation error is typed and the host transitions to `RollbackTriggered`
    When the rollback completes successfully
    Then the profile and `/run/current-system` links are consistent at the
      restored generation (no split profile/current state)
    And the host ends in `RolledBack`
    And the outcome is degraded, not `Completed`

  Scenario: activation that restarts the daemon is not reported failed
    Given an activation unit outlives the calling daemon and completes successfully
    When the daemon restarts and observes the durable activation record
    Then the host activation is treated as succeeded (no rollback, no second
      activation) and a resumed attempt runs fresh health probes with
      baseline None (probes disabled -> Unverified, reboot required ->
      PendingReboot, otherwise the real Healthy/Degraded verdict)
    And a profile/current split is repaired only when live consistency proves
      the target activation already applied
    And the detached unit continues independently of a bounded SIGTERM/SIGINT
      service shutdown, and `/run/nod` activation state persists across
      daemon stop/restart

  Scenario: verification failure triggers rollback recovery
    Given a host in `Verifying`
    When the health probe reports unhealthy
    Then the host transitions to `RollbackTriggered`
    When the rollback then fails
    Then the host ends in `Failed`

  Scenario: evaluation, build and transfer failures end failed without rollback
    Given a host in `Evaluating`, `Building` or `Transferring`
    When the active step reports failure
    Then the host ends in `Failed`
    And the deployer is never asked to roll back
    Because nothing on the host was activated (ADR-071)

  Scenario: a failed rollback marks the host failed
    Given a host in `RollbackTriggered`
    When the rollback step reports failure
    Then the host transitions to `Failed`
    And the outcome is typed `NodError::deployment`

  Scenario: a host cannot jump from an active stage to a terminal state
    When the pipeline tries to roll back a host that never started switching
    Then the transition is rejected
```

---

## Feature: Plan Preview and Dry-Run

```gherkin
@pipeline-plan @dry-run
Feature: Plan preview resolves declared closures and reports diffs without building or activating

  Scenario: generating a plan does not build or touch the live system
    Given a set of target hosts
    When `GeneratePlanUseCase` resolves each toplevel closure without building
    Then each target records its declared and `new_closure`
    And no `build_toplevel` or `realize_closures` call is made
    And no `deploy_and_activate` call is made

  Scenario: the plan carries deterministic source, build, distribution and wave fields
    Given a source snapshot, targets and build pool candidates
    When the GitOps plan is assembled
    Then it carries source revision/path, normalized scope, sorted targets, ordered build
      candidates/groups, ordered distribution trust sources, rollout waves, authority and
      a canonical `sha256:` `plan_hash`
    And reordering unordered host collections leaves `plan_hash` unchanged while any changed
      source, closure, candidate, distribution or rollout option changes it

  Scenario: dry-run deployment short-circuits before build and activation
    Given a `nod switch --dry-run` invocation
    When the fleet use case runs with `dry_run` set
    Then no build or switch command reaches any evaluator or deployer
    And the plan is returned with every target staged
```

---

## Feature: Rollback Execution

```gherkin
@pipeline @rollback
Feature: `nod rollback` reverts a host to its previous generation

  Scenario: rollback dispatches through the resolved deployer
    Given a host that has no prior successful deployment
    When the rollback use case runs
    Then the resolved deployer for the target receives `rollback`
    And any failure returns a deployment typed error

  Scenario: a named host rollback targets exactly one host
    Given the CLI `nod rollback <host>`
    When the command resolves the target
    Then exactly the named host receives the rollback dispatch
```

---

## Feature: Fleet Concurrency Control

```gherkin
@fleet @concurrency
Feature: The fleet use case bounds in-flight hosts and applies a rollout strategy

  Scenario: All runs every host once
    Given a fleet use case with default options `All`
    When it runs `Deploy` over a fleet of 6 hosts
    Then every host has exactly one outcome
    And the total host deployments is 6

  Scenario: Canary verifies one host before the rest
    Given an `All-remaining` canary rollout of 6 hosts
    When the fleet use case runs
    Then the first host shades alone in its own wave
    And the remaining hosts deploy only after the canary outcome is observed

  Scenario: Batch rolls out fixed-size waves
    Given a `Batch` strategy with batch size 2 and 6 hosts
    When the fleet use case runs
    Then hosts deploy in three waves of two
    And a wave does not start until the previous wave completes

  Scenario: the semaphore bounds in-flight hosts
    Given a concurrency budget of topologically `--concurrency 2`
    When 6 hosts deploy under strategy `All`
    Then never more than 2 hosts are in flight at one instant

  Scenario: the build phase realizes the drift set before the first wave
    Given 3 drifted hosts whose closures inspection already resolved
    When the fleet use case runs a switch
    Then all 3 closures are realized before the first activation wave
    And no closure is evaluated a second time

  Scenario: one realization per builder group
    Given 3 drifted hosts that share one configured builder
    When the build phase runs
    Then exactly one realization invocation is made for that group
    And it receives all 3 derivations together

  Scenario: build groups fan out across a pool with ordered fallbacks
    Given a build pool with two eligible builders and 4 drifted targets
    When placement is resolved
    Then targets are balanced deterministically across the pool primaries
    And every group carries the full ordered candidate list including fallbacks
    And at most `build_max_parallel` builder groups run concurrently

  Scenario: a failed builder retries only its failed targets on the next candidate
    Given a group whose primary builder fails one target
    When the build phase retries the failed target on the next candidate
    Then the realized sibling target is not rebuilt
    And the retried target succeeds without activating on the failed builder

  Scenario: a remote builder result is verified before distribution
    Given a remote builder returning a closure, provenance and store_closure
      (StoreClosureRef: root, closure_digest, source_node_id, source_ticket)
    When the executor verifies the result
    Then the closure path must equal the plan's declared output path
    And the builder node identity and closure source_node_id must match the
      candidate
    And the closure digest must be valid (64-hex BLAKE3)
    And a missing store closure reference or source ticket fails that target
      before activation (source_ticket is public addressing metadata, not a
      secret)
    And a local/self closure is verified through a bound store-distribution
      service (unbound runtime fails capability.precondition); a remote
      self-built target is verified on the target

  Scenario: distribution chooses the trusted source path before activation
    Given a realized closure with builder provenance
    When the target trusts the builder node id in [store.trust].trusted_nodes
    Then the target pulls the store closure directly from the builder store
    And when only the executor trusts the builder the executor pulls the store
      closure and serves it to the target
    And optional trusted earlier-wave store peers are appended as deterministic
      fallback candidates
    And when no trust path exists the target fails with a typed capability trust error

  Scenario: fail-fast aborts before activation on a build failure
    Given a `fail_fast` run where one target's build fails
    When the build phase completes
    Then no host is activated
    And the run summary is `aborted`
```

---

## Feature: Pull-executed targets and rollout persistence

```gherkin
@pipeline @pull-permit
Feature: Pull targets execute signed permits locally and report through polling

  Scenario: coordinator sends a permit and completes only after closure and health
    Given a pull-enabled target in the fleet plan
    When the coordinator executes the target
    Then it signs a permit with plan hash, expected closure digest, store
      sources, authority epoch and monotonic sequence
    And it sends the permit over gitops-permit-v2 and waits for an acknowledged queue
    And it polls exec.status gitops_pull and current_closure (for switch) plus exec.health
    And the target completes only when the expected closure matches and health is healthy

  Scenario: activation or health failure rolls back through a rollback permit
    Given auto-rollback is enabled for a pull target
    When the target reports activation or health failure after activation
    Then the coordinator sends a rollback permit with the next sequence,
      populated from stored host current_closure/current_closure_digest/
      current_store_sources provenance
    And older rollout state without provenance leaves closure/digest/sources
      empty and the target skips the optional preflight
    And the target executes local rollback and health verification

  Scenario: pre-activation failure and offline target never roll back or fake success
    Given a pull target is offline or its permit fails before activation
    When the coordinator executes it
    Then the host ends Failed without a rollback permit
    And a later cycle retries it with a new authority epoch and monotonic sequence

  Scenario: pull target store sources follow trust fallback order
    Given a built closure with provenance
    When pull store sources and expected closure digest are prepared
    Then a trusted builder direct store source is first
    And an executor pull-and-serve store source is an ordered fallback when
      both executor and target trust permit it
    And optional trusted earlier-wave store sources are appended when available
    And no permitted source fails typed before activation

  Scenario: target policy denies the permit signer before activation
    Given the target local policy denies store_pull for actor node:<control-id>
    When the worker processes an accepted permit
    Then it records a failed result at stage policy with policy.denied
    And no activation occurs
```

---

## Feature: Persistent rollout resume and plan refusal

```gherkin
@pipeline @rollout-state
Feature: GitOps rollout state survives restart without mixing plans

  Scenario: matching interrupted rollout resumes from persisted state
    Given a saved incomplete rollout with one host Deployed and one Pending
    When the same revision and semantically matching plan is recomputed
    Then RolloutResumed is emitted
    And the completed host is skipped
    And persisted successful build results are reused
    And every saved host freshly observed at its target closure is settled
      with current/target closure, cleared detail and fresh health (including
      when no changed hosts remain and all hosts already match)
    And remaining hosts deploy and the rollout completes and the verified
      marker is set immediately once every selected host is healthy

  Scenario: changed plan aborts instead of mixing revisions
    Given a saved incomplete rollout
    When the recomputed plan differs semantically
    Then RolloutReset with code gitops.plan_changed is emitted
    And the saved state is marked aborted
    And the operation returns typed gitops.plan_changed

  Scenario: corrupt state is reset
    Given an unreadable or inconsistent rollout state document
    When a new rollout begins
    Then RolloutReset with code gitops.rollout_state_invalid is emitted
    And the store is reset and the cycle continues
```

---

## Feature: Fleet Error Modes

```gherkin
@pipeline @fleet @error-mode
Feature: Fail-fast and continue-on-error govern the whole run

  Scenario: fail-fast aborts after the first failure
    Given a `fail_fast` run over 3 hosts
    When the first host fails verification
    Then no later wave starts
    And the run summary is `aborted`

  Scenario: continue-on-error isolates a failing host
    Given a `--continue-on-error` run over 3 hosts
    When the first host fails verification
    Then the failed host is marked degraded
    And the remaining hosts still deploy

  Scenario: auto-rollback restores a failed host
    Given a `--auto-rollback` switch failure
    When the host's switch step fails
    Then the resolved deployer is asked to `rollback`
    And the host ends `RolledBack` or `Failed`
```

---

> **Conventions:** each `Feature` maps to a cluster of fixtures. The state-machine
> transitions live in `application/pipeline/state_machine.rs`; fleet policy in
> `application/use_cases/deploy_fleet.rs` + `domain/plan.rs`; rollback is issued
> through the `DeployerPort::rollback` seam already resolved for that host.