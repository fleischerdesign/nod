# nod — Rollout Gates, Maintenance Windows and Canary Specification

> Gherkin feature specification for ADR-054
> (`../adr/054-rollout-gates-maintenance-windows-and-canary.md`): policy
> windows enforced on operations and daemon scheduling, canary promotion
> gates, policy constraint combination, sync failure mapping and staged
> promotion. Scenarios are observable with mock deployers/health verdicts and
> an in-process runtime; no real Nix is required.

---

## Feature: Maintenance windows

```gherkin
@rollout @windows @adr-054
Feature: Maintenance windows gate operations and daemon scheduling

  Scenario: an open window allows an operation
    Given a policy rule with a window open at the current time
    When the operation is authorized
    Then it is allowed

  Scenario: a closed window refuses with next_open
    Given a policy rule with a closed window
    When the operation is authorized
    Then it fails with kind `refused`, code `policy.window_closed`
    And retryable is true
    And details contain `next_open`
    And the exit code is 3

  Scenario: next_open is the earliest opening across rule windows
    Given multiple windows in one rule
    When the request time is outside all of them
    Then `next_open` is the earliest future opening

  Scenario: human output includes next_open
    Given a window refusal
    When the CLI renders the error in human mode
    Then stderr includes the next_open timestamp

  Scenario: the daemon defers a closed-window sweep to next_open
    Given a daemon with a policy window closed for `sync_apply`
    When a sweep is due
    Then no sweep starts
    And `cycle_deferred` is emitted with `until` equal to next_open
    And the snapshot's `next_sweep_at` reflects the deferral

  Scenario: the daemon defers a closed-window provider run
    Given a due integration and a policy window closed for `integration_apply`
    When the provider run is due
    Then the run is deferred
    And `cycle_deferred` is emitted
    And the provider's next run reflects the deferral
```

---

## Feature: Canary gate inputs

```gherkin
@rollout @canary @inputs @adr-054
Feature: Callers and policy configure the canary promotion gate

  Scenario: canary gate defaults are zero and false
    Given a deployment or sync without canary options
    Then canary_hold_secs is 0
    And require_canary_healthy is false

  Scenario: machine inputs use concrete fields with serde defaults
    Given `DeployApplyInput` or `SyncRunInput` omits canary fields
    When the input is deserialized
    Then canary_hold_secs defaults to 0
    And require_canary_healthy defaults to false

  Scenario: CLI flags configure the gate
    Given `nod switch`, `test`, `boot`, `sync` or `daemon`
    Then `--canary-hold-secs SECS` and `--require-canary-healthy` are accepted

  Scenario: policy combines as a minimum and additive requirement
    Given policy canary_hold_secs 30 and require_canary_healthy true
    When the caller supplies hold 10 and require_healthy false
    Then the effective hold is 30
    And require_healthy is true
    When the caller supplies hold 60 and require_healthy true
    Then the effective hold is 60
    And require_healthy is true

  Scenario: module renders canary options
    Given `options.nod.node.gitops.canaryHoldSecs = 45`
    And `options.nod.node.gitops.requireCanaryHealthy = true`
    When the module renders `/etc/nod/node.toml`
    Then `[gitops]` carries `canary_hold_secs = 45` and
      `require_canary_healthy = true`
    And the `nod-daemon` ExecStart carries no canary/GitOps sync flags
      (ADR-075)
```

---

## Feature: Canary promotion gate in deployments

```gherkin
@rollout @canary @gate @adr-054
Feature: The canary gate controls promotion to remaining waves

  Scenario: the gate runs after a successful first canary wave
    Given a canary rollout with at least two waves
    When the first wave completes without failure or abort
    Then the gate evaluates the first host of that wave
    And emits `gate_evaluated` with gate `canary`, the run id and the final verdict

  Scenario: a hold sleeps and re-observes health before the verdict
    Given canary_hold_secs > 0
    When the gate runs
    Then it waits the hold duration
    And re-observes the canary via the deployer's health observation
    And emits one `gate_evaluated` after the hold with the final verdict

  Scenario: a failed re-observation is Unverified
    Given the hold re-observation returns an error
    Then the verdict is Unverified with a re-observation failure reason
    And require_canary_healthy treats it as a failed gate

  Scenario Outline: required health accepts only Healthy
    Given require_canary_healthy is true
    And the canary verdict is `<verdict>`
    Then the gate `<result>`

    Examples:
      | verdict            | result |
      | Healthy            | passes |
      | Degraded           | fails  |
      | DegradedPreExisting| fails  |
      | Unverified         | fails  |
      | PendingReboot      | fails  |
      | none recorded      | fails  |

  Scenario: without the health requirement the gate passes
    Given require_canary_healthy is false
    When the gate evaluates a canary
    Then the gate passes
    And the detail still reports the health label when one exists

  Scenario: a failed gate aborts promotion and leaves the canary deployed
    Given the canary gate fails
    Then remaining waves are not started
    And `aborted` is true
    And `abort_reason` is `canary gate failed: <detail>`
    And the canary is not automatically rolled back
    And `deploy_apply` returns a deployment error with the output in details
    And `abort_reason` is `null` when absent in JSON output

  Scenario: a failed first wave skips the gate
    Given the first wave has a failed host
    Then the canary gate is not evaluated
    And existing failure/rollback handling applies
```

---

## Feature: Sync canary gate failure mapping

```gherkin
@rollout @canary @sync @adr-054
Feature: A failed canary gate in a sync cycle stops promotion visibly

  Scenario: sync applies the combined canary options
    Given a sync with strategy canary and policy canary constraints
    When it builds deployment options
    Then the effective hold is the maximum of sync and policy
    And the health requirement is the logical OR of sync and policy

  Scenario: a failed gate marks the cycle failed
    Given a sync canary gate fails
    Then the report has `applied: false`
    And `error` is `canary gate failed: <detail>`
    And the canary host remains reported as Deployed
    And each remaining changed host is reported as Skipped
    And each skipped detail is `not promoted: <reason>`
    And failure backoff is recorded as for a failed cycle

  Scenario: sync gate failure is returned as an operation error
    When `sync_apply` runs and the gate fails
    Then the operation returns a deployment error
    And its details contain the report
```

---

## Feature: Staged promotion composition

```gherkin
@rollout @staged @adr-054
Feature: Staged promotion composes existing mechanisms

  Scenario: dependencies, canary gate and policy form stages
    Given a deployment with `dependsOn` wave ordering
    And a canary promotion gate
    And policy rules for scopes, approvals, plan binding or windows
    Then those mechanisms together express staged promotion
    And no separate environment registry is stored or queried
```
