# nod — Daemon Ownership Specification

> Gherkin feature specification for ADR-052
> (`../adr/052-enforceable-daemon-ownership.md`): declared daemon scopes,
> conservative overlap detection, startup preflight, the `daemon_ownership`
> operation and live fleet warnings. Scenarios are observable against pure
> domain functions, an in-process runtime with mock ports and the CLI; no real
> Nix/SSH/systemd is required.

---

## Feature: Declared scopes and conservative overlap

```gherkin
@ownership @scope @adr-052
Feature: Daemon scopes are compared conservatively

  Scenario: all overlaps any scope
    Given a scope with `all: true`
    Then it overlaps every other scope
    And every other scope overlaps it

  Scenario: exact target literals are disjoint
    Given one scope targeting exact host `web-01`
    And another scope targeting exact host `db-01`
    Then they do not overlap

  Scenario: globs overlap conservatively
    Given a scope targeting `web-*`
    And another scope targeting `db-*`
    Then they conservatively overlap
    And a literal `web-01` overlaps `web-0?`
    And an empty target list imposes no target restriction

  Scenario: tag and role conflicts rule out overlap only when both specify values
    Given two scopes with different explicit tags
    Then they do not overlap
    Given one scope has no tag and the other has a tag
    Then they may overlap
    And different explicit roles do not overlap

  Scenario: scope equality treats targets as an unordered set
    Given the same fields with target lists in different order
    Then `scope_equals` is true
    And a different target, tag, role or `all` value is false
```

---

## Feature: Startup preflight

```gherkin
@ownership @daemon @startup @adr-052
Feature: A daemon refuses to start with a mismatched or overlapping scope

  Scenario: preflight runs during startup before running
    Given valid daemon options and an acquired sync lock
    When the control socket is bound and served with lifecycle `starting`
    Then the ownership preflight runs before the local self-check and provider loading
    And the daemon becomes `running` only when preflight passes

  Scenario: a self-declared scope mismatch is refused
    Given the self host declares its daemon enabled with scope A
    And the runtime actual scope is B
    When the daemon starts
    Then startup fails with a refused error
    And the code is `ownership.scope_mismatch`
    And no conflicting-host details are attached
    And the exit code is 3

  Scenario: an overlapping declared daemon is refused
    Given another enabled declared daemon whose scope may overlap the runtime scope
    When the daemon starts
    Then startup fails with a refused error
    And the code is `ownership.overlap`
    And details list the sorted conflicting hosts
    And the exit code is 3

  Scenario: overlap is checked even when the self host is not declared
    Given the self host has no enabled daemon declaration
    And another enabled declaration may overlap the runtime scope
    When the daemon starts
    Then startup fails with `ownership.overlap`

  Scenario: disabled declarations and disjoint scopes do not block startup
    Given a disabled daemon declaration overlapping the runtime scope
    And an enabled daemon declaration with a provably disjoint exact target
    When the daemon starts
    Then preflight passes

  Scenario: a refused startup cleans up
    When ownership preflight fails
    Then `daemon_stopped` is emitted
    And `daemon_started` is not emitted
    And the journal is flushed
    And the control socket is removed
    And the sync lock is released

  Scenario: discovery failure fails closed
    Given fleet discovery fails during preflight
    When the daemon starts
    Then startup fails with a configuration error naming the ownership preflight
    And the daemon does not start
```

---

## Feature: `daemon_ownership` operation

```gherkin
@ownership @operation @adr-052
Feature: The catalog reports declared daemons and conflicts

  Scenario: daemon_ownership has read-only catalog metadata
    Given the catalog entry `daemon_ownership`
    Then its effect is `read_only`
    And its scope is `none`
    And its idempotency is `pure`
    And its open_world is true
    And its mcp_exposed is true
    And its streaming_events is false

  Scenario: daemon_ownership lists declarations and pairwise conflicts
    Given discovered hosts with enabled and disabled daemon declarations
    When `daemon_ownership` runs with `{}`
    Then `daemons` lists every host sorted by host name
    And each entry has host, enable, socket, scope and is_self
    And `conflicts` contains pairwise conflicts among enabled declarations only
    And each conflict names its host pair and a reason

  Scenario: the CLI renders the ownership report
    When `nod daemon ownership --json` runs
    Then stdout is an envelope with operation `daemon_ownership`
    And human `nod daemon ownership` renders the declarations and conflicts
```

---

## Feature: Config and live warnings

```gherkin
@ownership @config @adr-052
Feature: Declared scope round-trips and live daemons still warn

  Scenario: module scope options round-trip into NodConfig.daemon
    Given `options.nod.daemon` sets enable, socket, targets, all, tag and role
    When the host metadata is evaluated and deserialized
    Then `NodConfig.daemon` carries the same scope
    And `DaemonEndpointConfig::scope()` produces the matching ScopeSummary

  Scenario: daemon_fleet_status warns about live overlapping daemons
    Given two answering daemons with the same repo and branch
    And their reported scopes overlap
    When `daemon_fleet_status` runs
    Then `warnings` names both hosts and the overlapping scope condition
    And a different repo or branch does not warn
    And disjoint scopes on the same repo and branch do not warn
```
