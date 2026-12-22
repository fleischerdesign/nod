# nod — Performance Instrumentation and Bounded Concurrency Specification

> Gherkin feature specification for ADR-056
> (`../adr/056-performance-instrumentation-and-bounded-parallel-queries.md`):
> optional timing fields, the shared bounded map, parallel fleet query paths,
> deterministic ordering and measured scaling. Scenarios are observable with
> mock ports and atomic counters/barriers; no real Nix/SSH is required.

---

## Feature: Timing instrumentation

```gherkin
@performance @timing @adr-056
Feature: Deployments, cycles and audits carry optional durations

  Scenario: deployment outcomes carry per-host and total duration
    Given a deployment completes
    Then each HostOutcomeDto has `duration_ms`
    And `deployment_finished` has a top-level `duration_ms`
    And both are `null` in JSON when not measured

  Scenario: sync reports carry per-host and phase timings
    Given a reconciliation cycle runs
    Then each SyncHostReport has `duration_ms`
    And the SyncReport has `fetch_ms`, `evaluate_ms`, `deploy_ms` and `total_ms`
    And each is `null` when not measured

  Scenario: sync timings are populated before notify hooks
    Given a sync cycle with notify commands
    When a notify command receives the report
    Then the report includes its measured timings

  Scenario: legacy payloads without timing fields deserialize
    Given a JSON payload omitting duration/timing fields
    When it is deserialized
    Then the missing fields are None

  Scenario: last cycle duration is in runtime metrics
    Given a daemon completes a sweep
    Then `metrics.last_cycle_duration_ms` is set to the measured duration

  Scenario: audit records use per-host duration with fallback
    Given an audit entry for a host with a measured duration
    Then the entry uses that duration
    And when the host duration is absent it falls back to the operation/cycle duration
```

---

## Feature: Shared bounded map

```gherkin
@performance @concurrency @adr-056
Feature: Host queries run concurrently under a shared bound

  Scenario: map_bounded limits in-flight work
    Given 8 items and a limit of 2
    When map_bounded runs
    Then at most 2 futures are in flight at once
    And the result is returned in input order

  Scenario: a zero limit is treated as one
    Given map_bounded is called with limit 0
    Then work runs serially

  Scenario: input order is preserved for out-of-order completion
    Given tasks that complete in reverse order
    When map_bounded returns
    Then the result is in input order

  Scenario: empty input needs no tasks
    When map_bounded is called with an empty vector
    Then it returns an empty vector

  Scenario: default query concurrency is four
    Then `DEFAULT_QUERY_CONCURRENCY` is 4
    And `elapsed_ms` converts elapsed time to u64, saturating at u64::MAX
```

---

## Feature: Parallelized fleet queries

```gherkin
@performance @fleet @adr-056
Feature: Fleet query paths are bounded and deterministic

  Scenario: fleet_status probes reachability concurrently
    Given a fleet of hosts with a slow reachability probe
    When `fleet_status` runs
    Then probes run concurrently up to 4 in flight
    And output host order is preserved
    And a failed probe is reported as offline

  Scenario: fleet_plan builds closures concurrently
    Given a fleet plan with concurrency 2
    When `GeneratePlanUseCase` builds closures
    Then at most 2 builds run in flight
    And more than one build can run concurrently
    And the plan uses the default concurrency 4 when the operation builds it

  Scenario: fleet_diff runs bounded tasks and returns the first input-order error
    Given a fleet diff where multiple hosts fail
    When `fleet_diff` runs
    Then all bounded tasks run
    And the operation returns the error of the first failing host in input order
    And successful hosts remain in input order

  Scenario: fleet_drift keeps per-host errors in order
    Given a fleet drift where one host fails and others succeed
    When `fleet_drift` runs
    Then checks run concurrently up to 4 in flight
    And each row stays in input order
    And the failed host's row has drifted true and an error
    And successful rows keep their closure information

  Scenario: sync and deployment keep their concurrency budgets
    Given a sync cycle with concurrency N
    Then host inspection and deployment run under that budget
    And daemon_fleet_status remains concurrent with deterministic host sorting
```

---

## Feature: Measured scaling

```gherkin
@performance @measurement @adr-056
Feature: Bounded parallel planning scales against a synthetic fleet

  Scenario: eight hosts with 20 ms mock evaluation
    Given a synthetic fleet of 8 hosts and a 20 ms mock evaluation
    When the plan runs sequentially (concurrency 1)
    Then it completes in roughly 160 ms or more (measured 169.143821 ms)
    And max in flight is 1
    When the plan runs with concurrency 4
    Then it completes in roughly 40 ms (measured 42.348653 ms)
    And max in flight is 4
```
