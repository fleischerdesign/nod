# nod — Device Images and Profiles Specification (Proposed)

> **Status:** Proposed — planning only for the device-profile phases; phase 3a
> (self-installing device image, M2.1) is implemented according to
> [ADR-096](../adr/096-self-installing-device-image.md). Phase 3b (remote
> enrollment and installer seed delivery) is implemented in M2.2; the profile
> phases remain proposed.
> **Date:** 2026-12-31
> **Related:** [product plan](../architecture/product-plan.md),
> [roadmap](../architecture/roadmap.md),
> [implementation roadmap](../architecture/implementation-roadmap.md),
> [ADR-021](../adr/021-day0-provisioning-and-scaffolding.md),
> [ADR-029](../adr/029-post-activation-health-verdicts.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md),
> [ADR-092](../adr/092-remote-device-enrollment.md),
> [ADR-096](../adr/096-self-installing-device-image.md),
> [day-0 provisioning](day0-provisioning-and-scaffolding.spec.md),
> [health verdicts](health-verdicts.spec.md),
> [remote enrollment](remote-enrollment.spec.md).

## Context and motivation

A user who knows containers but not Nix should be able to turn a container
image and a few settings into a managed device. In 7.1.1:

- `nod iso` builds a host's `isoImage`, but `LocalIsoBuilder` ignored
  `--format`: `raw-efi` and `qcow2` also built `isoImage`, contrary to AC2 of
  the [day-0 spec](day0-provisioning-and-scaffolding.spec.md); this defect is
  fixed in M1.1 (unreleased), where `iso`, `raw-efi` and `qcow2` select
  `config.system.build.isoImage`, `.raw` and `.qcow` and unsupported formats
  fail with a typed configuration error before Nix runs;
- there is no generic device image that installs itself to disk;
- there is no module that maps a container image to a complete system.

The format defect was independent of this proposal and is fixed; the
self-installing image (phase 3a, M2.1) is implemented and documented below as
a normative layout-v1 contract. The remaining phases below are still proposed.

## Relationship to existing capabilities and specifications

Reused, not duplicated: the image builder port (ADR-021), systemd unit health
checks and automatic rollback (ADR-029), and GitOps rollouts. A profile
produces an ordinary `nixosConfiguration`; there is no second deployment path.

## Goals and non-goals

### Goals

1. A bootable image that installs the system to disk and then (phase 3b)
   enrolls.
2. A profile module with a small typed interface: image reference, environment,
   volumes, ports and restart behaviour.
3. Container images pinned by digest, so a rollout is reproducible and a
   rollback restores the previous version.
4. A failing container produces an unhealthy verdict and triggers rollback.
5. Templates (web page, signage, gateway, small server) as thin layers over
   profiles, not as special cases in the core. "Show a web page" comes first,
   because it needs only an address.

### Non-goals and limits

- No container orchestration across devices.
- No ARM or SD images in the first slice; `x86_64-linux` comes first.
- Rollback restores the system and container version, not application data.
- Layout v1 has no Disko, no ISO replacement, no automatic rollback/recovery
  in the installer and no bit-for-bit reproducibility claim.
- No private keys, SSH host keys, machine-id or reusable enrollment tokens in
  a distributed image. M2.2 (phase 3b) implements seed tokens on the installer
  medium and remote enrollment.

## Design

### NixOS module and configuration

The profile is an optional module. It must evaluate without nod-specific tools
and keep generated configuration readable, so a user can take it over by hand.
Container health maps to `requiredUnits` and the existing systemd checks where
possible.

## Phase 3a — Self-installing device image (layout v1, M2.1)

This section is normative for the implemented `nod.deviceImage` module and
`nod-image-install` installer script (ADR-096). Phase 3a builds an offline
installer medium that installs the payload host to a disk and boots it. It
does not claim remote enrollment; that is phase 3b (M2.2).

### Module contract (`options.nod.deviceImage`)

The module is imported from `modules/nixos/default.nix` and is off by default.

| Option | Type / default | Contract |
|---|---|---|
| `enable` | bool, `false` | Enables payload defaults, assertions and raw/qcow build outputs. Disabled hosts have no `system.build.raw`/`qcow` attributes and an unchanged toplevel. |
| `baseName` | string matching `^[A-Za-z0-9._-]{1,64}$`, default `nod-${networking.hostName}` | Base name of the output directory and image file. |
| `install.targetDevice` | `null` or string matching `^/dev/[^[:space:]]+$`, default `null` | Explicit whole target disk; `null` selects the single eligible disk automatically. |
| `install.unattended` | bool, `false` | Proceed without interactive `erase <name>` confirmation. |
| `install.overwrite` | enum `empty-only` \| `allow`, default `empty-only` | Whether a non-empty target disk may be erased. `allow` requires `install.unattended = true` (asserted). |
| `install.afterInstall` | enum `reboot` \| `poweroff`, default `reboot` | Action after a successful installation. Already-installed targets always power off. |
| `install.minDiskSizeMiB` | `null` or positive int, default `null` | Minimum target disk size. `null` derives `ceil(payload NAR size * 1.3 + ESP size + 1 GiB)` from `closureInfo/total-nar-size`; the effective integer is written to `install.json` and the manifest. |
| `layout.espSizeMiB` | int `128..=4096`, default `512` | Target partition 1 size. |
| `layout.espLabel` | string matching `^[A-Z0-9_-]{1,11}$`, default `NOD-ESP` | Target ESP filesystem label; must not be `ESP` (asserted; `make-disk-image.nix` reserves it for the installer ESP). |
| `layout.rootLabel` | string matching `^[a-z0-9_-]{1,16}$`, default `nod-root` | Target root filesystem label; must not be `nod-installer` or `nixos` (asserted). |

When enabled, the payload host gets `mkDefault` configuration:

- `fileSystems."/"` mounts `/dev/disk/by-label/<rootLabel>` with `ext4`;
- `fileSystems."/boot"` mounts `/dev/disk/by-label/<espLabel>` with `vfat` and
  option `umask=0077`;
- `boot.loader.systemd-boot.enable = true`, `boot.loader.grub.enable = false`,
  `boot.loader.efi.canTouchEfiVariables = false`.

Assertions run only when enabled:

- platform is `x86_64-linux`;
- systemd-boot is enabled, GRUB disabled, EFI variables are not touched;
- `/` and `/boot` match the layout labels/types (the image owns the disk
  layout; hardware configuration by-UUID mounts must go);
- `espLabel != "ESP"` and `rootLabel` is neither `nod-installer` nor `nixos`;
- `nod.node.identity.nodeId == null`;
- none of `nod.node.identity.keyPath`, `nod.node.enrollment.tokenFile`,
  `nod.node.cache.signingKeyPaths`, cache S3 `accessKeyIdFile` /
  `secretAccessKeyFile`, or `nod.daemon.environmentFiles` point into
  `/nix/store`;
- `install.overwrite == "allow"` requires `install.unattended`.

Build outputs are plain `system.build.raw` and `system.build.qcow` definitions
(not `mkDefault`), so a conflicting user definition fails loudly. `raw` is
`make-disk-image.nix` with the minimal installer configuration, `format =
"raw"`, `partitionTableType = "efi"`, `label = "nod-installer"`, `diskSize =
"auto"`, `additionalSpace = "512M"`, `copyChannel = false`. `qcow` converts
that raw image once with `qemu-img convert -f raw -O qcow2`.

Each output directory contains `<baseName>.img` (raw) or `<baseName>.qcow2`
(qcow2), `nod-image.json`, and `SHA256SUMS` (standard `sha256sum -c` format).

### Installer contract

The installer system is a separate minimal closure evaluated from
`modules/nixos/device-image/installer.nix` with the payload toplevel in
`system.extraDependencies`. It:

- imports `profiles/all-hardware.nix` and mounts `/` from
  `/dev/disk/by-label/nod-installer` (the installer ESP is not mounted at
  runtime);
- uses systemd-boot with `boot.loader.systemd-boot.editor = false`;
- has console on `tty0` and `ttyS0`;
- locks root, disables SSH, DHCP/interfaces and documentation, and forces empty
  Nix substituters;
- writes `/etc/nod-image/install.json` with schema `nod-image-install/v1`,
  effective layout/install settings (including resolved `minDiskSizeMiB`),
  payload path, `imageId`, `layoutVersion = 1`, and `guardPaths`;
- runs `nod-image-install.service` once after `local-fs.target`, with output on
  journal and console. Interactive mode uses `StandardInput=tty-force` and
  `TTYPath=/dev/tty1` and disables getty on tty1.

### State machine and safety rules

1. **Medium**: resolve the root source, its whole disk (`lsblk PKNAME`) and
   verify the root filesystem label is `nod-installer`. Failure is
   `reason=not-installer-medium` or `reason=medium-unknown` at `stage=medium`.
2. **Select**: parse `lsblk -J -b` metadata and choose one target.
   - Explicit `install.targetDevice` must resolve to a whole writable disk,
     not the medium, and be at least the minimum size.
   - Auto selection considers whole disks only and excludes read-only,
     removable/hotplug, the medium, loop/ram/zram/sr, `mmcblk*boot*`/`*rpmb*`,
     and too-small disks. Zero candidates refuses `no-target`; more than one
     refuses `ambiguous-target` and lists candidates.
3. **Classify** the target before any write: `busy` (mounted/swap/dm/md/LVM or
   sysfs holders), `installed-same` (`nod-root` marker plus
   `/var/lib/nod-image/installed.json` with matching `imageId`),
   `partial-same` (`installing.json` with matching `imageId`), `empty` (no
   partitions and no `wipefs --no-act` signatures), or `non-empty`. Marker
   checks mount the target root read-only with `noload`.
4. **Decide**:
   - `installed-same` never writes: print `already installed, remove medium`,
     report `result=already-installed reason=installed-same stage=classify`,
     and power off.
   - `busy` refuses `target-busy` at `stage=classify`.
   - `non-empty` with `overwrite = "empty-only"` refuses `target-not-empty` at
     `stage=confirm`.
   - Unattended proceeds for `empty`, `partial-same`, or `non-empty` when
     `overwrite = "allow"`.
   - Interactive mode shows model, serial, size, state and partitions, and
     requires typing exactly `erase <disk-name>` on tty1; a mismatch refuses
     `confirmation-mismatch` at `stage=confirm`.
5. **Partition** (`stage=partition`): `wipefs -a`, `sgdisk --zap-all`, GPT with
   partition 1 at 1 MiB for `espSizeMiB` sectors, type `ef00`, name `nod-esp`;
   partition 2 to end of disk, type `8304`, name `nod-root`; update the kernel
   table (`partx -u`), `udevadm settle`, resolve partitions by partition label
   via `lsblk`.
6. **Format** (`stage=format`): `mkfs.vfat -F32 -n <espLabel>`,
   `mkfs.ext4 -F -L <rootLabel>`, mount root at `/mnt` and ESP at
   `/mnt/boot`, write `/mnt/var/lib/nod-image/installing.json`, sync.
7. **Install** (`stage=install`): run the installer closure's `nixos-install
   --root /mnt --system <payload> --no-root-passwd --no-channel-copy
   --substituters ""` offline.
8. **Verify** (`stage=verify`): check `nix path-info --store /mnt -r <payload>`,
   `/mnt/boot/EFI/BOOT/BOOTX64.EFI`, a loader entry under
   `/mnt/boot/loader/entries/*.conf`, and absence of `/mnt/var/lib/nod`, node
   keys, token paths and all `guardPaths`. `nixos-install` runs target
   activation/tmpfiles through `nixos-enter`, which can create empty declared
   state directories (for example `/var/lib/nod/private`); the installer
   removes guard paths that contain only directories before verification, while
   any non-empty guard path stays and fails `secret-present`. Write
   `installed.json` (imageId, payload, `layoutVersion: 1`, `installedAt`,
   `targetSerial`) and rename it over the installing marker, sync, unmount.
9. **Finish** (`stage=finish`): report the result line. On success reboot or
   power off per `install.afterInstall`. Refusals and failures leave the
   message on screen; there is no rollback. A failed install leaves
   `installing.json`, so a retry classifies the disk `partial-same`.

### Result line and codes

The installer reports one line on serial, tty1 and journal:

```text
nod-install: result=<installed|already-installed|refused|failed> reason=<code> stage=<stage>
```

Stages: `medium`, `select`, `classify`, `confirm`, `partition`, `format`,
`install`, `verify`, `finish`.

| Result | Reason codes |
|---|---|
| `installed` | `ok` |
| `already-installed` | `installed-same` |
| `refused` | `not-installer-medium`, `medium-unknown`, `no-target`, `ambiguous-target`, `target-not-found`, `target-not-disk`, `target-read-only`, `target-is-medium`, `target-too-small`, `target-busy`, `target-not-empty`, `confirmation-mismatch` |
| `failed` | `command-failed`, `partition-missing`, `install-failed`, `verify-failed`, `secret-present` |

The script also has a pure `--plan-only --lsblk-json FILE --config FILE
--medium PATH [--probe-json FILE]` mode that prints a JSON plan
(`schema: nod-image-plan/v1`) with `decision`, `reason`, `stage`, `medium`,
`target`, `targetState`, `candidates`, `overwrite`, `unattended`,
`minDiskSizeMiB` and `confirmation`; it never writes to disks.

### Manifest (`nod-image.json`, schema `nod-image/v1`)

| Field | Value |
|---|---|
| `schema` | `"nod-image/v1"` |
| `layoutVersion` | `1` |
| `format` | `"raw"` or `"qcow2"` |
| `file` | `<baseName>.img` or `<baseName>.qcow2` |
| `imageId` | 32-character payload toplevel Nix store hash |
| `baseName`, `hostName` | Configured image base name and payload host name |
| `payload`, `installer` | Payload and installer toplevel store paths |
| `layout` | `{ espSizeMiB, espLabel, rootLabel }` |
| `install` | `{ targetDevice, unattended, overwrite, afterInstall, minDiskSizeMiB }` with the resolved integer minimum |
| `trust` | Public material only: `node.trustAnchors`, `enrollment.{coordinatorNodeId,trustAnchor}`, `coordinator.{nodeId,trustAnchor}`, `policy.trustAnchors`, `store.trustedNixKeys`, `cache.trustedNixKeys`, `nix.trustedPublicKeys` |

`SHA256SUMS` covers the image file and `nod-image.json`. ADR-091
authorization keys are not part of layout v1.

### Root of trust and enrollment boundary

The image contains public material only: no node private key, SSH host keys,
machine-id or reusable enrollment token. First boot creates the node key at
`nod.node.identity.keyPath` (default `/var/lib/nod/private/node.key`, mode
0600, owner `nod`) and `installed.json` records `installedAt`. The self-hosted
local build is ADR-091's "insert keys locally" path. M2.1 does not claim
enrollment: M2.2 (phase 3b) implements installer seed delivery at
`/nod-seed/enrollment.token` (medium ESP), display codes and remote enrollment.
The installer copies a valid seed to `<target>/var/lib/nod/private/enrollment.token`
(mode 0600, owner `nod`) after the guard-path check and before the installed
marker rename; the medium keeps its seed for further devices.

### CLI and configuration mirror

`nod iso` keeps `--format iso` on `config.system.build.isoImage` unchanged.
For `raw-efi`/`qcow2`, nod does not refuse before the build (preserving M1.1
and `nixos-generators` compatibility); when the build fails and the host has
`config.nod.deviceImage.enable == false`, the CLI attaches the hint
`set nod.deviceImage.enable = true or provide your own image module`.
`NodConfig` includes a strict camelCase `DeviceImageConfig` plain-data mirror
with serde defaults; unknown fields and invalid enum values are rejected.

### Layout v1 limits

- `x86_64-linux` UEFI only; no ARM/SD images.
- No Disko, no ISO replacement (the installer medium is a separate ext4/ESP
  NixOS system, not `isoImage`).
- No bit-for-bit reproducibility claim; `SHA256SUMS` describes the produced
  files, not a reproducibility promise across rebuilds.
- No installer rollback/recovery; a partially written target requires a retry
  or manual wipe. Automatic selection requires exactly one eligible disk.
- No private keys/tokens baked into the image; seed tokens are delivered on
  the installer medium ESP by the operator, never built into the image.

### Phase 3b — Enrollment seed and first-boot UX (M2.2 implemented)

The installer reads an optional seed token from the installer medium ESP at
`/nod-seed/enrollment.token` (resolved from the medium disk via `lsblk`; an
existing ESP mount such as systemd's `/boot` auto-mount is read directly,
otherwise the ESP is mounted read-only temporarily and unmounted during
cleanup), validates schema version 1, `kind = "batch"`, the image's enrollment pin
(`enrollmentPin` in install.json from the configured coordinator pin) and
non-expiry (seconds/JSON field bounds; invalid seeds refuse `seed-invalid`
before any disk write), and keeps the medium seed for further devices. After
`nixos-install`, guard-path verification and before the installed marker
rename, it copies a valid seed to
`/mnt/var/lib/nod/private/enrollment.token` with mode `0600` and owner
`nod:nod` (creating `0750`/`0700` state/private directories for the target
`nod` user), leaving no token in `/nix/store` or the image root filesystem.
qcow2 seed-token delivery is not supported (seed semantics apply to the
raw/medium path). Display codes, coordinator enrollment, pending/status/console
output and retry behavior follow
[ADR-092](../adr/092-remote-device-enrollment.md) and
[remote-enrollment.spec.md](remote-enrollment.spec.md). The `nod-image-install`
script also exposes a pure `--validate-seed FILE --enrollment-pin PIN
[--now EPOCH]` check used by `device-image-plan` tests; `node.install.json`
carries `enrollmentPin`.

## Delivery phases and proof strategy

1. **Format fix (done in M1.1, unreleased):** honour `--format` or return a
   typed error; unit tests.
2. **Profile:** container module and health mapping; VM test with a working and
   a broken image, including automatic rollback.
3. **Self-installing image (M2.1, phase 3a done; M2.2, phase 3b seed done):**
   phase 3a provides the layout-v1 module/installer, pure plan check, module
   evaluation checks and `tests/nixos/vm-image-install.nix` (raw/qcow2 medium,
   blank target, installed-same, non-empty refusal, ambiguous target, image
   scan). Phase 3b implements installer seed validation/copy (seeded P1
   medium in `vm-image-install`, pure seed checks in `device-image-plan`) and
   the remote enrollment flow in `vm-enrollment`; the full profile/UI demo
   follows in M2.3/M3.
4. **Hardware:** the full demo on the reference device.

## Trust, security, policy, approvals and audit

- A distributed image contains no private key, and preferably no reusable
  token.
- The image carries the keys the device will obey, so the customer must be able
  to verify it or insert the keys locally.
- Registry credentials use the existing secret backends and never enter the Nix
  store.
- Overwriting a disk requires explicit confirmation or an explicit unattended
  setting.

## Observability and errors

Errors name the setting that caused them. Raw Nix output stays available as
detail but is not the primary message.

## Risks and open product decisions

- Podman or Docker as the runtime?
- Which device is the reference hardware?
- Offline devices: are container images part of the closure, or pulled on the
  device? The closure route reuses verified distribution but grows the store.
