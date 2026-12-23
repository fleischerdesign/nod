# nod — SSH-Free Execution, Capability Routing and Target Lock Specification

> Gherkin feature specification for ADR-067
> (`../adr/067-ssh-free-execution-capability-routing-and-target-lock.md`):
> local node capabilities, optional argv-only `exec.command`, capability
> routing, Git/source handling, target-side deployment lock and removal of SSH
> execution/bootstrap. Scenarios are observable against handlers, the router,
> local deployer tests and VM checks; no SSH daemon or real network is
> required.

---

## Feature: Local node capabilities

```gherkin
@execution @capability @adr-067
Feature: Every node executes local capabilities without SSH

  Scenario: eval/build/status capabilities run locally
    Then `exec.eval` evaluates an expression in a host's flake context
    And `exec.build` builds `system.build.toplevel` with timeout/progress and
      optionally publishes the closure to the artifact service
    And `exec.status` returns status/current closure/info including descriptor
    And `exec.probe` reports reachability
    And `exec.generations` lists local generations
    And `exec.events` reads local event journal pages

  Scenario: activation/rollback/health/reboot run locally
    Then `exec.activate` runs the local deployer action (`switch`/`test`/
      `boot` or `reboot`) with closure and progress
    And `exec.rollback` rolls back the local generation
    And `exec.health` observes local health
    And no remote shell command is invoked

  Scenario: store maintenance via exec.store
    Then `exec.store` supports actions collect_garbage, copy_closure,
      optimize_store and push_cache with typed options/closure
    And unknown actions are configuration errors

  Scenario: Git/source delivery without Git-over-SSH
    Then `git.sync` and `source.import` use local `git` with
      `GIT_ALLOW_PROTOCOL=file:http:https`
    And bundle refs/commit/tree and expected commits are verified
    And dirty destination/worktree is refused with conflict
    And local repository snapshots are checked before build

  Scenario: provider runner capability
    Then `provider.run` supports status/plan/apply/rollback actions
    And it passes provider config/settings and preserves policy/approval/audit

  Scenario: capability availability/version enforcement
    Given a daemon node with enforcement enabled
    When a capability request is not advertised or version mismatches
    Then it fails with `capability.unavailable` or
      `capability.version_mismatch`
    And the operation journal is disabled only for embedded single-shot CLI
```

---

## Feature: Optional `exec.command`

```gherkin
@execution @exec-command @adr-067
Feature: exec.command is an optional argv-only capability

  Scenario: disabled by default
    Given default node configuration
    Then `exec.command` is not advertised/effective
    When the node config enables `[exec.command]` and the capability is
      configured
    Then requests can run an argv vector locally

  Scenario: argv-only execution and result shape
    Given a command argv vector
    When it runs
    Then no shell quoting/PTY/interactive stdin is used
    And stdout/stderr/exit_code/success/duration_ms are returned
    And a per-command timeout applies (configured or default 60s)
    And an empty argv or empty executable is a config error
    And `nod exec` also refuses an empty command or empty host list

  Scenario: policy, approval and audit
    Then `exec.command` is policy evaluated and may require an approval id
    And an argument approval_id is accepted for destructive enforcement
    And execution is recorded as audit operation `command` with actor/chain/
      executor/capability/correlation/detail
    And the capability is CLI-only and never exposed to MCP

  Scenario: CLI `nod exec` leaf
    Then `nod exec [TARGET/GLOB] [--tag] [--role] [--all] [--concurrency]
      [--fail-fast] [--approval-id] -- <argv...>` resolves targets through the
      shared selector
    And the CLI leaf is policy-classified as `cli_exec`
    And per-host execution is bounded by concurrency
    And `--fail-fast` marks remaining hosts skipped with exit code -1
    And transport/policy/approval/capability failures are per-host failures
```

---

## Feature: Capability routing

```gherkin
@execution @routing @adr-067
Feature: The engine routes operations to local or remote node capability executors

  Scenario: local target uses the local executor
    Given a host with is_self = true
    When the router executes a capability request for it
    Then it calls the local capability executor with the request actor chain

  Scenario: remote target requires peer identity/endpoint and expected capability
    Given a remote host without node id/endpoint
    Then routing fails with `transport.unavailable`
    Given declared expected_capabilities not containing the capability
    Then routing fails with `capability.unavailable`
    Otherwise it sends the signed node-protocol operation to the peer
    And returns the typed result/error

  Scenario: deployer operations map to node capabilities
    Then check_reachability -> `exec.probe`
    And current_closure -> `exec.status` kind current_closure
    And deploy_and_activate serves/pulls the closure via `store.serve`/
      `store.pull` when advertised then invokes `exec.activate` and parses the
      health verdict
    And rollback -> `exec.rollback`, observe_health -> `exec.health`,
      reboot -> `exec.activate` action reboot
    And StorePort methods -> `exec.store` actions

  Scenario: builder selection
    Given an explicit remote builder host
    Then the router uses the builder's `exec.build`
    Given a remote target advertising `exec.build`
    Then the target builds its own closure
    Otherwise the local build provider builds and deployment transfers the
      closure through the artifact data plane

  Scenario: no silent downgrade or SSH fallback
    Then missing capability/version/transport errors surface instead of using
      a weaker executor or SSH
```

---

## Feature: Target-side deployment lock

```gherkin
@execution @lock @health @adr-067
Feature: Local activation and rollback are serialized by /run/nod/deploy.lock

  Scenario: lock contention fails busy
    Given a local deployment holds `/run/nod/deploy.lock`
    When a second deployment/rollback targets the same host
    Then it fails with kind `busy`, code `host.busy`, retryable true, exit 4
    And the elevated wrapper maps lock busy exit code to `host.busy`

  Scenario: activation updates generation and invokes switch-to-configuration
    Given a closure with bin/switch-to-configuration
    When switch/test/boot activates it
    Then switch/boot update `/nix/var/nix/profiles/system` first
    And the action runs under the lock (root systemd-run transient unit when
      available, else privileged/sudo wrapper)
    And the closure's activation markers are parsed for touched units
    And a non-zero activation fails with local activation error

  Scenario: health verification is protected by the lock
    Given another process holds the lock
    When health verification runs
    Then it acquires the lock non-blocking, sees busy and returns
      `HealthVerdict::Unverified` with reason `deployment in progress`
    And it never reports Healthy/Degraded or triggers rollback from that
    And `--enable health` disabled returns unverified with reason
    And a pending reboot is reported as pending-reboot

  Scenario: two writers serialize per host
    Then manual and daemon deployments on one host cannot interleave
    And the daemon state-dir PID lock still admits one reconciler per repo
```

---

## Feature: Removed SSH and out-of-band lifecycle boundaries

```gherkin
@execution @migration @adr-067
Feature: SSH execution/bootstrap paths are absent and bootstrap/rescue is out of band

  Scenario: removed features are rejected/absent
    Then there is no SSH deployer, SSH health/store adapter, SSH bridge,
      remote daemon control over SSH, `SshArgs`/`ssh_args`, `NIX_SSHOPTS`,
      `nod ssh`, `nod repl`, `TargetKind`, fixed `HostRole`, `nod bootstrap`,
      nixos-anywhere/disko integration or ProvisionerPort bootstrap
    And legacy SSH config fields/options are rejected by strict config parsing
    And `ssh://`/`git+ssh://` store URIs are rejected
    And the nod package closure contains no openssh

  Scenario: init/iso and out-of-band bootstrap/rescue
    Then `nod init` scaffolds templates and `nod iso` builds installation media
      through a dedicated local port
    And installing the runtime, delivering enrollment tokens and rescuing an
      unreachable node are external/out-of-band
    And external SSH for operator rescue is allowed but is not a nod adapter
```
