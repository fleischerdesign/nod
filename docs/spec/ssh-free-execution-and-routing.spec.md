# nod — SSH-Free Execution, Capability Routing and Target Lock Specification

> Gherkin feature specification for ADR-067
> (`../adr/067-ssh-free-execution-capability-routing-and-target-lock.md`),
> amended by ADR-085 for restart-safe activation/rollback and journal recovery
> and by ADR-087 for bounded service shutdown, persistent `/run/nod`,
> fresh resumed/idempotent health probes and pull progress/keepalive: local
> node capabilities, optional argv-only `exec.command`, capability routing,
> Git/source handling, target-side deployment lock and removal of SSH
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
    And `exec.status` kind `activation` exposes the durable local activation
      record, profile/current-system targets and consistency flag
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
    And a transport/timeout unknown outcome of remote exec.activate is
      reconciled through `exec.status` kind activation (ADR-085) instead of
      being marked failed while activation succeeded
    And rollback -> `exec.rollback`, observe_health -> `exec.health`,
      reboot -> `exec.activate` action reboot
    And StorePort methods -> `exec.store` actions

  Scenario: builder selection
    Given an explicit remote builder host
    Then the router uses the builder's `exec.build` (remote builder roles
      require identity and enabled Iroh)
    Given a remote target advertising `exec.build`
    Then the target builds its own closure and verifies it on the target; a
      local/self closure is verified through a bound store-distribution service
      (`capability.precondition` otherwise)
    Otherwise the local build provider builds and deployment transfers the
      closure through core store-path distribution (`store-path-v1`, ADR-084)

  Scenario: cache build-through reuses exec.build on trusted builders
    Given `[cache.build_through]` explicitly configured with trusted builders
    When an authorized cache miss carries a derivation hint
    Then the cache node dispatches the existing `exec.build` capability over
      Iroh to a configured trusted builder (ADR-074), fetches the builder's
      authorized Tier 0 output and ingests it into Tier 2
    And it does not introduce a local implicit build, a new transport, SSH
      fallback or fleet-wide replication

  Scenario: no silent downgrade or SSH fallback
    Then missing capability/version/transport errors surface instead of using
      a weaker executor or SSH
```

---

## Feature: Build placement and batched realization

```gherkin
@execution @build @placement @adr-071
Feature: Every build path uses one placement policy and realizes closures in batches

  Scenario: placement cascade
    Given a target host with an explicit `--builder` override
    Then `--builder` wins for that invocation
    Given no CLI override and `.nod.toml` `[hosts.<name>.build].build_host`
    Then the TOML tier wins over the flake tier
    Given only flake `config.nod.build.buildHost`
    Then the flake builder is used
    Given no configured builder and a remote target advertising `exec.build`
    Then the target builds its own closure through `exec.build`
    Given no configured builder and no remote `exec.build`
    Then the closure is built locally

  Scenario: one placement policy everywhere
    When `nod build`, `switch`/`test`/`boot`, the TUI switch action, `sync` or
    the daemon builds a target
    Then the same placement policy is used

  Scenario: a bad configured builder isolates its target
    Given one target configures a builder that is not a discovered host or lacks
    `exec.build`
    And another target has a valid placement
    When the fleet build runs
    Then the bad target fails with the builder name
    And the healthy target is still realized

  Scenario: explicit CLI builder errors fail the invocation
    Given `nod build --builder <missing-or-ambiguous-selector>`
    Then the invocation fails before any build
    And the per-target configured builder cascade is not used

  Scenario: resolution is build-free and batched
    Given several reachable hosts declaring closures
    When inspection runs
    Then closure resolution evaluates the declarations in one batch
    And no closure is built by inspection

  Scenario: drift-only realization per builder group
    Given inspection resolved closures and only the drift set proceeds
    When deployment realizes the drift set
    Then a local builder group is realized with one batched local Nix invocation
    And a remote builder group is realized with one batched `exec.build`
      capability call
    And a per-target build failure is attributed to that target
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
    And root/systemd activation runs in a detached transient unit
      (`systemd-run --no-block --collect`) that owns the deployment lock for
      the whole switch and records its exit status in a durable activation
      record, while non-root/non-systemd hosts use the privileged/sudo wrapper
    And the closure's activation markers are parsed for touched units
    And a non-zero activation fails with local activation error

  Scenario: detached activation survives daemon/self restart idempotently
    Given a matching detached activation record is running
    When a new daemon/caller observes the record
    Then it waits for the recorded result without starting a second unit or
      requiring the previous caller process
    And a matching succeeded record with consistent live links is idempotent
      and does not activate again
    And a recorded failure is reported typed (or host.busy for lock
      contention) and not confused with caller termination
    And a real NixOS switch is accepted only when profile and
      `/run/current-system` both match the target closure (boot checks the
      profile); a profile/current split with current already at the target is
      repaired by pinning the profile
    And a stale launch record whose wrapper never started and whose unit is
      gone is discarded; a unit that ended without a done record may be
      accepted only if live consistency proves success
    And the NixOS service preserves `/run/nod` across daemon stop/restart
      (`RuntimeDirectoryPreserve = yes`) so `activation.json`, started/done
      markers, logs and the lock file survive while the lock itself is
      released on process exit; a new activation safely replaces stale records
      for other closures/actions and cleans failed ones
    And a resumed/idempotent activation releases the deployment lock and runs
      fresh health probes with `baseline = None`
    And probes disabled returns Unverified; a reboot marker returns
      PendingReboot; otherwise the real verdict is returned (Healthy when
      clean, Degraded for existing problems because no baseline survived)

  Scenario: genuine switch failure still rolls back consistently
    Given detached switch-to-configuration exits non-zero
    When the local deployer reports the typed activation error
    Then the profile may have advanced to the failed closure while
      `/run/current-system` remains on the previous generation
    And rollback selects the generation before the current profile generation
      (or the older of the divergent profile/current generations), restores
      both links and clears/overwrites the failed state
    And rollback itself uses the detached lock/record flow so restarting the
      daemon during rollback does not kill the rollback
    And replaying a completed rollback for the already converged state is a
      no-op

  Scenario: store.pull forwards progress and keeps the coordinator stream alive
    Given a long-running store.pull capability execution over the node protocol
    When the store-path service emits validated progress events
    Then capability progress is forwarded with step=phase, a concise bounded
      message and optional percent derived from paths or bytes (0..=100)
    And the node protocol emits OperationProgress frames to the coordinator
    And the default Iroh keepalive when keepalive_interval_secs is unset is
      max(1, effective_idle_timeout_secs / 3) while an explicit override wins,
      so quiet long operations do not idle-close the connection
    And CLI/MCP operation events, results and schemas are unchanged

  Scenario: service stop/restart during self-activation is bounded and does not fail the rollout
    Given the daemon is running a sweep that awaits a detached self-activation
    When SIGTERM/SIGINT requests service shutdown
    Then the daemon waits at most the 5-second service shutdown grace for the
      active activity, aborts it at the deadline and exits 0 cleanly
    And no failed rollout state is written and no rollback is issued
    And the detached activation unit continues to completion
    And the restarted daemon resumes the persisted rollout state and settles
      already-at-target hosts with fresh health, setting the verified marker once
      every selected host is healthy

  Scenario: interrupted capability journal records recover after restart
    Given the previous daemon left an `InProgress` capability journal record
    When a new daemon starts under the single runtime lock
    Then it drops orphaned `InProgress` records before workers start
    And an idempotent replay with the same key re-executes the capability,
      relying on the durable activation record/lock (or store-pull journal)
      to avoid duplicate side effects
    And completed journal records replay their recorded result
    And failed `store.pull` capability journal records are reopened and
      retried under the same key (normal execute_inner re-authorization and
      verification still run; completed replay, cancelled replay, live busy
      and stale resume are preserved; ADR-086)
    And failed records for other capabilities keep replaying
      capability.idempotency_replay_failed (ADR-086)

  Scenario: remote exec.activate unknown outcome reconciles idempotently
    Given a remote exec.activate call fails with transport loss/timeout
    When the execution router polls the target's `exec.status` kind activation
    Then a matching running record is awaited, a failed record is returned as
      a deployment error, and a succeeded record requires the target's
      consistency flag before returning its health verdict
    And the router reissues exec.activate only when a new target explicitly
      reports state `none`, and typed activation refusals are never reconciled
    And older targets without activation records fall back to checking
      `current_closure` for switch/test without reporting a succeeded switch
      as failed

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
