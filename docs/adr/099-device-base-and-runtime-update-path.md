# ADR-099: Device Base and Runtime Update Path (DEC-4)

- **Status:** Accepted — implemented (unreleased on `develop`, 2027-01-01)
- **Date:** 2027-01-01
- **Deciders:** maintainers
- **Resolves:** `DEC-4` (keeping the nod runtime and base system current)
- **Related:** ADR-029 (post-activation health verdicts), ADR-079 (signed pull
  permits), ADR-085/087 (restart-safe activation), ADR-090 (availability-aware
  verification and late catch-up), ADR-091 (customer-held deployment
  authorization), ADR-096 (self-installing device image), ADR-097 (device
  profile module), ADR-098 (device-local health rollback and readable errors),
  [device images and profiles specification](../spec/device-images-and-profiles.spec.md),
  [customer-held deployment authority specification](../spec/customer-held-deployment-authority.spec.md),
  [implementation roadmap](../architecture/implementation-roadmap.md),
  [product plan](../architecture/product-plan.md)

## Context

Device images built under ADR-096 install a NixOS system once. After
installation the device receives container changes through GitOps pull
permits (ADR-079) and rolls back bad container releases locally (ADR-098), but
nothing decides how the base system itself — kernel, initrd, systemd, systemd-boot
and the nod binary in `nod.daemon.package` — is updated, how a generation that
fails before userspace comes up recovers, or which compatibility promise
applies before pilots and field devices (DEC-4, product-plan open question 2).

At 7.2.1 nod has one update path for ordinary hosts (a customer-signed NixOS
closure activated by a pull permit and checked by ADR-098 health), runtime
rollback (`nix-env --set previous && switch`) and a durable activation record.
It has no boot-level fallback when the kernel, initrd or early userspace never
reaches the daemon, no compatibility contract for rolling a device back to the
previous nod release, and no pre-activation refusal for a closure that would
change the disk layout out from under the running system.

## Decision

### 1. One update unit: the customer-signed NixOS system closure

The customer-signed NixOS system closure is the only way anything on a device
changes:

- `nod.daemon.package` (the nod binary) is part of the closure;
- nixpkgs, the kernel, initrd, systemd and systemd-boot are part of the closure;
- every change is delivered through the existing GitOps pull permit, verified by
  the existing permit/authorization checks, activated by the existing local
  deployer, and judged by the existing ADR-098 health verdict and local
  rollback.

There is no separate nod self-updater, no A/B partitions and no reflash-only
update path. A nod-only update is an ordinary release whose closure differs
only in the nod package; it travels through the same rollback, quarantine,
audit, health and boot assessment path as any other release. Rolling back a
device restores the base system, kernel, bootloader files and nod binary of the
previous generation as one unit.

Delivery cadence, pinning, signing and canary selection remain operator
decisions in the customer's nixfiles; releases are branches/tags in the
customer's repository (no channel server in core). The service repository owns
surfaces for pending reboots and fallback status; core emits the state, events,
audit and status.

### 2. Two rollback layers

Runtime rollback already exists (ADR-098): a `Degraded` verdict after a
`switch`/`test` activation restores the captured previous closure under the
deployment lock. Keep it unchanged.

Add **boot-level rollback** using upstream
`boot.loader.systemd-boot.bootCounting` plus a nod check on
`boot-complete.target`:

- Every new generation entry gets a boot counter with `tries` attempts
  (`nod.bootAssessment.tries`, default 3).
- `nod-boot-check.service` runs before `boot-complete.target`, after the
  required units (`nod-daemon.service` by default) and `multi-user.target`, and
  waits until each required unit is active with an unchanged `NRestarts`
  counter for `settleSecs` (default 30), bounded by `timeoutSecs` (default
  300).
- On success the unit exits 0 and upstream `systemd-bless-boot.service` removes
  the counter from the boot entry. The generation is blessed.
- On failure with tries left the check logs
  `nod-boot: result=failed reason=<unit> tries_left=<n>` to console and journal
  and reboots; systemd-boot decrements the counter and the next attempt runs.
  When the counter is exhausted or the entry is already blessed, the check logs
  `nod-boot: result=exhausted` and exits 1 without rebooting; the next boot
  selects an older good generation.
- `nod-boot-recover.service` is `OnFailure=` of `nod-daemon` and reboots when
  the default profile entry still has a counter with tries left, or when the
  profile entry is exhausted and another non-bad loader entry exists so
  systemd-boot can fall back. A blessed entry or an exhausted entry with no
  fallback stays put to avoid a reboot loop. This covers a live switch to a
  broken nod binary (or any unit that fails after a live switch) without
  waiting for an operator.

"Boot good" means the device is still manageable: kernel, initrd, root and
stage-2 come up and `nod-daemon` stays up without restarting. It deliberately
excludes network reachability, coordinator reachability and application
health: an offline device must boot, and app failures stay ADR-098. Failure
paths:

- kernel panic → `panic=<panicRebootSecs>` reboots the device (default 10 s);
- initrd failure → kernel parameters `boot.panic_on_fail` and `panic=<n>` make
  the initrd's `panic-on-fail` unit trigger a crash and reboot;
- stage-2/nod failure → the check fails and reboots while tries remain;
- hangs without panic → optional hardware watchdog
  (`nod.bootAssessment.watchdog.runtimeSecs`,
  `systemd.settings.Manager.RuntimeWatchdogSec`) is planned for M3.2.

Recovery ladder: automatic boot fallback → systemd-boot menu → reflash the
image (last resort).

### 3. Boot-relevant changes and pending reboot

Kernel, initrd and kernel-parameter changes activated by `switch` do not take
effect until the next boot. nod compares the bootspec (`boot.json`) kernel,
initrd and kernel parameters of the booted system (`/run/booted-system`) with
the current system (`/nix/var/nix/profiles/system`) and reports additive
`boot_change_pending` on pull status and `boot_assessment`. The existing
`PendingReboot` health verdict and `/run/reboot-required` behaviour stay
unchanged.

Automatic reboot after a boot-relevant change is opt-in:
`nod.bootAssessment.rebootAfterBootChange` (default false). When enabled, a
healthy `switch` with a boot-relevant change records `awaiting_reboot` in the
new boot-assessment state and reboots through the deployer `reboot` port; the
next boot records `boot_verified` (or takes the fallback path) and observes
health again so a `Degraded` result follows normal ADR-098 rollback.
Default-off keeps existing pull targets and device behaviour unchanged.

### 4. Compatibility promise (binding before pilots)

1. **Release skew.** Devices are supported with a coordinator and signer at
   release N and N-1. Upgrade the coordinator first. Protocol changes are
   additive through feature negotiation (`node_protocol` features); a
   `NODE_PROTOCOL_VERSION` change happens only on a major release with an
   overlap release that speaks both versions.
2. **Rollback-safe state.** Release N must never write state that release N-1
   cannot read. Existing `private/*.json` documents reject unknown fields or
   other schema versions, so within N → N-1 an existing state file must not
   gain new fields, enumeration values or schema versions. New data belongs in
   new files older releases ignore. A schema bump takes two releases: N reads
   and writes v1 while also accepting v2; N+1 writes v2. Downgrading beyond
   N-1 is unsupported and refuses to start on unreadable state. Committed
   `7.2.1` state fixtures and `tests/state_compat.rs` keep this checked.
3. **Option renames.** NixOS option renames use `mkRenamedOptionModule` for at
   least one minor release.
4. **Supported nixpkgs.** The pinned nixpkgs plus every nixpkgs that provides
   `boot.loader.systemd-boot.bootCounting` and systemd-boot `preferred`
   support (systemd-boot >= 260, NixOS 26.11+). `nod.bootAssessment` asserts
   this rather than failing at boot.
5. **Layout v1.** A layout-v1 device is updateable in place for its lifetime.
   A release that changes the disk layout (ESP/root labels) is refused before
   activation (`gitops.pull_layout_incompatible`); the target closure's
   `/etc/nod/device-layout.json` is compared with the mounted labels. A future
   layout v2 is only for new installs; a v1 device moves to it by reflash.

### 5. Image lifecycle and residual risks

The self-installing image is the day-0 installer only. After installation a
device updates in place and catches up to head through the pull path (ADR-090);
the installer behaviour is unchanged. Rebuild images when the base system
moves; reflashing is the last-resort recovery and wipes device state and
identity, requiring a new enrollment token.

Residual risks documented for operators:

- a broken systemd-boot binary update is not covered by boot assessment;
- power loss during an ESP vfat write can corrupt the boot loader files;
- if every generation is bad the device cannot self-recover and needs the
  recovery menu or a reflash;
- physical hardware, hardware watchdogs and real kernel/initrd defects are
  M3.2 validation, not claimed by the QEMU proof.

### 6. Configuration and contracts

`modules/nixos/boot-assessment.nix` (imported by `default.nix`) provides
`nod.bootAssessment`:

| Option | Type / default | Contract |
|---|---|---|
| `enable` | bool, `config.nod.deviceImage.enable` | Device images enable it by default; Entrance A hosts opt in. |
| `tries` | 1..10, `3` | `boot.loader.systemd-boot.bootCounting = { enable = true; tries; }`. |
| `requiredUnits` | list, `optional nod.daemon.enable "nod-daemon.service"` | Units that must stay active. |
| `settleSecs` | 1..600, `30` | Stable-active window per unit. |
| `timeoutSecs` | 30..3600, `300` | Upper bound on the whole check. |
| `panicRebootSecs` | 1..300, `10` | Adds kernel parameters `panic=<n>` and `boot.panic_on_fail`. |
| `rebootOnFailure` | bool, `true` | Reboot when the check fails and tries remain. |
| `watchdog.runtimeSecs` | null or positive int, `null` | `systemd.settings.Manager.RuntimeWatchdogSec`. |
| `rebootAfterBootChange` | bool, `false` | Opt-in automatic reboot after a healthy boot-relevant switch. |

Assertions require systemd-boot enabled, GRUB disabled and that the selected
nixpkgs has `boot.loader.systemd-boot.bootCounting` (message
`nod.bootAssessment requires nixpkgs with systemd-boot bootCounting`). The
module writes `/etc/nod/boot-assessment.json` (schema
`nod-boot-assessment/v1`: `enabled`, `tries`, `requiredUnits`, `settleSecs`,
`rebootAfterBootChange`); the daemon reads it from the closure like
`health.json`, so `NodeConfig` and the coordinator-first rule do not change.
`nod.deviceImage` also writes `/etc/nod/device-layout.json`
(`layoutVersion`, `espLabel`, `rootLabel`) used by the pre-activation layout
check.

The pure domain module `nod_domain::boot_assessment` parses loader entry names
`nixos-<hash>(+L(-D)?)?.conf`, compares bootspecs and classifies
`Consistent`, `PendingBless`, `Fallback { target, booted }` and `Unknown`. The
infrastructure `BootLoaderPort` reads `/run/booted-system`,
`/nix/var/nix/profiles/system`, `/boot/loader/entries` (matched to `init=`) and
the `LoaderBootCountPath` EFI variable. `BootAssessmentState` schema v1 lives
in the new private file `private/boot-assessment.json` (strict
`deny_unknown_fields`, at most 32 outcomes, `awaiting_reboot`), written with
fsync and a `.bak` sibling like other private stores; existing
`pull-local-rollback.json` and `pull-permits.json` schemas do not change.

On daemon start, when the closure contract is enabled and classification is
`Fallback`, the reconciler under the deployment lock:

1. adds the failed closure to the existing `LocalRollbackState.quarantine`
   (no new fields, so release N-1 still reads the file);
2. records a `boot_fallback` outcome in the new boot-assessment file;
3. emits a `boot_fallback` event, a `rollback` audit entry with reason
   `boot_fallback`, and increments `nod_boot_fallback_total`;
4. runs `exec.activate` with `action = "boot"` on the booted closure, moving
   the profile back and writing a fresh loader entry.

Pull status gains additive `boot_assessment { state, boot_change_pending,
last_outcome }`. New typed error codes:
`gitops.boot_assessment_state_invalid` and
`gitops.pull_layout_incompatible`.

## Consequences

- A device with `nod.bootAssessment.enable` (default for device images) gets
  automatic boot counting and fallback for kernel, initrd, stage-2 and
  nod-daemon boot failures, while runtime container failures remain ADR-098
  local rollback. A device that fails to boot recovers without an operator and
  reports why.
- `PendingReboot` and `/run/reboot-required` stay unchanged; boot-relevant
  changes are additionally visible as `boot_change_pending`, and automatic
  reboot is opt-in.
- The compatibility promise is enforced in practice by committed N-1 state
  fixtures, additive status fields, refusal of layout-changing releases and
  the boot-counting nixpkgs assertion.
- Limits: QEMU proof on `x86_64-linux` only; real firmware quirks, hardware
  watchdogs, real kernel/initrd bugs (the VM injects a panic through a service
  and an early boot panic), hangs without a watchdog, power loss during ESP
  writes and broken systemd-boot updates are documented limits (watchdog and
  physical hardware in M3.2). Real N-1 binary skew is proven by state fixtures
  and payload builders, not by booting an old nod binary in the VM.
- No new catalog operations or catalog counts; no `NodeConfig` change; no
  separate self-updater, A/B partitions or channel server.

## Proof

- Domain: loader entry-name parser, bootspec comparison, classification
  matrix, state v1 round trip/strictness/outcome bound, reconciler crash
  resume.
- `tests/state_compat.rs`: committed 7.2.1 fixtures for every `private/*.json`
  parse with current code and unchanged writers emit only previous-release
  fields.
- `module-eval`: disabled toplevel equals the module-disabled baseline; enabled
  boot counting/tries, kernel parameters, units/contract JSON; one negative
  fixture per assertion.
- Pure flake check `boot-check-script`: fake `systemctl`/efivar inputs prove
  tries left → reboot, tries used → no reboot, blessed → no reboot, unit
  restarting → failure, and recover exhausted-with-fallback → reboot versus
  exhausted-without-fallback → no reboot.
- `tests/nixos/vm-base-update.nix` (flake check `vm-base-update`): two VMs
  (coordinator from the `vm-device-health-rollback` harness; device with
  `useBootLoader`, `useEFIBoot`, `canTouchEfiVariables = false`, tries=2,
  `panicRebootSecs=5`) prove first boot blessed, v2 kernel/base/nod change with
  `boot_change_pending` and manual reboot, v3 early panic/fallback with
  quarantine, event, status and profile moved back, broken nod binary live
  switch reboot/fallback, and opt-in automatic reboot.
