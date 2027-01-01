# Device Base and Runtime Update Operations Guide

This guide covers the update and recovery path for NixOS hosts and devices
using `nod.bootAssessment` (DEC-4, ADR-099). It describes the single-closure
update unit, boot assessment and fallback, pending reboots, the compatibility
promise, state and layout rules, deployment cadence and the recovery ladder.
Contracts and limits are in [ADR-099](../adr/099-device-base-and-runtime-update-path.md)
and Phase 4 of the
[device images and profiles specification](../spec/device-images-and-profiles.spec.md#phase-4--baseruntime-updates-dec-4-adr-099).

## One update unit: the NixOS system closure

Everything on a device changes together through one customer-signed NixOS
system closure:

- the nod binary in `nod.daemon.package`;
- nixpkgs, the Linux kernel, initrd, systemd and systemd-boot;
- the closure's `/etc/nod/*` contracts, including `health.json`,
  `device-layout.json` and `boot-assessment.json`.

There is no separate nod self-updater, no A/B partitions, no channel server
and no reflash-only update path. A nod-only update is an ordinary release
whose closure differs only in the nod package. Every update uses the same
GitOps pull permit, target verification, `store.pull` closure transfer,
deployment lock, ADR-098 health observation and local rollback as an
application release. Rolling back restores the base system, bootloader files
and nod binary of the previous generation as one unit.

Releases are branches or tags in the customer's nixfiles repository.
Delivery cadence, pinning, signing, canary groups and reboot windows remain
operator decisions:

- Upgrade coordinators and signers before devices (N and N-1 support is
  described below).
- Test boot-relevant releases on a canary group before fleet rollout.
- A release that changes the kernel, initrd or kernel parameters does not
  take effect until the device boots the new generation. `rebootAfterBootChange`
  is opt-in (default `false`): with it off, plan the reboot at a time the
  application can tolerate; pull status reports `boot_change_pending`.
- The image is a day-0 installer only. Devices already running update in place
  and catch up to head; rebuilding an image is not required for routine
  updates.

## Enabling boot assessment

`modules/nixos/boot-assessment.nix` is imported by the default NixOS module and
exposes `nod.bootAssessment`. It is enabled by default for device images
(`enable` defaults to `config.nod.deviceImage.enable`); hosts provisioned by
other means opt in explicitly.

```nix
nod.bootAssessment = {
  enable = true;                 # default: nod.deviceImage.enable
  tries = 3;                      # 1..=10 boot attempts per new generation
  requiredUnits = [ "nod-daemon.service" ];  # default from nod.daemon.enable
  settleSecs = 30;                # each unit must stay active this long
  timeoutSecs = 300;              # upper bound for the whole check
  panicRebootSecs = 10;           # kernel `panic=<n>` + boot.panic_on_fail
  rebootOnFailure = true;         # reboot while tries remain
  # watchdog.runtimeSecs = 60;    # optional hardware watchdog configuration
  rebootAfterBootChange = false;  # opt-in automatic reboot after switch
};
```

Required prerequisites and assertions:

- `boot.loader.systemd-boot.enable = true` and `boot.loader.grub.enable = false`.
- A supported nixpkgs providing `boot.loader.systemd-boot.bootCounting` and
  systemd-boot `preferred` support (systemd-boot >= 260, NixOS 26.11+). The
  module asserts this at evaluation time rather than failing at boot.
- Device images set `boot.loader.efi.canTouchEfiVariables = false`: the
  firmware fallback path (`EFI/BOOT/BOOTX64.EFI`) boots the installed
  systemd-boot and NixOS does not create or modify `Boot####` entries.
  Firmware variables remain writable for systemd-boot boot counting.

The module sets upstream `boot.loader.systemd-boot.bootCounting` with `tries`,
adds `panic=<panicRebootSecs>` and `boot.panic_on_fail`, optionally writes
`systemd.settings.Manager.RuntimeWatchdogSec`, and installs two units:

- `nod-boot-check.service` runs before `boot-complete.target`, after the
  required units and `multi-user.target`. It waits until every required unit is
  active with an unchanged `NRestarts` counter for `settleSecs`, bounded by
  `timeoutSecs`. On success upstream `systemd-bless-boot.service` removes the
  boot counter (the generation is blessed).
- `nod-boot-recover.service` is `OnFailure=` of `nod-daemon` when the standard
  nod daemon module is enabled. It reboots while the profile's loader entry has
  tries left, or when the entry is exhausted and another non-bad loader entry
  exists so systemd-boot can fall back. A blessed entry or an exhausted entry
  with no fallback does not reboot, avoiding a reboot loop.

The closure carries `/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`:
`enabled`, `tries`, `requiredUnits`, `settleSecs`, `rebootAfterBootChange`).
The daemon reads the contract from the activation closure, like
`/etc/nod/health.json`.

## Update and recovery flow

1. **Release delivered.** The coordinator evaluates the flake and sends a
   signed `gitops-permit-v2` permit. The target verifies permit, authorization
   (customer-held mode), trust and action policy, pulls the closure over
   `store-path-v1`, and verifies the expected closure and digest.
2. **Layout pre-check.** Before activation, the target compares the target
   closure's `/etc/nod/device-layout.json` (`layoutVersion`, `espLabel`,
   `rootLabel`) with the mounted `/` and `/boot` labels. A changed layout or
   version is refused before activation with
   `gitops.pull_layout_incompatible`.
3. **Activation under the deployment lock.** The existing local deployer runs
   the switch/boot action in a detached activation unit; ADR-098 health
   observation and local rollback apply unchanged. A broken application or
   stage-2 health failure rolls back or quarantines through that path.
4. **Boot-relevant change.** The bootspec (`boot.json`) of the booted system
   and current profile are compared for kernel, initrd and kernel parameter
   changes. Pull status exposes `boot_change_pending`. With
   `rebootAfterBootChange = false`, the device stays on the running generation
   until an operator or maintenance window reboots it.
5. **Boot check.** The next boot selects the new generation and decrements its
   counter. `nod-boot-check.service` waits for the required units to stay up.
   Success reaches `boot-complete.target` and `systemd-bless-boot.service`
   removes the counter; failure logs
   `nod-boot: result=failed reason=<unit> tries_left=<n>` and reboots while
   tries remain. Kernel panics reboot via `panic=<n>`; initrd failure reboots
   via `boot.panic_on_fail`.
6. **Automatic fallback.** When the counter is exhausted (or the entry is
   already blessed), the check logs `nod-boot: result=exhausted` and exits 1;
   the next boot selects the previous good generation. On daemon start the
   boot-assessment reconciler classifies the boot state from
   `/run/booted-system`, `/nix/var/nix/profiles/system`,
   `/boot/loader/entries` and `LoaderBootCountPath`. On `Fallback` it:
   - quarantines the failed closure in the existing
     `private/pull-local-rollback.json` (no schema change);
   - records a `boot_fallback` outcome in the new
     `private/boot-assessment.json` (schema v1);
   - emits event `boot_fallback`, audit `rollback` with reason
     `boot_fallback`, and increments `nod_boot_fallback_total`;
   - runs `exec.activate action=boot` on the booted closure so
     `/nix/var/nix/profiles/system` moves back and a fresh loader entry is
     written.
7. **Opt-in automatic reboot.** With `rebootAfterBootChange = true`, a healthy
   `switch` with a boot-relevant change records `awaiting_reboot` in
   `private/boot-assessment.json` and reboots through the deployer `reboot`
   port. On the next daemon start, if the booted closure matches the awaiting
   target, the reconciler records `boot_verified`, clears `awaiting_reboot`
   and observes health again; a `Degraded` health verdict follows normal
   local rollback. If the boot failed instead, the fallback path above runs.

Status and observability:

- `nod sync pull-status` (catalog `pull_status`) gains additive
  `boot_assessment { state, boot_change_pending, last_outcome }`. `state` is
  `consistent`, `pending_bless`, `fallback` or `unknown`; `last_outcome` is the
  latest `boot_fallback`/`boot_verified` record.
- Event `boot_fallback`; audit operation `rollback` with detail
  `reason=boot_fallback`; Prometheus counter `nod_boot_fallback_total`.
- Console/journal lines from the check and recover units:
  `nod-boot: result=failed ... tries_left=<n>`, `nod-boot: result=exhausted`,
  `nod-boot: result=recover-reboot ...`, `nod-boot: result=recover-no-tries`.

## Compatibility promise (binding before pilots)

1. **Release skew.** Devices are supported with a coordinator and signer at
   release N and N-1. Upgrade the coordinator first. Protocol changes are
   additive through `node_protocol` feature negotiation; a
   `NODE_PROTOCOL_VERSION` change happens only on a major release with an
   overlap release that speaks both versions. Mixed-version transport/signing
   behavior follows the existing feature-gate rules.
2. **Rollback-safe state.** Release N must never write state that release N-1
   cannot read. Existing `private/*.json` files reject unknown fields and
   other schema versions, so within an N → N-1 downgrade an existing state
   file must not gain fields, enumeration values or schema versions. New data
   goes in new files older releases ignore. A schema bump takes two releases:
   release N reads and writes v1 while also accepting v2; release N+1 writes
   v2. Downgrading beyond N-1 is unsupported and fails closed on unreadable
   state.
3. **Option renames.** NixOS option renames use `mkRenamedOptionModule` for at
   least one minor release.
4. **Supported nixpkgs.** The pinned nixpkgs plus every nixpkgs providing
   `boot.loader.systemd-boot.bootCounting` and systemd-boot `preferred`
   support (systemd-boot >= 260, NixOS 26.11+). `nod.bootAssessment` asserts
   this instead of failing at boot.
5. **Layout v1.** A layout-v1 device is updateable in place for its lifetime.
   A release that changes the disk layout (ESP/root labels or layout version)
   is refused before activation with `gitops.pull_layout_incompatible`. A
   future layout v2 is only for new installs; moving a v1 device to v2 means
   reflashing (which wipes state and identity and needs a new enrollment
   token).
6. **Per-release compatibility record.** Each release records its
   compatibility notes and migration points in `CHANGELOG.md`.

### State files and downgrade operation

The boot-assessment implementation adds one new private file and reuses
existing state without changing their schemas:

| Path | Schema / role |
|---|---|
| `private/boot-assessment.json` | schema v1, `0600`, fsync + `.bak` sibling, bounded 32 outcomes, `awaiting_reboot`; older releases ignore it |
| `private/pull-local-rollback.json` | unchanged schema v1; fallback adds the failed closure to the existing bounded quarantine |
| `private/pull-permits.json` | unchanged schema v2 |
| `private/release-authorizations.json` | unchanged schema v1 |

`tests/fixtures/state-7.2.1/` contains committed 7.2.1 fixtures for every
`private/*.json`; `cargo test --test state_compat` proves the current parser
accepts them and unchanged writers emit only previous-release fields. When
rolling back a device from release N to N-1:

- Stop the coordinator worker or target pull activity first; do not hand-edit
  private state files.
- Use the N-1 binary and its NixOS closure; keep new files such as
  `private/boot-assessment.json` in place (N-1 ignores them).
- A `.bak` sibling is a recovery copy, never an automatic schema downgrade.
- If a file is unreadable or from an unsupported newer schema, fail closed and
  restore a compatible configuration or reflash instead of deleting state in
  place.
- Downgrade one release at a time (N → N-1), and only where the N-1 release
  supports the current layout version and nixpkgs boot-counting options.

## Layout v1 and v2

`nod.deviceImage` writes `/etc/nod/device-layout.json` with `layoutVersion`,
`espLabel` and `rootLabel`. Layout v1 is the current self-installing image
layout: GPT with an ESP (`vfat`) and ext4 root, systemd-boot, and UEFI boot
without modifying EFI variables. The pull target refuses a closure whose
layout labels or version differ from the mounted filesystem, preventing an
activation that would make the running system unbootable. Layout v2, if
introduced later, is for new installs; there is no in-place v1→v2 migration
path.

If a device cannot boot from disk, use the firmware boot menu to select an
older generation. If the boot loader or ESP is damaged, boot the installer
image and reflash the device; reflashing erases device state and identity, so
issue a new enrollment token and re-enroll before resuming management.

## Recovery ladder and troubleshooting

1. **Automatic boot fallback.** Failed generations exhaust their counter and
   systemd-boot boots the previous blessed generation. The reconciler
   quarantines the failed closure, records the `boot_fallback` outcome/event/
   audit and moves the profile back. Re-delivery of the quarantined closure is
   refused with `gitops.pull_closure_quarantined`; release a new closure to
   retry.
2. **Inspect before acting.** Check `nod sync pull-status --json` for
   `boot_assessment.last_outcome` and `boot_change_pending`; check
   `private/boot-assessment.json` and `private/pull-local-rollback.json` for
   recorded outcomes/quarantine; check `journalctl -u nod-boot-check.service -u
   nod-boot-recover.service -u nod-daemon.service` and boot-loader entry
   counters under `/boot/loader/entries/nixos-*.conf` (`+n` tries left, `-n`
   used, or no suffix when blessed). Events and signed audit (`rollback`
   reason `boot_fallback`) confirm the recorded path; the Prometheus counter is
   `nod_boot_fallback_total`.
3. **Manual boot menu.** A local console or firmware boot menu can select a
   previous good generation if the automatic decision is not wanted. This is
   an operator action, not a nod adapter; no SSH path is added.
4. **Reflash.** The last-resort recovery is booting the installer and
   reflashing. It wipes state/identity and requires a new enrollment token;
   recover needed data and audit exports first where possible.

Residual risks documented for operators:

- A broken systemd-boot binary update is not covered by boot assessment.
- Power loss during an ESP vfat write can corrupt boot-loader files.
- If every generation is bad the device cannot self-recover; use the boot menu
  or reflash.
- Hangs that neither panic nor trip the optional hardware watchdog are not
  covered; the watchdog option is configuration for hardware validation
  (M3.2), not proven in the QEMU check.
- The proof is QEMU `x86_64-linux` only; real firmware quirks, hardware
  watchdogs and real kernel/initrd defects remain M3.2 validation. N-1 binary
  skew is covered by committed state fixtures, not by booting an old nod binary
  in a VM.

## Verification

- `module-eval`: disabled toplevel equality, boot counting/tries, kernel
  parameters, unit wiring and contract JSON, with a negative fixture per
  assertion.
- Flake check `boot-check-script`: pure fake-systemctl/efivar checks for tries
  left → reboot, tries used → no reboot, blessed → no reboot, restarting unit →
  failure, and recover exhaustion/fallback cases.
- `cargo test --test state_compat`: 7.2.1 private state fixtures.
- `vm-base-update`: two-VM proof of boot counting with
  `canTouchEfiVariables = false`, first boot/bless, v2 closure update with
  `boot_change_pending` and manual reboot, v3 initrd panic fallback with
  quarantine/event/audit/status/profile moved back, broken-nod live-switch
  recovery and fallback, and v5 opt-in automatic reboot with `boot_verified`.
  See [verification matrix](../verification-matrix.md) for the exact command
  and result.
