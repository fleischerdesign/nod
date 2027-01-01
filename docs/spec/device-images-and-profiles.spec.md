# nod — Device Images and Profiles Specification

> **Status:** Phase 2a (device-profile module, M2.3) and phase 2b (container
> health, automatic device-local rollback, readable errors and offline
> catch-up, M2.4) are implemented according to
> [ADR-097](../adr/097-device-profile-module.md) and
> [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md).
> Phase 3a (self-installing device image, M2.1) is implemented according to
> [ADR-096](../adr/096-self-installing-device-image.md). Phase 3b (remote
> enrollment and installer seed delivery) is implemented in M2.2.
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
> [ADR-097](../adr/097-device-profile-module.md),
> [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md),
> [ADR-099](../adr/099-device-base-and-runtime-update-path.md),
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
device-profile module (phase 2a, M2.3), phase 2b (health, rollback, readable
errors and offline catch-up, M2.4), the self-installing image (phase 3a, M2.1)
phase 3b (M2.2) and Phase 4 (base/runtime update path, DEC-4) are implemented
and documented below as normative contracts. Later phases remain proposed.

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

## Phase 2a — Device profile module (M2.3)

This section is normative for the implemented `nod.deviceProfile` module
(ADR-097). Phase 2b (container health mapped to checks, automatic rollback,
readable errors and offline catch-up) is normative in the next section
(ADR-098).

### Module contract (`options.nod.deviceProfile`)

The module is `modules/nixos/device-profile.nix`, imported from
`modules/nixos/default.nix`, and is off by default. It is a pure NixOS module:
evaluation works with plain `nix eval`/`nixos-rebuild` and no nod tools, and
rendered configuration uses upstream `virtualisation.oci-containers` with
Podman plus `systemd.services.podman-*`. Disabled hosts emit no profile
settings and their toplevel drv path equals a host with the module disabled via
`disabledModules`. The module has no dependency on `nod.deviceImage`, does not
change `nod.healthChecks`, and `.nod.toml` cannot override profile options.

| Option | Type / default | Contract |
|---|---|---|
| `enable` | bool, `false` | Enables the profile; requires at least one container. Setting `containers` while disabled fails an assertion. |
| `image.name` | string, `""` | Fully qualified lowercase image name without tag/digest: `<registry>/<repository>`, max 255 characters. Registry is `localhost[:port]`, dotted domain with optional port, or `host:port`; path segments are lowercase. |
| `image.digest` | null or `sha256:<64 lowercase hex>`, `null` | Required for pulled images; exactly one of `digest` and `archive` must be set. The hint names `skopeo inspect --format '{{.Digest}}' docker://<name>:<tag>`. |
| `image.archive` | null or Nix-store path, `null` | Opt-in archive mode: in-store OCI/docker archive loaded with upstream `imageFile`, `pull = "never"`, image reference `<name>:<tag>`. `digest` must be null and `tag` is required. |
| `image.tag` | null or Docker tag, `null` | Docker tag grammar `^[A-Za-z0-9_][A-Za-z0-9._-]{0,127}$`. Metadata only for pulled images (never used in the pulled reference); required in archive mode. |
| `registryAuth` | null or `{ registry, username, passwordFile }`, `null` | Optional login for pulled images only (asserted against archive mode). `registry` defaults to the registry part of `image.name`; `username` is not secret. `passwordFile` is a runtime path string (absolute, safe characters, not `/nix/store`; Nix path literals are rejected). Maps to upstream `login.*`; the password is read at service start and never enters the store, evaluation or logs. |
| `environment` | attrsOf string, `{}` | Non-secret environment applied to every container. Keys match `^[A-Za-z_][A-Za-z0-9_]*$`; values appear in the store, unit and discovery. |
| `environmentFiles` | list of runtime path strings, `[]` | Same path rules as `passwordFile` (no `/nix/store`, path literals rejected); passed as upstream `--env-file`. Works with any secret backend. |
| `stateDir` | path string matching `^/[A-Za-z0-9._/-]+$`, default `/var/lib/nod-profile` | Must not be `/`, `/nix/store` or under `/var/lib/nod`. tmpfiles creates it (0755 root), per-container directories (0755 root) and volume directories (0750 owned by container `uid:gid` or root). |
| `containers.<name>` | attrsOf submodule, `{}` | Container name matches `^[a-z]([a-z0-9-]{0,30}[a-z0-9])?$`; unit `podman-<name>.service`. At least one container is required when enabled. |
| `containers.<name>.command` | null or list of strings, `null` | Upstream `cmd`; null uses image default. |
| `containers.<name>.entrypoint` | null or string, `null` | Upstream `entrypoint`. |
| `containers.<name>.ports` | list of `{ container, host, protocol, address }`, `[]` | `container` 1..65535; `host` defaults to `container`; `protocol` is `tcp` (default) or `udp`; `address` is an IPv4 literal defaulting to `127.0.0.1`. Only allowed with `network = "bridge"`. No duplicate `(address, host, effective protocol)`. Publishing never modifies `networking.firewall`. |
| `containers.<name>.volumes.<v>` | attrsOf submodule, `{}` | Volume name matches `^[a-z][a-z0-9_-]{0,62}$`; `path` is absolute, not `/`, without `:`; `readOnly` defaults to false. Container paths must be unique per container. Maps to `<stateDir>/<container>/<v>:<path>[:ro]`. |
| `containers.<name>.user` | null or `{ uid, gid }`, `null` | `uid`/`gid` in 0..4294967294; maps to `-u uid:gid`. Null uses image default. |
| `containers.<name>.network` | `bridge` (default), `host`, `none` | Maps to upstream `networks` (`[]`, `["host"]`, `["none"]`). Only `bridge` allows `ports`. |
| `containers.<name>.restart` | `always` (default), `on-failure`, `never` | `systemd` `Restart=` at `mkOverride 90` (`always`/`on-failure`/`no`). `always`/`on-failure` add `RestartSec=2s`, `RestartSteps=6`, `RestartMaxDelaySec=60s`, `startLimitIntervalSec=0` so systemd never gives up retrying. `never` adds no backoff and no start limit. |
| `containers.<name>.resources.memoryMiB` | null or int 16..1048576, `null` | Adds upstream extra option `--memory=<n>m`. |

When enabled, `virtualisation.oci-containers.backend` is set with
`mkDefault "podman"` and an assertion requires Podman (Docker is not supported
in this slice; no rootless mode). Pulled images use
`<name>@sha256:<digest>` and `pull = "missing"` (never `tag@digest`). Archive
mode uses upstream `imageFile` with `pull = "never"` and `<name>:<tag>`.
Rendered containers are readable upstream `virtualisation.oci-containers`
entries under `podman-<name>.service`.

### Assertions

Assertions run when enabled (except the disabled-with-containers check):
at least one container; backend is Podman; image name format; digest required
unless archive; exactly one of digest/archive; digest and tag grammar; tag
required with archive; no registryAuth with archive; no `/nix/store` paths for
`passwordFile`, `environmentFiles` or `stateDir`; `stateDir` not `/`; `stateDir`
not under `/var/lib/nod`; environment key grammar; container name grammar;
ports only with bridge; IPv4 port address; unique port `(address, host,
protocol)`; volume name grammar; unique container volume paths. Messages name
`nod.deviceProfile...` and include a hint, following the `nod.deviceImage`
style. Nix types reject Nix path literals for runtime path options and validate
enum/range/format types.

### Rust mirror and proof

`NodConfig` carries a strict camelCase `DeviceProfileConfig` mirror
(`#[serde(default)]`, camelCase submodules, enums for network/restart/protocol,
no floats, archive as `Option<String>`). `tests/fixtures/device-profile.nod.json`
is shared by Rust tests and the `module-eval` check (full payload round trip,
unknown field and bad enum rejection, missing field defaults, and equality with
evaluated `config.nod.deviceProfile`). `module-eval` also proves the disabled
toplevel drv path equals the module-disabled baseline, exact rendered
oci-containers/login/restart/tmpfiles fields, no extra firewall ports, archive
mode fields, one negative fixture per assertion message, and that a `./pw` path
literal for `passwordFile` is refused (`builtins.tryEval`).

The VM check `vm-device-profile` runs two offline nodes (`registry` with a
CNCF distribution registry, test CA TLS and runtime htpasswd; `device` with
firewall on, ~1.5 GiB RAM and no nod daemon) and proves: boot without secrets
fails login and retries without staying failed; runtime secret files enable the
pinned digest and serve v1 on loopback with uid 1000, a 64 MiB memory limit and
1000:1000 persistent volume files; another node reaches host port 8081
(`0.0.0.0`) but not port 8080 (loopback default); `podman kill` restarts and
increments the persistent counter; moving the v1 tag to v2 and removing the
local image still pulls the pinned v1 digest; a v2 specialization runs the new
image while keeping data; switching back to the booted v1 with the registry
stopped starts offline from the local image; an archive specialization loads
the store archive offline; random secrets are absent from `journalctl -b`,
`systemctl show` and `/etc`, `/run/containers/0/auth.json` is root-only 0600,
and the nod package is not in `nix-store -qR /run/current-system`.

### Limits and deferred decisions

`x86_64-linux` is the tested platform. No compose/multi-file orchestration, no
rootless Podman, no Docker, no IPv6 port addresses, no arbitrary host paths,
devices, privileges or capabilities, no image pruning, no nod-delivered
credentials, no generated forms/UI or existing-repository intent overlays
(CFG-4/CFG-5; the off-by-default CFG-3 `device-container` template/intent
compiler covers greenfield hand-written `nod.deviceProfile`, while enrollment
`profile` remains an opaque reference) and no bit-for-bit reproducibility
claim. Registry mirrors/layout rewriting are not profile features; the fully
qualified image name is used as given. Container health, automatic local
rollback, readable setting-named errors and offline catch-up are phase 2b
(M2.4, ADR-098).

## Phase 2b — Container health, local rollback and readable errors (M2.4)

This section is normative for the M2.4 implementation (ADR-098). It adds no
second deployment path and no extra daemon: container health maps onto the
existing `nod.healthChecks` contract and the existing target pull worker.

### Container health mapping (`nod.deviceProfile.containers.<name>.health`)

`containers.<name>.health` is a submodule (only active when
`nod.deviceProfile.enable = true`; disabled hosts keep an unchanged toplevel):

| Option | Type / default | Contract |
|---|---|---|
| `enable` | bool, `true` | Enables the health mapping for this container. When false the other fields must stay default/unset and the container contributes only its `podman-<name>.service` required unit. |
| `http` | null or `{ path = "/", port = null, expectedStatus = 200 }`, `null` | Readiness HTTP check. `path` starts with `/` and is a safe path without whitespace/control characters; `port` is `1..65535` or null (defaults to the container's first published TCP host port); `expectedStatus` is `100..599` (default `200`). Maps to one `nod.healthChecks.httpProbes` entry with URL `http://<address>:<effective port><path>`, where `<address>` is `127.0.0.1` when the published address is `0.0.0.0` or loopback, otherwise the published IPv4 address. Requires `network = "bridge"` with a matching published TCP port (or `network = "host"`, where the port is required) and is refused for `network = "none"`. |
| `tcpPort` | null or `1..65535`, `null` | Readiness TCP check. Maps to `nod.healthChecks.tcpPorts`. Requires a published port or `network = "host"`; refused for `network = "none"`. |
| `startupSecs` | int `0..=3600`, `30` | Per-container startup settle allowance. `nod.healthChecks.settleSecs` is set with `mkDefault` to the maximum of all enabled containers' `health.startupSecs`. |
| `startTimeoutSecs` | int `1..=3600`, `300` | Finite `systemd.services.podman-<name>.serviceConfig.TimeoutStartSec` written at `mkOverride 90`, so a hanging image pull fails the unit instead of hanging the system switch. |

Every `podman-<name>.service` is added to
`nod.healthChecks.systemd.requiredUnits`. Failed units, stuck `activating`
units, auto-restart loops and restart-counter increases above the allowed
increase (`nod.healthChecks.systemd.maxRestarts`, default 0) are health
problems. Podman's own `--health-cmd`/`sdnotify=healthy` is not used: it depends
on tools inside the image and has no upstream start timeout.

The profile fills the internal option `nod.healthChecks.origins` (attrs of
problem label to setting name) with `podman-<name>.service` →
`nod.deviceProfile.containers.<name>`, `http <url>` →
`nod.deviceProfile.containers.<name>.health.http`, and `tcp port <port>` →
`nod.deviceProfile.containers.<name>.health.tcpPort`. Assertions name the
setting path and give a hint (for example "requires a published TCP port or
network = \"host\"").

### Health contract file and settle window

`nod.healthChecks` gains:

- `settleSecs` (unsigned int, default `0` = existing behaviour): when greater
  than zero, the target samples health every 2 seconds until the window elapses,
  fails early if a required unit is `failed` or a restart counter rises beyond
  the allowance, and otherwise judges the final sample (readiness must pass).
- `origins` (internal attrs of string, default `{}`): problem label → setting
  name for readable findings. It is emitted in `config.nod` and in the health
  contract file.

When `nod.daemon.enable` and `nod.node.gitops.pull.enabled` are true, the
module writes `/etc/nod/health.json` (mode 0644) with schema
`nod-health/v1`:

```json
{
  "schema": "nod-health/v1",
  "healthChecks": { "...": "same camelCase fields as options.nod.healthChecks" },
  "origins": { "podman-web.service": "nod.deviceProfile.containers.web" }
}
```

The target daemon loads this file from `<closure>/etc/nod/health.json` for
activation and from `/run/current-system/etc/nod/health.json` for health and
rollback status; a missing file means the existing default checks. Restart
counters for units the activation switch touched are compared with a sample
taken immediately after the switch, not with the pre-activation baseline.
Existing hosts with `gitops.pull` gain the file on their next system build;
other hosts are unchanged.

### Automatic device-local rollback

Add `gitops.pull.local_rollback` (`nod.node.gitops.pull.localRollback`, default
derived from `config.nod.deviceProfile.enable`; existing pull targets stay
false/unchanged). In customer-held mode (future) the same switch defaults true;
the customer-held spec's former `authority.local_rollback` field is superseded
by this setting (ADR-098).

- **Capture:** before activating, the pull worker persists the running closure
  in the private rollback state file.
- **Trigger:** only a post-activation `Degraded` verdict returned by an
  activation this execution performed with `switch` or `test`.
  `DegradedPreExisting`, `Unverified`, `PendingReboot`, health probe errors,
  pre-activation failures, activation command failures and `boot` actions never
  trigger local rollback. An already-active target closure is not re-activated.
- **Action:** activate the captured closure under the existing deployment lock
  (`switch`, or `test` for a `test` release) and judge it again with the same
  settle window. Volumes under the profile `stateDir` are not restored.
- **Outcome:** one rollback attempt per failed permit; a restored system that is
  again `Degraded` records `rollback_unhealthy` and stops. The failed target
  closure enters a bounded quarantine (16 entries); a later permit for the same
  closure fails `gitops.pull_closure_quarantined` without activation. A new
  closure is not blocked. A first boot with no captured closure records
  `skipped` with reason `no_previous_closure`. A coordinator `Rollback` permit
  whose expected closure is already running is a successful no-op.
- **State:** `<state-dir>/private/pull-local-rollback.json`, schema 1, mode
  0600, atomic temp+fsync+rename+fsync-directory writes. Fields: `schemaVersion`,
  optional `inFlight` record with durable `stage` (`activating`, `observing`,
  `rolling_back`, `done`), `outcomes` (bounded 64) and `quarantine` (bounded 16).
  `pull-permits.json` stays schema v2.
- **Operation, event, audit, metrics:** local rollback activates with operation
  id `gitops-permit:<id>:local-rollback` under the permit actor chain and plan
  hash. Event `PullLocalRollback { permit_id, target, outcome, reason_code }`;
  audit operation `rollback`; metrics `nod_pull_local_rollbacks_total{outcome}`
  and `nod_pull_health_verdicts_total{verdict}` without host or closure labels.
  No container logs are included in events, audit or state.

`PullPermitExecutionRecord` gains optional `findings` (bounded
`HealthFinding { problem, setting?, summary }`) and `local_rollback`
(`LocalRollbackOutcome { permit_id, status, previous_closure, reason_code,
detail, finished_at }`). `PullPermitStatus` gains a `local_rollback` summary
(enabled, in-flight, outcomes, quarantine) and `nod sync pull-status`/daemon
status display it. A `Degraded` activation is recorded as status `failed` at
stage `health` with the raw verdict in `health` and the structured local
rollback outcome. Existing v2 permit state and `gitops-permit-v2` wiring are
unchanged.

### Offline catch-up proof

An `availability = "intermittent"` device that is unreachable during a rollout
stays pending and does not block the verified marker (ADR-090). On reconnect the
existing catch-up path issues a permit for the current head closure, never
intermediate revisions; replays are idempotent through permit sequence and the
already-active check. No new offline transport or permit format is added.

### Readable evaluation errors

`nod_domain::nix_diagnostics::classify(raw)` is pure. It extracts a normalized
setting path (`nod...`, stripping an `options.` prefix) from `Failed assertions:`
lines, messages starting `nod.`/`options.nod.`, and upstream missing-option and
wrongly-typed-option errors, and returns a readable message plus the raw input.
`ErrorBody` gains `setting: Option<String>` and `raw_detail: Option<String>`
(the last 16 KiB of Nix output). Human CLI output shows the readable message and
setting (and points to `--json` for raw detail); JSON/MCP envelopes carry the
raw detail. Health findings map problems through `origins` so a finding reads
for example `` `podman-web.service` from setting
`nod.deviceProfile.containers.web` keeps restarting ``.

### M2.4 proof and limits

- `module-eval`: health options render `requiredUnits`, `httpProbes`,
  `tcpPorts`, `settleSecs`, `origins`, `TimeoutStartSec`, health contract file
  JSON, disabled-profile toplevel equality, and one negative fixture per new
  assertion.
- Rust tests: settle window and early failure, post-switch restart counter
  sampling, every rollback trigger/non-trigger, `no_previous_closure`,
  `rollback_unhealthy`, quarantine, rollback no-op, crash resume for each
  in-flight stage, v2 permit state compatibility, diagnostics classifier and
  no secrets in events/audit.
- `tests/nixos/vm-device-health-rollback.nix` (flake check
  `vm-device-health-rollback`): two VMs (coordinator relay/registry/daemon plus
  a firewall-on, ~1.5 GiB, intermittent device) prove healthy v1b, crash-loop
  and HTTP-500 images roll back automatically with findings naming settings and
  volume data kept, quarantine refusal of the failed closure, and offline
  catch-up to the head closure (v5 only, no non-loopback listener).
- Limits: no Podman native health checks or container logs; rollback does not
  restore application data (schema migrations the old image cannot read remain
  an application limit); boot/kernel-level failures and boot counting are
  M3+/DEC-4; physical hardware is M3.2; the broken-build nod-binary replacement
  case is covered by crash-resume unit tests, not the VM.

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

## Phase 4 — Base/runtime updates (DEC-4, ADR-099)

This section is normative for the DEC-4 implementation (ADR-099). A device has
exactly one update unit: the customer-signed NixOS system closure, covering
`nod.daemon.package`, nixpkgs, kernel, initrd, systemd and systemd-boot. Every
change uses the existing GitOps pull permit, authorized release, local deployer
activation, ADR-098 health verdict and local rollback. There is no separate
nod self-updater, no A/B partitions, no reflash-only update and no channel
server in core; a nod-only update is a release whose closure differs only in
the nod package.

### Compatibility promise

Before pilots and field devices the following contract is binding:

1. Devices are supported with a coordinator and signer at release N and N-1;
   the coordinator is upgraded first. Protocol changes stay additive through
   feature negotiation, and `NODE_PROTOCOL_VERSION` changes only on a major
   release with an overlap release that speaks both versions.
2. **Rollback-safe state:** release N never writes state that N-1 cannot read.
   Existing `private/*.json` documents reject unknown fields and schema
   versions, so within N → N-1 existing state files gain no new fields, enum
   values or schema versions; new data goes into new files older releases
   ignore. A schema bump takes two releases (N reads v1 and v2 and writes v1;
   N+1 writes v2). Downgrading beyond N-1 is unsupported and refuses to start
   on unreadable state. `tests/state_compat.rs` and committed 7.2.1 fixtures
   check the current schema set against the previous release.
3. NixOS option renames use `mkRenamedOptionModule` for at least one minor
   release.
4. Supported nixpkgs: the pinned tree plus every nixpkgs with
   `boot.loader.systemd-boot.bootCounting` and `preferred` support
   (systemd-boot ≥ 260; NixOS 26.11+). `nod.bootAssessment` asserts this.
5. Layout v1 devices update in place for life. A release whose closure changes
   the disk layout, signatures, or filesystem labels is refused before
   activation with `gitops.pull_layout_incompatible`; the target closure's
   `/etc/nod/device-layout.json` (`layoutVersion`, `espLabel`, `rootLabel`) is
   compared with the mounted labels. A future layout v2 is installed only on
   new devices; a v1 device moves to v2 by reflash.

### Boot-level recovery (`nod.bootAssessment`)

`modules/nixos/boot-assessment.nix` is imported by `modules/nixos/default.nix`.
Its options and defaults:

| Option | Type / default | Contract |
|---|---|---|
| `enable` | bool, `config.nod.deviceImage.enable` | Enabled by default on device images; opt-in for other hosts. |
| `tries` | int 1..10, `3` | Sets `boot.loader.systemd-boot.bootCounting = { enable = true; tries; }`. |
| `requiredUnits` | list of strings, `optional nod.daemon.enable "nod-daemon.service"` | Units that must stay active. |
| `settleSecs` | int 1..600, `30` | Time each unit stays active with unchanged `NRestarts`. |
| `timeoutSecs` | int 30..3600, `300` | Upper bound on the whole check. |
| `panicRebootSecs` | int 1..300, `10` | Adds `panic=<n>` and `boot.panic_on_fail` to kernel parameters. |
| `rebootOnFailure` | bool, `true` | Reboot when the check fails and tries remain. |
| `watchdog.runtimeSecs` | null or int, `null` | `systemd.settings.Manager.RuntimeWatchdogSec`. |
| `rebootAfterBootChange` | bool, `false` | Opt-in automatic reboot after a healthy boot-relevant switch. |

Assertions (when enabled) require `boot.loader.systemd-boot.enable = true`,
`boot.loader.grub.enable = false` and that the selected nixpkgs defines
`boot.loader.systemd-boot.bootCounting`; the missing-option message is exactly
`nod.bootAssessment requires nixpkgs with systemd-boot bootCounting`. Disabled
hosts have a toplevel drv path equal to a configuration with the module
disabled via `disabledModules`.

For pull-enabled daemon hosts the module writes
`/etc/nod/boot-assessment.json` (mode 0644), schema
`nod-boot-assessment/v1`:

```json
{
  "schema": "nod-boot-assessment/v1",
  "enabled": true,
  "tries": 3,
  "requiredUnits": ["nod-daemon.service"],
  "settleSecs": 30,
  "rebootAfterBootChange": false
}
```

The daemon reads the contract from the closure like `/etc/nod/health.json`; no
`NodeConfig` field is added and the coordinator-first rule is untouched.
`nod.deviceImage` additionally writes `/etc/nod/device-layout.json`:
`{ "layoutVersion": 1, "espLabel": "<label>", "rootLabel": "<label>" }`.

Two systemd units implement boot assessment:

- `nod-boot-check.service` is a oneshot (`RemainAfterExit=yes`), required by and
  ordered before `boot-complete.target`, after the required units and
  `multi-user.target`. It waits until every required unit is `active` with an
  unchanged `NRestarts` value for `settleSecs`, bounded by `timeoutSecs`. It
  reads `LoaderBootCountPath-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f`. On success
  it exits 0 and upstream `systemd-bless-boot.service` removes the boot counter
  from the entry. On failure with tries left it logs
  `nod-boot: result=failed reason=<unit> tries_left=<n>` to console and journal,
  then `systemctl reboot` when `rebootOnFailure` is true. On failure with no
  counter left or an already blessed entry it logs `result=exhausted` and exits
  1 without rebooting. Unit failure while the entry still has tries triggers
  fallback on the next boot.
- `nod-boot-recover.service` is `OnFailure=` of `nod-daemon` and reboots when
  the profile default entry still has a counter with tries left, or when its
  counter is exhausted and another non-bad loader entry exists so systemd-boot
  can fall back. A blessed entry or an exhausted entry without a fallback does
  not reboot. It covers a live switch to a broken nod binary.

"Boot good" means kernel, initrd, root and stage-2 come up and the required
units (by default `nod-daemon.service`) stay up without restarting. Network,
coordinator reachability and application health are excluded (offline devices
must boot; application failures stay ADR-098). Failure paths: kernel panic
→ `panic=<n>`; initrd failure → `boot.panic_on_fail`; stage-2/nod failure →
check fails and reboots while tries remain; hangs without panic → optional
hardware watchdog (M3.2). Recovery ladder: automatic boot fallback →
systemd-boot menu → reflash.

### Bootspec, reconciler and status

Kernel, initrd and kernel-parameter changes activated by `switch` take effect
only at the next boot. nod compares the bootspec (`boot.json`) kernel, initrd
and kernel parameters of `/run/booted-system` with
`/nix/var/nix/profiles/system` and reports `boot_change_pending`; the existing
`PendingReboot` verdict and `/run/reboot-required` marker are unchanged.
`rebootAfterBootChange = true` records `awaiting_reboot` after a healthy switch
with a boot-relevant change, reboots through the deployer `reboot` port, then
records `boot_verified` (or takes the fallback path) after boot and observes
health again so a `Degraded` result follows the normal ADR-098 rollback path.

Pure domain (`nod_domain::boot_assessment`) parses loader entry names
`nixos-<hash>(+L(-D)?)?.conf`, compares bootspecs, and classifies
`Consistent`, `PendingBless`, `Fallback { target, booted }` or `Unknown`.
`BootLoaderPort` in infrastructure reads `/run/booted-system`,
`/nix/var/nix/profiles/system`, `/boot/loader/entries` (entries matched to
their `init=` option) and the `LoaderBootCountPath` EFI variable.
`BootAssessmentState` schema v1 is stored in the new private file
`<state>/private/boot-assessment.json` (strict `deny_unknown_fields`, at most
32 outcomes, optional `awaiting_reboot`), written with fsync, atomic rename and
a `.bak` sibling.

On daemon start, when the closure contract is enabled, the application
reconciler runs under the deployment lock. When classification is `Fallback`
(`target` is the profile closure that failed to boot, `booted` is the running
older closure) it:

1. adds `target` to the existing `LocalRollbackState.quarantine` (no new fields,
   so release N-1 still reads `pull-local-rollback.json`);
2. records a `boot_fallback` outcome in `private/boot-assessment.json`;
3. emits a `boot_fallback` event, a `rollback` audit entry with reason
   `boot_fallback`, and increments metric `nod_boot_fallback_total`;
4. runs `exec.activate` with `action = "boot"` on `booted`, moving the profile
   back and writing a new loader entry.

Pull status (`PullPermitStatus`) gains the additive field
`boot_assessment { state, boot_change_pending, last_outcome }`. Errors
`gitops.boot_assessment_state_invalid` and `gitops.pull_layout_incompatible`
are typed; `boot_fallback` and `boot_verified` are outcomes, not errors. No
new catalog operation and no catalog count change are added.

### Image lifecycle and residual risks

The image is a day-0 installer only. After installation the device updates in
place and catches up to the current head through the existing pull path
(ADR-090). Rebuild images when the base moves; reflashing is last-resort
recovery and wipes state and identity (new enrollment token needed). Installer
behaviour is unchanged. Residual risks: a broken systemd-boot binary update is
not covered by boot assessment; power loss during an ESP vfat write; if all
generations are bad the device cannot self-recover.

Owners: core nod owns module options/check units, daemon reconciliation/state,
status/events/audit, layout pre-check, state-compat fixtures, VM proof,
ADR/spec/docs and the per-release CHANGELOG compatibility section.
Operators/nixfiles own pinning, cadence, canary groups, hardware watchdog and
signing. The separate service repository owns UI for fallback and pending
reboots; channels are Git branches/tags, not a core server.

### Phase 4 proof and limits

- `module-eval`: disabled toplevel equality, enabled boot counting/tries/kernel
  parameters/unit wiring/contract JSON, and one negative fixture per assertion.
- Pure flake check `boot-check-script`: fake `systemctl`/efivar inputs prove
  tries left → reboot, tries used → no reboot, blessed → no reboot, a
  restarting unit → failure, and recover exhausted-with-fallback → reboot /
  exhausted-without-fallback → no reboot.
- Rust tests: entry parser, bootspec compare, classification matrix, state v1
  round trip/strictness/limits, reconciler crash resume, layout refusal and
  boot-change reporting; `tests/state_compat.rs` with committed 7.2.1
  fixtures for every `private/*.json`.
- `tests/nixos/vm-base-update.nix` (flake check `vm-base-update`): two VMs
  (coordinator from the `vm-device-health-rollback` harness; device with
  `useBootLoader`, `useEFIBoot`, `canTouchEfiVariables = false`, tries=2,
  `panicRebootSecs=5`) prove P1 first boot/bless, P2 v2 release with changed
  kernel parameters/base/nod package and `boot_change_pending` then manual
  reboot, P3 early failure/panic fallback with quarantine/event/status/profile
  moved back, P4 broken nod binary live switch recovery, and P5 opt-in
  automatic reboot.
- Limits: real firmware/fallback quirks, hardware watchdog, real kernel bugs
  (only injected panic), hangs without watchdog, power loss during ESP write
  and broken systemd-boot updates are not proven (M3.2/documented); real N-1
  binary skew is covered by state fixtures, not by booting an old nod binary.

## Delivery phases and proof strategy

1. **Format fix (done in M1.1, unreleased):** honour `--format` or return a
   typed error; unit tests.
2. **Profile (phase 2a M2.3 done; phase 2b M2.4 done):** phase 2a
   implements the typed container profile module (`nod.deviceProfile`, ADR-097)
   with digest pinning, opt-in archive mode, runtime credentials and
   `vm-device-profile` (module-eval fixtures plus two-node offline VM proof).
   Phase 2b (ADR-098) adds the container health mapping, local rollback state
   and findings, readable diagnostics, and the two-VM
   `vm-device-health-rollback` proof with healthy, crash-loop, HTTP-500 and
   offline catch-up phases.
3. **Self-installing image (M2.1, phase 3a done; M2.2, phase 3b seed done):**
   phase 3a provides the layout-v1 module/installer, pure plan check, module
   evaluation checks and `tests/nixos/vm-image-install.nix` (raw/qcow2 medium,
   blank target, installed-same, non-empty refusal, ambiguous target, image
   scan). Phase 3b implements installer seed validation/copy (seeded P1
   medium in `vm-image-install`, pure seed checks in `device-image-plan`) and
   the remote enrollment flow in `vm-enrollment`; phase 2a adds the profile
   module and `vm-device-profile` in M2.3; the CFG-3 greenfield
   `device-container` template and intent compiler land off by default (loader
   v1, `config_propose`, `config_check --full`, `vm-config-intents`), while
   the full UI/generated-forms demo follows in M3/CFG-5.
4. **Base/runtime updates (DEC-4, phase 4 done):** ADR-099 implements the
   single-closure update unit, boot counting/assessment/fallback, bootspec
   change reporting, opt-in reboot after boot change, layout pre-check and
   compatibility promise with `vm-base-update` and state fixtures; see
   Phase 4 above.
5. **Hardware:** the full demo on the reference device; no reference hardware
   is selected by phase 2a (it is validated in QEMU on `x86_64-linux`).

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

## Risks and resolved/remaining product decisions

Phase 2a (M2.3, ADR-097) resolves the runtime, image-delivery and credential
questions:

- **Podman or Docker:** Podman, rootful, through upstream
  `virtualisation.oci-containers`. No Docker backend and no rootless mode in
  this slice.
- **Closure vs pulled images:** pulled on the device by digest by default
  (`name@sha256:<digest>`, `pull = "missing"`); an explicitly in-store
  archive is the opt-in offline/closure route (`imageFile`, `pull = "never"`).
  Images do not silently enter the host closure.
- **Registry credentials:** runtime path strings only; never Nix paths, store
  paths or evaluated values. The profile works with any secret backend that
  materializes the file; no nod-delivered secret store.
- **Namespaces/mirrors:** the fully qualified `<registry>/<repository>` is used
  as given; no implicit namespace prefix or registry-mirror rewriting is
  performed by the profile.
- **Reference hardware:** still open for the physical demo (M3.2); M2.3 is
  proven on `x86_64-linux` in QEMU only.

Remaining risks: image pull latency/size and closure growth are measured in
M3.2; container health, device-local rollback and readable errors are specified
and implemented in phase 2b (M2.4, ADR-098) with the limits listed there; opened
ports remain explicit operator choices because the profile never edits the
firewall.
