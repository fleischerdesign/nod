# ADR-096: Self-Installing Device Image (Layout v1)

- **Status:** Accepted — implemented in M2.1 (`nod.deviceImage`)
- **Date:** 2026-12-31
- **Deciders:** maintainers
- **Related:** ADR-021 (day-0 provisioning and scaffolding), ADR-057 (real NixOS
  VM verification), ADR-069 (coordinator/self-hosted boundary), ADR-091
  (customer-held deployment authorization), ADR-092 (remote device enrollment),
  [device images and profiles specification](../spec/device-images-and-profiles.spec.md),
  [day-0 specification](../spec/day0-provisioning-and-scaffolding.spec.md)

## Context

M1.1 fixed `nod iso --format` so the CLI maps `raw-efi` and `qcow2` to
`config.system.build.raw` and `config.system.build.qcow`. It did not provide a
generic image that installs a host's system to a disk and boots it: a user
still had to build a custom image module or use an external installer.

The first demo needs a prepared image that can be written to a USB disk, booted
on a blank machine, installed offline and booted again as the managed device.
ADR-091 and ADR-092 require the image to carry public trust material only: a
distributed image must not contain private node keys, SSH host keys or reusable
enrollment tokens. Disk wiping must remain an explicit target-boot installer
operation, not a Rust `nod` command (day-0 spec AC3).

Layout v1 deliberately targets the simplest useful path: one `x86_64-linux`
UEFI disk with a GPT partition table, ext4 root and FAT32 ESP, a separate
minimal installer closure, and systemd-boot. It does not add Disko, ARM/SD
images, ISO replacement or a bit-for-bit reproducibility promise.

## Decision

### 1. `nod.deviceImage` NixOS module

Add `modules/nixos/device-image.nix`, imported by `modules/nixos/default.nix`,
with off-by-default options under `nod.deviceImage`:

| Option | Type / default | Meaning |
|---|---|---|
| `enable` | bool, `false` | Build self-installing image outputs for this host. |
| `baseName` | regex `^[A-Za-z0-9._-]{1,64}$`, default `nod-${hostName}` | Image directory/file base name. |
| `install.targetDevice` | null or `/dev/...`, default `null` | Explicit whole target disk; null selects the single eligible disk. |
| `install.unattended` | bool, `false` | Skip the interactive `erase <name>` confirmation. |
| `install.overwrite` | `empty-only` (default) or `allow` | Whether a non-empty target may be erased; `allow` requires `unattended = true`. |
| `install.afterInstall` | `reboot` (default) or `poweroff` | Action after a successful install. |
| `install.minDiskSizeMiB` | null or positive int, default `null` | Minimum target size; null derives `payload NAR * 1.3 + ESP + 1 GiB`. |
| `layout.espSizeMiB` | int 128..4096, default `512` | Target ESP size. |
| `layout.espLabel` | regex `^[A-Z0-9_-]{1,11}$`, default `NOD-ESP` | Target ESP filesystem label; must not be `ESP`. |
| `layout.rootLabel` | regex `^[a-z0-9_-]{1,16}$`, default `nod-root` | Target root filesystem label; must not be `nod-installer` or `nixos`. |

When enabled, the payload host gets `mkDefault` root/boot mounts by label
(ext4 / vfat `umask=0077`), systemd-boot enabled with GRUB disabled and
`boot.loader.efi.canTouchEfiVariables = false`. Assertions only when enabled
require `x86_64-linux`, a matching boot configuration and filesystems, label
uniqueness, no pinned node id (`nod.node.identity.nodeId = null`), no identity
key, enrollment token, cache signing key, S3 credential file or daemon
environment file pointing into `/nix/store`, and `overwrite = "allow"` only
with `unattended = true`. The disk layout belongs to the image: hardware
configuration by-UUID mounts must be removed.

When enabled the module owns plain (non-`mkDefault`) `system.build.raw` and
`system.build.qcow` definitions. Stock nixpkgs 26.11 has no such attributes
(only `system.build.images.*`), so nod can own these names; a user definition
of the same attribute fails loudly. Disabled hosts have no `raw`/`qcow`
attributes and an unchanged toplevel.

Each output directory contains `<baseName>.img` or `<baseName>.qcow2`,
`nod-image.json` (schema `nod-image/v1`) and `SHA256SUMS`. `raw` is produced
by `lib/make-disk-image.nix` with the installer configuration, `format =
"raw"`, `partitionTableType = "efi"`, `label = "nod-installer"`,
`diskSize = "auto"`, `additionalSpace = "512M"`, `copyChannel = false`. `qcow`
converts that raw image once with `qemu-img convert -f raw -O qcow2` (single
build source).

### 2. Minimal installer system and install script

`modules/nixos/device-image/installer.nix` evaluates a separate minimal NixOS
system with the payload toplevel in `system.extraDependencies`. It imports
`profiles/all-hardware.nix`, mounts `/` from `/dev/disk/by-label/nod-installer`
(the installer ESP is not mounted at runtime), starts console on tty0 and
ttyS0, uses systemd-boot with the boot editor disabled, locks root, disables
SSH, DHCP/interfaces and documentation, forces empty substituters, and embeds
`/etc/nod-image/install.json`.

A oneshot `nod-image-install.service` runs after `local-fs.target`; in
interactive mode it uses `StandardInput=tty-force` and `TTYPath=/dev/tty1`
with getty on tty1 disabled. The shell script
`modules/nixos/device-image/nod-image-install.sh` is shellcheck-clean and
handles selection, classification, confirmation, partitioning, formatting,
offline `nixos-install` (`--no-root-passwd --no-channel-copy --substituters ""`),
verification, state markers and result reporting. A pure
`--plan-only --lsblk-json` mode exercises the same selection and classification
logic without touching disks.

### 3. Layout v1

Target disk layout:

- Partition 1: start 1 MiB, size `espSizeMiB`, GPT type `ef00`, name `nod-esp`;
  FAT32 filesystem label `layout.espLabel`.
- Partition 2: remainder of the disk, GPT type `8304`, name `nod-root`; ext4
  filesystem label `layout.rootLabel`.
- Systemd-boot on the ESP with `canTouchEfiVariables = false`, falling back to
  `EFI/BOOT/BOOTX64.EFI` and loader entries for the installed generation.

Installer state markers under `/var/lib/nod-image/`:

- `installing.json` written before `nixos-install` (imageId, payload,
  layoutVersion, startedAt, targetSerial).
- `installed.json` atomically renamed from the installing marker after
  verification (imageId, payload, layoutVersion 1, installedAt, targetSerial).
- The marker `imageId` is the 32-character Nix store hash of the payload
  toplevel.

### 4. Selection, classification and safety rules

1. Find the boot medium from the root source (`findmnt` -> `lsblk PKNAME`) and
   verify the root filesystem label is `nod-installer`.
2. Collect `lsblk -J -b` disk metadata (name, path, type, removal/read-only,
   size, model, serial, hotplug, mounts, fstype, label, partition table/type).
3. Choose the target: explicit `targetDevice` (whole writable disk, not the
   medium, large enough) or the single eligible auto candidate (whole disks
   only; excludes read-only, removable, hotplug, the medium, loop/ram/zram/sr,
   `mmcblk*boot*`/`*rpmb*`, and too-small disks). Zero candidates refuses
   `no-target`; more than one refuses `ambiguous-target` listing candidates.
4. Classify the target as `installed-same`, `partial-same`, `empty`,
   `non-empty` or `busy` (mounted, swap, dm/md/LVM/holders). Marker files are
   read read-only (`ro,noload`); installed-same is never written.
5. `installed-same` reports "already installed, remove medium" and powers off.
   `busy` is refused. `non-empty` requires `overwrite = "allow"`. Unattended
   proceeds for empty/partial-same (or non-empty with `allow`); interactive
   shows model/serial/size/state/partitions and requires typing
   `erase <name>` on tty1.
6. Before writing: wipe signatures (`wipefs -a`), zap (`sgdisk --zap-all`),
   create the GPT layout, update the kernel partition table and resolve
   partitions by partition label via `lsblk`.
7. Format, mount `/mnt` and `/mnt/boot`, write `installing.json`.
8. Run `nixos-install --root /mnt --system <payload> --no-root-passwd
   --no-channel-copy --substituters ""` offline via the installer closure.
9. Verify `nix path-info --store /mnt -r <payload>`,
   `/mnt/boot/EFI/BOOT/BOOTX64.EFI`, a loader entry, and absence of
   `/mnt/var/lib/nod`, node keys, token paths and other guard paths.
   Because `nixos-install` runs target activation/tmpfiles through
   `nixos-enter`, empty declared state directories (for example
   `/var/lib/nod/private`) created there are removed before verification if
   they contain only directories; any non-empty guard path remains and fails
   verification. Rename the marker to `installed.json`, sync and unmount.
10. Report one line `nod-install: result=<installed|already-installed|refused|failed>
    reason=<code> stage=<stage>` on serial/tty1/journal. Success reboots or
    powers off per `afterInstall`; refusals/failures leave the message on
    screen with no rollback. A failed install leaves `installing.json` so a
    retry is classified `partial-same`.

### 5. Root of trust and enrollment boundary

The image contains only public material. The manifest `trust` section records
node trust anchors, enrollment coordinator node id/trust anchor, coordinator
node id/trust anchor, policy trust anchors, store and cache trusted Nix keys,
and `nix.settings.trusted-public-keys`. ADR-091 authorization keys are not
part of layout v1. Node keys, SSH host keys, machine-id and any enrollment
token are created on the target's first boot, never baked into the image.
Self-hosted local builds are the ADR-091 "insert keys locally" path.

M2.1 does not claim enrollment. M2.2 (phase 3b) owns the seed token at
`/nod-seed/enrollment.token`, display code and remote enrollment.

### 6. Manifest (`nod-image.json`, schema `nod-image/v1`)

| Field | Meaning |
|---|---|
| `schema` | `nod-image/v1` |
| `layoutVersion` | `1` |
| `format`, `file` | `raw`/`<baseName>.img` or `qcow2`/`<baseName>.qcow2` |
| `imageId` | 32-character payload toplevel Nix store hash |
| `baseName`, `hostName` | Image base name and payload host name |
| `payload`, `installer` | Payload and installer toplevel store paths |
| `layout` | `espSizeMiB`, `espLabel`, `rootLabel` |
| `install` | `targetDevice`, `unattended`, `overwrite`, `afterInstall`, resolved `minDiskSizeMiB` |
| `trust` | Public material listed in section 5 only |

`SHA256SUMS` covers the image file and `nod-image.json` (standard
`sha256sum` format).

### 7. Rust and CLI

`nod_domain::config::NodConfig` gains a strict plain-data
`DeviceImageConfig` mirror (camelCase, serde defaults, unknown fields rejected)
for host discovery. `nod iso` still maps `iso` to `isoImage` unchanged and does
not refuse `raw-efi`/`qcow2` before building (preserving M1.1 and
`nixos-generators` compatibility). When a `raw-efi`/`qcow2` build fails and
the host has `deviceImage.enable = false`, the CLI attaches the hint
`set nod.deviceImage.enable = true or provide your own image module`.

## Consequences

- A host with the module enabled produces raw and qcow2 installer media whose
  contents are tested from a blank disk to a booted managed system in
  `tests/nixos/vm-image-install.nix`.
- Security and safety rules are enforced both at Nix evaluation/assertions and
  at runtime before any write; the installed-same path provably does not write
  to the target.
- The image is not bit-for-bit reproducible across rebuilds (build timestamps,
  filesystem identifiers and Nix store paths of the installer/machine-id paths
  are not promised as a reproducibility contract); only `SHA256SUMS` describes
  the produced files.
- No Disko, ARM/SD images, ISO replacement, rollback, recovery or hardware
  attestation. `nod` CLI still never wipes disks; installation is an explicit
  target-boot action from the image.
- The first boot creates the node key; enrollment remains M2.2 (phase 3b).
- Compatibility contract: layout v1 is the on-disk and manifest format above;
  future changes to partition layout, marker fields or manifest schema require
  a new layout/schema version.

## Rejected alternatives

- **Build images with Disko or `nixos-generators` only.** Disko is not a
  dependency of the demo and does not provide the installer safety state
  machine; `nixos-generators` only maps attributes and would not own a minimal
  installer closure or manifest/trust checks.
- **Pin a node identity in the image.** One leaked image would share a key
  across devices; ADR-064/092 require per-device first-boot keys.
- **Include an enrollment token or SSH key in the image.** Security review
  rejects reusable credentials in a distributed image; M2.2 handles batch token
  delivery.
- **Wipe disks from a Rust `nod` command.** Day-0 AC3 forbids disk-wiping
  commands; installation runs from the booted image where the operator or
  unattended setting is on the target.
- **Overwrite any disk automatically.** Non-empty disks require explicit
  `overwrite = "allow"` and, unless unattended, typing the disk name.
- **Use stock `make-disk-image.nix` ESP label directly.** make-disk-image
  hard-codes `ESP` for the installer ESP; target labels are distinct and
  asserted.
- **Claim ARM/SD, ISO, rollback or bit-for-bit reproducibility in layout v1.**
  Those need separate design and proof.
