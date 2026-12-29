# nod — GitOps 2.0 Model, Optional Workers, Configuration and Deterministic Plan Specification

> Gherkin feature specification for ADR-075 and ADR-076
> (`../adr/075-unified-runtime-optional-gitops-workers.md`,
> `../adr/076-deterministic-gitops-plan-and-hash.md`). It defines the unified
> node runtime with optional GitOps/integration/pull workers, strict `[gitops]`
> configuration and module split, ownership derivation, status/control
> semantics, and the deterministic `GitOpsPlan`/source pinning/plan hash.
> Builder placement/distribution is in
> [gitops-builder-placement-and-distribution.spec.md](gitops-builder-placement-and-distribution.spec.md),
> rollout state/federation in
> [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md)
> and pull permits in
> [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md). Ownership
> overlap details remain normative in
> [daemon-ownership.spec.md](daemon-ownership.spec.md); runtime control details
> remain in [daemon-control.spec.md](daemon-control.spec.md).

---

## Feature: Node runtime default with optional workers

```gherkin
@gitops @runtime @workers @adr-075
Feature: `nod daemon` runs the node runtime and optional workers independently

  Scenario: runtime-only daemon needs no GitOps config or flake
    Given a strict node config with no `[gitops]` scope, no pull and no
      integration reconciliation
    When `nod daemon` starts with no flake path
    Then it prepares the state layout and control socket
    And it does not acquire the GitOps writer lock (`shared/sync.lock`)
    And it does not run ownership preflight, local self-check or gate/sweep
      scheduling
    And it starts configured transports, core store-path distribution when
      enabled, artifacts, cache and node protocol
    And it sets lifecycle `running`, emits `daemon_started` and serves
      status/metrics/events/control
    And `workers.gitops`, `workers.integrations` and `workers.pull` are false

  Scenario: GitOps worker is enabled by a node-config or CLI scope
    Given `[gitops]` declares a non-empty scope (`targets`, `all`, `tag` or
      `role`), or the CLI supplies a sync scope
    When `nod daemon` starts
    Then it acquires the runtime lock and the GitOps writer lock
    And it requires a flake path from `--flake` or `gitops.flake_path`
    And it runs ownership preflight and the local self-check before
      transports/protocol start
    And it fails closed when no flake path is available
    And `workers.gitops` is true

  Scenario: pull-only daemon runs the permit worker without GitOps scope
    Given `[gitops.pull] enabled = true`, `[authority]` and required
      capabilities/capabilities set
    And no GitOps scope
    When the daemon starts
    Then it runs without flake path, GitOps lock or ownership preflight
    And `workers.pull` is true and `workers.gitops` is false
    And the pull worker drains queued permits through the local capability
      handler

  Scenario: integration-only daemon starts without GitOps
    Given `[integrations].reconcile = true` or `--reconcile-integrations`
    And a flake path or `--config` declaration file
    And no GitOps scope
    When the daemon starts
    Then no GitOps worker/lock/ownership preflight runs
    And integration entries are loaded and scheduled
    And `workers.integrations` is true
    And a control `trigger` starts an integration pass
    And a `reload` reloads integrations/policy

  Scenario: integrations or GitOps without a required path fail closed
    Given integration reconciliation is enabled with neither flake path nor
      `--config`
    When the daemon starts
    Then startup fails with a configuration error naming the missing path
    Given a GitOps worker is enabled with no flake path
    Then startup fails with a configuration error naming the flake path

  Scenario: runtime and GitOps locks are independent
    Given a running runtime-only daemon holds `shared/runtime.lock`
    When `nod sync --once` acquires `shared/sync.lock`
    Then the one-shot sync runs
    Given a second `nod daemon` targets the same state dir/identity/socket
    Then startup is refused by the runtime lock
    And two GitOps writers on the same state dir are refused by the sync lock

  Scenario: trigger, pause, resume, reload and drain with optional workers
    Given a runtime-only daemon with no worker
    When `daemon_trigger` is called
    Then it returns `invalid_input`
    Given a GitOps daemon is idle
    When `daemon_trigger` is called
    Then a manual sweep starts (outcome `started`)
    Given an activity is running
    Then `daemon_trigger` queues one coalesced pending trigger (outcome
      `queued`)
    Given the daemon is paused
    Then `daemon_trigger` fails `daemon.paused` and provider schedules do not
      start
    And pause/resume do not revoke pull permits (their own authority/expiry/
      policy applies)
    When `reload` runs while idle
    Then integrations/policy reload fail-closed and the result reports the
      provider count
    When `reload` runs while an activity is active
    Then it fails `daemon.busy`
    And runtime/scope/identity/transport changes require a restart
    When `drain` or SIGTERM/SIGINT arrives
    Then the active activity finishes, workers stop, the socket is removed and
      locks are released before exit 0
```

---

## Feature: Strict `[gitops]` configuration and validation

```gherkin
@gitops @config @adr-075
Feature: GitOps node configuration is strict and normalized

  Scenario: defaults
    Then `[gitops]` defaults are `remote = "origin"`, `branch = "main"`,
      `interval_secs = 60`, `gate_interval_secs = 15`,
      `offline_backoff_secs = 60`, `offline_backoff_max_secs = 1800`,
      `gone_after_secs = 86400` (status label/probe memory only; never a
      verification waiver, ADR-090), `jitter_percent = 10`, `strategy = "batch"`,
      `batch_size = 1`, `concurrency = 4`, `fail_fast = false`,
      `auto_rollback = true`, `canary_hold_secs = 0`,
      `require_canary_healthy = false`, `allow_downgrade = false`,
      `require_signature = false`, `last_hosts = []`, empty scope,
      `build.pool = []`, `build.allow_self_build = true`,
      `build.allow_local_fallback = true`, `build.max_parallel = 4`,
      `build.distributed = "off"`, `build.verification = "trusted-builder"`,
      `pull.enabled = false`, `pull.actions = ["switch"]`

  Scenario: scope normalization and validation
    Given `targets = ["all"]`
    Then the normalized scope is `all: true` with an empty target list
    Given `all = true` and non-empty `targets`
    Then config validation fails (`gitops.all and gitops.targets are mutually exclusive`)
    Given `targets = ["all", "web-01"]`
    Then config validation fails
    Given duplicate target entries, an empty target name, invalid tag/role or
      `targets` containing empty strings
    Then config validation fails
    Given only `tag = "prod"` or only `role = "server"` (with no targets/all)
    Then the scope is valid over all discovered hosts with that filter
    And scope equality/overlap comparisons use the normalized scope

  Scenario: bounds
    Then `interval_secs` must be >= 15, `gate_interval_secs` is 0 or >= 5,
      `offline_backoff_secs` >= 1, `offline_backoff_max_secs` >= initial,
      `jitter_percent` 0..=50, `batch_size` >= 1, `concurrency` >= 1,
      `build.max_parallel` >= 1
    And invalid values fail config parsing

  Scenario: build and pull validation
    Then `build.pool` selectors are exact hosts, `tag:<tag>`, `role:<role>`,
      `local` or `target`; globs, empty selector values and duplicates fail
    And `build.distributed` is `off|auto|required` and `build.verification`
      is `trusted-builder|content-addressed|rebuild-verify`
    And non-default verification with `distributed = "off"` fails validation
    And `distributed = "auto"|"required"` requires non-empty `[build].adapters`
      and a runtime adapter registry at plan/apply
    And `pull.actions` must be non-empty, unique and a subset of
      `switch|test|boot|rollback`
    And `[gitops]` with neither a scope nor `pull.enabled = true` fails with
      a configuration error

  Scenario: capability and pull requirements
    Given a GitOps scope or `pull.enabled = true`
    When `desired.gitops` is missing from `[capabilities].enabled`
    Then config validation fails naming `desired.gitops`
    Given `pull.enabled = true`
    Then `[authority]` is required
    And node identity and `[transport.iroh] enabled = true` are required
    And `store.pull`, `exec.health` and `exec.status` are required
    And `exec.activate` is required when any action other than `rollback` is
      allowed
    And `exec.rollback` is required when `rollback` is allowed
    And `[artifacts] enabled = true` is NOT required (store trust uses
      `[store.trust]`)
    And any missing requirement fails config validation

  Scenario: node-config defaults overlay CLI overrides
    Given `NOD_NODE_CONFIG`/`--node-config` selects a file with `[gitops]`
      defaults
    When `nod sync`/`nod daemon` runs with explicit CLI sync flags
    Then explicit scope flags replace the node-config scope
    And other supplied CLI flags override `[gitops]` values
    And unset CLI flags fall back to node config and then compiled defaults
    And `--node-config` defaults to `NOD_NODE_CONFIG`, else
      `/etc/nod/node.toml` when present, else defaults
    And `nod sync`/`nod daemon`/`nod sync status`/`nod sync pull-status` accept
      `--node-config`; `nod sync --builder` overrides build placement for that
      invocation
```

---

## Feature: NixOS module split

```gherkin
@gitops @module @adr-075
Feature: The module renders runtime options in `nod.daemon` and GitOps config in node.gitops

  Scenario: runtime-only host
    Given `options.nod.daemon.enable = true` and `package` set
    And no `options.nod.node.gitops`
    When the module is evaluated
    Then `package` is the only required daemon option and no flake path is
      required
    And `/etc/nod/node.toml` is rendered without `gitops` and without
      `desired.gitops`
    And `systemd.services.nod-daemon` ExecStart contains `daemon
      --node-config /etc/nod/node.toml`, `--socket`, `--state-dir` and optional
      `--flake`/`--config`/`--policy`/`--event-notify`/extraArgs
    And ExecStart contains no GitOps sync/selection flags or
      `--reconcile-integrations`
    And WorkingDirectory is omitted when `daemon.flakePath` is null
    And the unit path contains bash, coreutils, gawk, git and nix (no SSH)

  Scenario: GitOps controller host
    Given `options.nod.node.gitops` configures remote/branch/flakePath/cadence/
      scope/strategy/rollout/build/pull fields
    When the module renders `/etc/nod/node.toml`
    Then the `[gitops]` section matches `NodeConfig.gitops` 1:1 (snake_case)
    And `desired.gitops` is appended to rendered capabilities
    And a GitOps scope requires `node.gitops.flakePath` or `daemon.flakePath`
    And the unit ExecStart still carries no GitOps flags

  Scenario: integration loop and pull target
    Given `options.nod.node.integrations.reconcile = true`
    When neither `daemon.flakePath` nor `daemon.configFile` is set
    Then module evaluation fails an assertion
    Given `options.nod.node.gitops.pull.enabled = true` without
      `options.nod.node.authority`
    Then module evaluation fails an assertion
    Given `options.nod.node.gitops` has neither a scope nor enabled pull
    Then module evaluation fails an assertion
    Given `daemon.stateDir` differs from `node.state.root`
    Then module evaluation fails an assertion
    Given `daemon.enable = true` with `package = null`
    Then module evaluation fails an assertion naming `package`

  Scenario: endpoint metadata and policy installation
    Given `options.nod.daemon` configures enable and socket
    Then `config.nod.daemon` carries enable and socket; GitOps scope lives
      under `options.nod.node.gitops`
    And `/etc/nod/policy.toml` is installed (0644) when `daemon.policyFile`
      differs from that path
    And `/etc/nod/node.toml` is installed 0644
    And state dirs tmpfiles are `0750`/`0700`/`2770` and UMask is `0007`
```

---

## Feature: Ownership derived from `node.gitops`

```gherkin
@gitops @ownership @adr-075 @adr-078
Feature: Only declared GitOps scopes participate in ownership

  Scenario: declarations project runtime endpoints and optional node.gitops scope
    Given discovered hosts with runtime daemon enable/socket and optional
      `node.gitops` scopes
    Then `daemon_ownership.daemons` lists every host sorted by host name with
      host, enable, socket, optional normalized scope and is_self
    And runtime-only/builder/pull hosts have no scope
    And `conflicts` lists conservative pairwise overlaps among enabled GitOps
      declarations only

  Scenario: preflight only for a GitOps worker
    Given a runtime-only, pull-only or integration-only daemon
    When it starts
    Then ownership preflight is skipped

  Scenario: self declaration must match for a GitOps worker
    Given the self host declares `node.gitops` scope A
    And the runtime actual scope is B
    When the GitOps worker starts
    Then startup fails refused with `ownership.scope_mismatch` (exit 3) and no
      conflicting-host details
    Given the self host has no `node.gitops` scope
    When a GitOps worker starts with scope B
    Then startup fails `ownership.scope_mismatch`

  Scenario: overlapping declared GitOps scopes are refused
    Given another enabled host declares a `node.gitops` scope that may overlap
    When the GitOps worker starts
    Then startup fails `ownership.overlap` with sorted conflicting host names
    And startup emits `daemon_stopped`, not `daemon_started`, flushes the
      journal, removes the socket and releases locks
    Given enabled declarations have provably disjoint exact targets or
      disjoint tag/role values
    Then preflight passes
    And `daemon_fleet_status` live warnings consider only daemons with
      repo/branch/scope
```

---

## Feature: Deterministic GitOps plan and source pinning

```gherkin
@gitops @plan @adr-076
Feature: Previews produce one deterministic plan with a canonical hash

  Scenario: source snapshot resolution
    Given `nix flake metadata --json` reports path, locked rev/narHash
    When the evaluator resolves the source snapshot
    Then `source_path` is the `/nix/store/...` path and `pinned` is true
    And `revision` is locked rev, else dirtyRevision/locked dirtyRev, else
      revision, else the deterministic fallback
    And `digest` is the locked narHash
    Given metadata reports no store path or metadata/tooling is unavailable
    Then the snapshot falls back to the checkout path with `pinned: false`
    Given a path flake has no Git revision
    Then the fallback revision is `unpinned:<narHash>` (or
      `unpinned:<locked path>`, or `unpinned:<checkout path>`) and is non-empty

  Scenario: plan contents
    Then the `GitOpsPlan` carries schema_version 2, action, revision, source
      (remote/branch/revision/source_path/digest/pinned), normalized scope,
      sorted targets (closure_attr, declared drv/out, current/target closure,
      drifted, status, detail, execution capability|pull, wave, depends_on,
      ordered candidates), build_groups, distribution, waves, authority,
      optional `distributed_build` and `plan_hash`
    And each build candidate records kind, optional host, pinned node_id,
      local flag and selector
    And each distribution entry records target closure, builder/builder node
      id and ordered sources with kinds (`target_existing`, `local_existing`,
      `executor_serve`, `builder_store`, `executor_pull_from_builder` and
      optional deterministic `earlier_wave_store`), node ids and required
      trust under `[store.trust].trusted_nodes`
    And waves record strategy, batch size, concurrency, fail-fast,
      auto-rollback, canary host/hold/health, last_hosts and ordered waves
    And when `build.distributed` is `auto|required`, `distributed_build`
      records mode, verification and sorted per-target entries with host,
      closure_attr, status `distributed|fallback`, full `BuildPlan` when
      distributed or bounded fallback reason when fallback
    And `distributed_build` is omitted from serialization when distributed
      build is `off`, keeping the `off` plan/hash unchanged

  Scenario: normalization and canonical hash
    When the plan is normalized and hashed
    Then `scope.targets`, targets, depends_on lists, group targets, groups
      (by primary key then targets), distribution (by host) and last_hosts are
      sorted/deduplicated deterministically
    And `scope.targets` is cleared when `scope.all` is true
    And wave host order is preserved (deduplicated only)
    And candidate order is preserved
    And `plan_hash` is `sha256:<hex>` over canonical JSON of the normalized
      plan with `plan_hash` cleared
    And reordering unordered host collections leaves the hash unchanged
    And changing source/revision/digest, target closure, candidates,
      distribution (including store source kinds/earlier-wave candidates),
      scope, waves/rollout options, authority or action changes the hash
    And existing schema-version-1 plan hashes/approvals are invalid
      (`plan.mismatch` until re-planned/re-approved)
    And when distributed build is enabled, changing the embedded
      `distributed_build` mode/verification/target plans or fallback decision
      changes the GitOps plan hash and invalidates approvals
    And `verify_hash` rejects a tampered plan

  Scenario: shared outputs and approvals
    When `nod plan` (`fleet_plan`) or `nod sync --plan`/`--dry-run` runs
    Then it resolves closures without building or activating
    And `fleet_plan` returns `plan_hash` and `gitops_plan`
    And `sync_plan`/`sync_apply` reports carry `plan_hash` and `gitops_plan`
    And human output prints build groups/candidates, distribution, waves and
      the plan hash; `--json` emits the full plan
    And `nod switch`/`deploy_apply` and `sync_apply` verify the supplied
      GitOps `plan_hash` before any build/transfer/activation
    And a mismatch returns `plan.mismatch`; a missing required plan returns
      `plan.required`
    And a preview does not integrate a behind checkout, mutate state or run
      notify hooks
    And plan assembly is deterministic across preview runs
```

---

## Feature: CLI, catalog and daemon status surface

```gherkin
@gitops @cli @daemon @adr-075 @adr-076
Feature: GitOps 2.0 state is discoverable through CLI, control and MCP

  Scenario: node and daemon options
    Then `nod daemon` accepts `--node-config`, optional `--flake`,
      `--reconcile-integrations`, `--config`, sync flags, `--socket` and
      `--event-notify`
    And `nod sync` accepts `--node-config`, `--plan`, `--dry-run`, `--once`,
      `--builder` and sync/scope/rollout flags
    And `nod sync status` accepts `--node-config`, scope, `--drift` and
      `--offline`
    And `nod sync pull-status` reads the local target queue/result
    And `nod build` accepts target selection plus `--plan`, `--status`,
      `--cancel`/`--campaign`, `--distributed`, `--verification`,
      `--node-config`, `--adapter`, `--pool`, `--approval-id` and `--reason`
      (build plan/status/cancel map to catalog `build_plan`/`build_status`/
      `build_cancel`; see `distributed-build-core.spec.md`)

  Scenario: daemon snapshot and metrics surfaces
    When `nod daemon status` reads a snapshot
    Then it carries optional `schedule`, `scope`, `repo`, `branch`,
      `flake_path`, `last_cycle`, `last_gate`, plus `workers`, `rollout`
      summary and optional `pull` worker snapshot
    And JSON `metrics` includes cycle/host/provider/gate/event counters,
      `last_cycle_duration_ms`, `uptime_secs`, permit counters
      (`permits_sent`, `permits_accepted`, `permits_rejected`,
      `permits_executed`, `permits_failed`) and rollout counters
      (`rollout_resumes`, `rollout_resets`)
    And Prometheus text exposes all `RuntimeMetrics` counters as
      `nod_*_total` counters (including permit and rollout counters) and the
      `nod_last_cycle_duration_ms`/`nod_uptime_seconds` gauges

  Scenario: GitOps errors are typed refusals
    Then GitOps errors use kind `refused` (exit 3) with stable `gitops.*`
      codes including `gitops.plan_changed`,
      `gitops.rollout_state_invalid`, `gitops.cross_scope_dependency`,
      `gitops.pull_state_invalid`, `gitops.permit_*` and `gitops.pull_*`
    And no error text is required to branch; clients branch on `kind`, `code`
      and `retryable`
```
