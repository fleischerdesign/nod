# nod — Daemon Ownership Specification

> Gherkin feature specification for ADR-052
> (`../adr/052-enforceable-daemon-ownership.md`), refined by ADR-050/075/078:
> declared GitOps scopes in `node.gitops`, conservative overlap detection,
> startup preflight only for a GitOps worker, the `daemon_ownership` operation
> and live fleet warnings. Scenarios are observable against pure domain
> functions, an in-process runtime with mock ports and the CLI; no real
> Nix/systemd is required.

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
    Given valid daemon options and an acquired runtime lock (plus GitOps lock
      for a GitOps worker)
    When the control socket is bound and served with lifecycle `starting`
    Then the ownership preflight runs before the local self-check and provider loading
    And the daemon becomes `running` only when preflight passes

  Scenario: preflight runs only for a GitOps worker
    Given the runtime has no GitOps worker scope
    When the daemon starts
    Then ownership preflight, self-check and the GitOps lock are skipped

  Scenario: a self-declared GitOps scope mismatch is refused
    Given the self host declares `node.gitops` scope A
    And the runtime actual scope is B
    When the GitOps worker starts
    Then startup fails with a refused error
    And the code is `ownership.scope_mismatch`
    And no conflicting-host details are attached
    And the exit code is 3

  Scenario: an undeclared self host is refused for a GitOps worker
    Given the self host has no `node.gitops` scope
    When a GitOps worker starts with scope B
    Then startup fails with `ownership.scope_mismatch`

  Scenario: an overlapping declared GitOps worker is refused
    Given another enabled host declares a `node.gitops` scope that may overlap
    When the GitOps worker starts
    Then startup fails with `ownership.overlap`
    And details list the sorted conflicting hosts
    And the exit code is 3

  Scenario: runtime-only hosts and disabled declarations do not block startup
    Given a runtime-only host has no `node.gitops` scope
    And a disabled daemon declaration overlaps the runtime scope
    And an enabled declaration has a provably disjoint exact target
    When the GitOps worker starts
    Then preflight passes

  Scenario: a refused startup cleans up
    When ownership preflight fails
    Then `daemon_stopped` is emitted
    And `daemon_started` is not emitted
    And the journal is flushed
    And the control socket is removed
    And the runtime/GitOps locks are released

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
    Given discovered hosts with runtime endpoints and optional `node.gitops` scopes
    When `daemon_ownership` runs with `{}`
    Then `daemons` lists every host sorted by host name
    And each entry has host, enable, socket, optional scope and is_self
    And runtime-only hosts have no scope
    And `conflicts` contains pairwise conflicts among enabled GitOps
      declarations only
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

  Scenario: gitops scope round-trips into NodeConfig and daemon_ownership
    Given `options.nod.node.gitops` sets a scope (targets/all/tag/role)
    When the host metadata is evaluated and deserialized
    Then `NodeConfig.gitops` carries the same scope normalized (targets sorted;
      `targets=["all"]` becomes `all=true`)
    And `DeclaredDaemon::from_host` projects that scope
    And `options.nod.daemon` carries only runtime endpoint metadata (enable,
      socket)

  Scenario: daemon_fleet_status warns about live overlapping GitOps daemons
    Given two answering daemons with the same repo and branch and reported
      GitOps scopes that overlap
    When `daemon_fleet_status` runs
    Then `warnings` names both hosts and the overlapping scope condition
    And a different repo or branch does not warn
    And disjoint scopes on the same repo and branch do not warn
    And runtime-only daemons without repo/scope do not warn
```
