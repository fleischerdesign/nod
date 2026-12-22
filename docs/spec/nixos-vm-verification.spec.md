# nod — Real NixOS VM Verification Specification

> Gherkin feature specification for ADR-057
> (`../adr/057-real-nixos-vm-verification.md`): the flake checks `module-eval`,
> `vm-daemon` and `vm-fleet`, what each exercises on real NixOS and what is
> deliberately simulated or left to in-process tests. VM scenarios require a
> KVM-capable Linux host; module evaluation is pure Nix.

---

## Feature: Flake checks

```gherkin
@nixos @checks @adr-057
Feature: The flake gate includes module evaluation and real VM checks

  Scenario: the flake exposes the verification checks
    Given the flake checks for `x86_64-linux`
    Then checks include `providers`, `module-eval`, `vm-daemon` and `vm-fleet`
    And `vm-daemon` and `vm-fleet` use `pkgs.testers.nixosTest`
    And the VM checks are runnable with `nix build .#checks.x86_64-linux.vm-daemon`
      and `nix build .#checks.x86_64-linux.vm-fleet`
    And `nix flake check` runs all checks on a KVM-capable host

  Scenario: providers check includes the HTTP provider
    Given the `providers` check
    Then it verifies nod-provider-cloudflare, nod-provider-authentik,
      nod-provider-example and nod-provider-http executables and manifests
```

---

## Feature: Module evaluation

```gherkin
@nixos @module @adr-057
Feature: module-eval keeps every module option wired into ExecStart

  Scenario: enabled module renders the full daemon unit
    Given `options.nod.daemon.enable` with package, flakePath, configFile,
      policyFile, eventNotify, stateDir, socket, sync/selection/rollout options,
      canaryHoldSecs and requireCanaryHealthy
    When the module is evaluated
    Then ExecStart contains the matching flags for every option
    And it contains `--policy`, `--event-notify`, `--canary-hold-secs` and
      `--require-canary-healthy`
    And WorkingDirectory, RuntimeDirectory (nod, 0750), StateDirectory,
      User, Group, Restart and KillSignal match
    And the service path has at least six entries (bash, coreutils, gawk,
      git, nix, openssh)

  Scenario: disabled and invalid configurations are asserted
    Given a disabled daemon configuration
    Then no nod-daemon service is rendered
    Given enabled without package or flakePath
    Then the expected assertion failures are produced
```

---

## Feature: `vm-daemon` real single-VM checks

```gherkin
@nixos @vm @daemon @adr-057
Feature: The daemon runs under real NixOS systemd and serves its control socket

  Scenario: the unit starts with the expected socket
    Given a NixOS VM with the module and real nod package
    When nod-daemon starts
    Then /run/nod/daemon.sock exists with mode 0660 and owner root:nod
    And `nod daemon status --json` reports schema version 1, lifecycle running,
      configured flake path/state dir/repo and scope all true

  Scenario: events, trigger, pause and resume work over the real socket
    Given the daemon journal has started and cycle events
    When a manual trigger runs
    Then a cycle_started with trigger manual is recorded
    When pause and resume run
    Then the snapshot reflects paused true then false
    And a trigger while paused exits 3 with code daemon.paused
    And a follow stream receives daemon_paused and daemon_resumed

  Scenario: reload and SIGHUP reload the daemon
    When control reload runs
    Then daemon_reloaded is emitted
    When SIGHUP is sent
    Then a further daemon_reloaded is emitted

  Scenario: cursor and reader authorization behavior
    Given the latest cursor
    Then reading after it returns no records
    And reading with an unknown cursor bogus:999 exits 2 with daemon.cursor_expired
    And a reader user can read status and events
    And the reader trigger fails with kind auth and code control.unauthorized

  Scenario: drain stops the unit and removes the socket
    When daemon drain runs
    Then the unit becomes inactive
    And the socket is removed
```

---

## Feature: `vm-fleet` real two-VM checks

```gherkin
@nixos @vm @fleet @adr-057
Feature: Two VMs exercise the SSH bridge, deployer, rollback and lock

  Scenario: remote daemon control over the real SSH bridge
    Given control and target VMs with sshd and the module
    When the control runs `nod daemon status/pause/resume/trigger --host target`
    Then the commands succeed over the SSH bridge
    And a reader target host can read status but trigger fails with control.unauthorized

  Scenario: real build, switch and rollback path with a fake closure
    Given a target profile with v1 and v2 fake closures
    When `nod switch target` runs
    Then nix build/copy and the SSH deployer run
    And the fake closure's switch-to-configuration records an activation marker
    And the system profile points at v1
    When `nod rollback target` runs
    Then v2 is activated and the profile points at v2

  Scenario: target deployment lock contention
    Given /run/nod/deploy.lock is held on the target
    When a deployment targets the host
    Then it exits 4 with kind busy, code host.busy and retryable true

  Scenario: in-progress state reports Unverified health
    Given the target daemon restarts with in_progress state while the lock is held
    When the daemon records health for the host
    Then the verdict is Unverified with reason `deployment in progress`
    And the lock is released afterwards

  Scenario: what is real and what is simulated
    Then real components are systemd, sshd, SSH bridge, UDS, nix build/copy,
      SSH deployer, rollback, flock deployment lock and health probe
    And simulated components are the fake closure switch-to-configuration marker
      and plain-attrset host metadata
    And the fixture flake is not a Git checkout, so the daemon's initial
      scheduled sweep Git check fails by design
```

---

## Feature: Deliberate limits

```gherkin
@nixos @limits @adr-057
Feature: VM coverage limits are explicit and covered elsewhere

  Scenario: paths not covered by the VM checks
    Then canary promotion gates and a full sync cycle are not covered by the VM checks
    And the 8 MiB journal rotation threshold is not exercised
    And cursor expiry is tested with an unknown cursor rather than a rotated-out cursor
    And those paths remain covered by in-process tests
```
