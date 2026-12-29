# ADR-057: Real NixOS VM Verification

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. The verification matrix now includes `vm-artifacts` and covers Iroh/coordinator/TLS/harness paths (ADR-070 and `docs/verification-matrix.md`).
>
> **Historical note (GitOps 2.0 / I10):** this ADR records the P2 four-check SSH-era matrix. The current matrix in `flake.nix`/`docs/verification-matrix.md` has `providers`, `module-eval`, `vm-daemon`, `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`, `vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build` and `vm-cache-fleet`. `module-eval` now asserts the split `options.nod.daemon` runtime unit (`--node-config /etc/nod/node.toml`, optional `--flake`/`--config`, no GitOps sync flags), `options.nod.node.gitops`/`integrations.reconcile` rendering, runtime-only assertions and `desired.gitops` append; the unit PATH has bash/coreutils/gawk/git/nix (no SSH); `vm-daemon`/`vm-fleet` run without SSH. See ADRs 070, 075–079 and `docs/verification-matrix.md`.

> **Amended 2026-12-28 (ADR-087):** `module-eval` additionally asserts
> `RuntimeDirectoryPreserve = "yes"` on `nod-daemon.service`; `vm-daemon` now
> writes a marker in `/run/nod`, restarts `nod-daemon.service` and asserts that
> `/run/nod` (and therefore activation records/logs/lock file) survived and
> the socket/status returned. The current check set is 15 checks: `providers`,
> `module-eval` and 13 VMs (`vm-daemon`, `vm-fleet`, `vm-gitops-build`,
> `vm-gitops-pull`, `vm-gitops-distributed`, `vm-gitops-federation`,
> `vm-store-path`, `vm-artifacts`, `vm-cache`, `vm-cache-peer`,
> `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`).

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-048 (daemon runtime and control protocol), ADR-050 (fleet ownership and deployment locks)
- **Related:** ADR-053 (observability), ADR-054 (rollout gates), [nixos-vm-verification.spec.md](../spec/nixos-vm-verification.spec.md)

## Context

Unit and integration tests use mock ports and in-process sockets. They prove
application logic, but not that the NixOS module renders a working systemd
unit, that the daemon binds a socket with the intended permissions and peer
credentials under a real service manager, that the SSH bridge and deployer
work against a real SSH daemon and Nix store, or that the module options stay
consistent with the rendered `ExecStart`. Those failures only appear on a real
NixOS machine.

## Decision

### 1. Flake checks

The flake exposes four Linux checks in `checks.${system}`:

- `providers` — verifies the provider packages and manifests (including the
  new `nod-provider-http` package and its `provider.json`).
- `module-eval` — a pure NixOS module evaluation check.
- `vm-daemon` — a single-VM `pkgs.testers.nixosTest` scenario.
- `vm-fleet` — a two-VM `pkgs.testers.nixosTest` scenario.

The VM checks are built with `nix build .#checks.x86_64-linux.vm-daemon` and
`nix build .#checks.x86_64-linux.vm-fleet` and run as part of `nix flake
check` on a KVM-capable Linux host.

### 2. Module evaluation

`module-eval` evaluates the module in enabled, disabled and missing-required-
option configurations. It asserts the rendered `ExecStart` contains the
daemon flags derived from every option, including `--socket`, `--flake`,
`--config`, `--policy` (`policyFile`), `--event-notify` (`eventNotify`),
`--state-dir`, sync/selection/rollout flags, `--canary-hold-secs`
(`canaryHoldSecs`), `--require-canary-healthy` (`requireCanaryHealthy`),
`--last-host`, `--reconcile-integrations` and `extraArgs`. It also asserts the
unit's `WorkingDirectory`, `RuntimeDirectory` (`nod`, mode `0750`,
`RuntimeDirectoryPreserve = "yes"`), `StateDirectory`, user/group, restart
and signal settings, that the disabled
configuration renders no unit, and that enabling without `package`/`flakePath`
adds the two expected assertion failures.

The service `path` contains the six runtime tools the daemon and its hooks
need: bash, coreutils, gawk, git, nix and openssh (the check asserts at least
six entries). These are the P2 PATH additions needed so the service can run
git, Nix, SSH and shell hooks without relying on an ambient PATH.

### 3. `vm-daemon`: real daemon on a real NixOS VM

`vm-daemon` boots one NixOS VM with the module enabled and the real `nod`
package. The test exercises real systemd, the `nod-daemon` unit, a real Unix
socket, Linux peer credentials, the JSONL event journal, follow streaming and
control commands:

- the unit starts and `/run/nod/daemon.sock` exists with mode `0660` and owner
  `root:nod`;
- `nod daemon status --json` reports schema version 1, lifecycle `running`,
  the configured flake path/state dir/repo and scope `all: true`;
- the journal contains `daemon_started` and `cycle_started` records and a
  valid `latest_cursor`; a manual trigger emits a `cycle_started` with trigger
  `manual`; pause/resume update the snapshot; a trigger while paused fails
  with exit 3 and `daemon.paused`;
- `nod daemon events --follow --json-stream` receives live `daemon_paused` and
  `daemon_resumed` events;
- control reload and SIGHUP both emit `daemon_reloaded`; reading after the
  latest cursor returns no records; an unknown cursor (`bogus:999`) fails with
  exit 2 and `daemon.cursor_expired`;
- a non-root reader user can read status and events but gets
  `control.unauthorized` (kind `auth`) on trigger;
- a marker in `/run/nod` survives `systemctl restart nod-daemon.service` and
  the daemon returns to running with its socket (ADR-087);
- drain stops the unit and removes the socket.

The fixture flake has an empty `nixosConfigurations` set so the daemon can
start without network or a real deployment.

### 4. `vm-fleet`: real fleet path on two VMs

`vm-fleet` boots a control VM and a target VM with sshd, the module and the
real `nod` package. The test creates an SSH key on the control VM, authorizes
it for root and a reader user on the target, and verifies:

- remote daemon status, pause, resume and trigger over the real SSH bridge
  (`nod daemon ... --host target --flake ...`), including the reader host
  failing trigger with `control.unauthorized`;
- a real deployment path using `nix build`, `nix copy`, the SSH deployer and
  the target deployment lock: a fake closure is built and switched, the
  activation marker and system profile prove the switch, and rollback
  activates the previous closure and updates the profile;
- holding `/run/nod/deploy.lock` on the target makes a second deployment fail
  with exit 4, kind `busy`, code `host.busy` and retryable true; restarting
  the target daemon with an in-progress state records health verdict
  `Unverified` with reason `deployment in progress`;
- the lock is released cleanly afterwards.

What is real versus simulated is deliberate:

- **Real:** NixOS systemd units, sshd, SSH transport and bridge, Unix socket
  control protocol, `nix build`, `nix copy`, the SSH deployer, rollback,
  target-side `flock` deployment lock and health probing.
- **Simulated:** each host's `system.build.toplevel` is a tiny fake closure
  whose `bin/switch-to-configuration` records an activation marker instead of
  rebuilding NixOS; the flake's host metadata is a plain attrset so the fixture
  stays fast and needs no nixpkgs input or network inside the VM. The target
  daemon's fixture flake is a store path rather than a Git checkout, so its
  initial scheduled sweep's Git check fails by design; the test drives
  deployment and lock behavior through CLI operations.

Deliberate limits: the VM checks do not cover canary promotion gates or a
full `sync` cycle, do not exercise the 8 MiB journal rotation threshold, and
verify cursor expiry with an unknown cursor rather than an actually rotated
out cursor. Those paths remain covered by in-process tests.

## Consequences

- The NixOS module, systemd unit, socket permissions, peer credentials, SSH
  bridge, deployer lock and real Nix build/copy path are exercised on real
  NixOS kernels rather than mocks.
- The module evaluation check keeps every option wired to `ExecStart`, so a
  new option cannot silently be dropped from the unit.
- The checks stay deterministic and reasonably fast by using a fake closure
  and a minimal flake; the limits are explicit and covered by cheaper tests.
- `nix flake check` requires KVM and is run on a capable build host, not on
  every developer machine.
- The current check list and module/VM details are maintained in
  `docs/verification-matrix.md` and [nixos-vm-verification.spec.md](../spec/nixos-vm-verification.spec.md);
  the SSH-era details above are retained as historical context.

## Rejected alternatives

- **Only in-process mocks** — cannot catch unit rendering, socket permission
  or peer-credential regressions.
- **A full NixOS rebuild/switch inside the VM** — slow, network-dependent and
  unnecessary to prove the deployer/lock path; a fake closure with a real
  activation script marker keeps the real evaluator/build/copy/deployer path.
- **Testing rotation by writing 8 MiB in the VM** — expensive and covered
  deterministically by journal unit tests; the VM test focuses on real
  process/system behavior.
- **Making the VM test depend on a live fleet or network** — makes the gate
  flaky; the two-VM local network is self-contained.

## Implementation

Delivered by the VM verification phase: `tests/nixos/vm-daemon.nix`,
`tests/nixos/vm-fleet.nix`, the `module-eval`, `vm-daemon`, `vm-fleet` and
`providers` checks in `flake.nix`, and the service PATH additions in
`modules/nixos/default.nix`. See
[nixos-vm-verification.spec.md](../spec/nixos-vm-verification.spec.md).
