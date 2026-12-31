# ADR-098: Device-Local Container Health, Rollback and Readable Errors

- **Status:** Accepted — implemented in M2.4
- **Date:** 2026-12-31
- **Deciders:** maintainers
- **Refines:** ADR-029 (post-activation health verdicts), ADR-090
  (availability-aware verification and late catch-up), ADR-091 (customer-held
  deployment authorization, local rollback)
- **Related:** ADR-079 (signed pull permits), ADR-085/087 (durable activation),
  ADR-097 (device profile module), [device images and profiles
  specification](../spec/device-images-and-profiles.spec.md),
  [customer-held deployment authority
  specification](../spec/customer-held-deployment-authority.spec.md),
  [health-verdicts.spec.md](../spec/health-verdicts.spec.md),
  [implementation roadmap](../architecture/implementation-roadmap.md)

## Context

M2.3 (ADR-097) turns a digest-pinned container image and a few settings into a
NixOS system running `podman-<name>.service` units through upstream
`virtualisation.oci-containers`. It detects nothing about whether the container
is healthy, and pull permits only report a failed health verdict; the device
does not roll back by itself. The first product demo requires that a bad release
is undone on the device without operator action, including while the device is
offline, and that the reason names a setting instead of raw Nix output.

M2.2/M2.4 also need a device-local health contract: the target daemon only knows
`options.nod` from host discovery, which is not available on a runtime-only
device that has no flake. Nix evaluation errors are currently returned as one
opaque `evaluation` string, so a person without Nix knowledge cannot see which
setting failed.

Constraints kept from earlier decisions:

- ADR-097: the profile module is pure NixOS and does not require nod tools;
  container units are upstream `podman-<name>.service`; no image pruning, no
  Docker/rootless, no firewall changes.
- ADR-091: local rollback is a target-local decision on a `Degraded` verdict;
  it needs no new signature, permit or coordinator contact. Customer-held mode
  is not implemented yet.
- ADR-090: intermittent devices may be absent during a rollout; they converge to
  the current head when they return.
- `gitops.pull` targets and their existing permit wire format, state schema
  (`pull-permits.json` v2) and behaviour stay compatible.

## Decision

### 1. Container health is a NixOS-level mapping, no extra daemon

The device profile owns container health mapping:

- **Liveness:** every `podman-<name>.service` is added to
  `nod.healthChecks.systemd.requiredUnits`. Failed units, units stuck
  `activating`, units in `auto-restart` and restart-counter increases above the
  allowance (`maxRestarts`, default 0) are health problems.
- **Readiness:** `containers.<name>.health.http = { path = "/", port = <first
  published TCP host port>, expectedStatus = 200 }` maps to one
  `nod.healthChecks.httpProbes` entry with URL
  `http://<address>:<port><path>`. `<address>` is `127.0.0.1` when the published
  address is `0.0.0.0` or loopback, otherwise the published address.
  `containers.<name>.health.tcpPort = <port>` adds that port to
  `nod.healthChecks.tcpPorts`. Assertions naming the setting require a published
  port or `network = "host"` for HTTP/TCP checks and refuse them with
  `network = "none"`.
- **Start hang protection:** each container has finite
  `health.startTimeoutSecs` (default 300), written as `TimeoutStartSecs` at
  `mkOverride 90`. A hanging image pull therefore fails the unit instead of
  hanging the system switch forever.
- **Not used:** Podman `sdnotify=healthy` / `--health-cmd`. They depend on tools
  inside the image, have no upstream start timeout and can hang the switch.
- **Settle window:** `nod.healthChecks.settleSecs` (default 0, today's
  behaviour) delays the final verdict. The profile sets it with `mkDefault` to
  the maximum of its containers' `health.startupSecs` (default 30). During the
  window the daemon samples every 2 seconds, fails early if a required unit is
  `failed` or an observed restart counter rises beyond the allowance, and
  otherwise judges the final sample (readiness must pass).
- **Restart counter baseline:** restart counters for units the switch touched
  are compared with a sample taken immediately after the switch, not with the
  pre-activation baseline. This works whether or not systemd resets the counter
  on a manual restart.
- **Slow pulls:** a slow image pull runs inside the activation switch; it does
  not trigger the settle window or rollback. An unreachable registry makes the
  unit fail, which is a `Degraded` verdict and correctly rolls back to the image
  already on the device. Images are not pruned (ADR-097).

When a daemon runs on a pull-enabled device, the module writes
`/etc/nod/health.json` (`schema: "nod-health/v1"`) containing the
`options.nod.healthChecks` values and the problem-origin map. A target daemon
without that file uses the existing defaults. Hosts that already pull permits
get a new system build once to gain this file; other hosts are unchanged.

### 2. Device-local rollback is generic and runs on the target

Add `gitops.pull.local_rollback` (`nod.node.gitops.pull.localRollback`, Rust
`GitopsPullConfig.local_rollback`). Its Nix module default is derived from
`config.nod.deviceProfile.enable` (true for profiles, unchanged false for
existing pull targets; an explicit value wins). Customer-held mode (when
implemented) uses the same switch with default true; ADR-098 amends the
not-yet-implemented `authority.local_rollback` field in the customer-held spec
so one setting owns this fact.

- **Capture:** before activating, the worker records the running closure in a
  durable in-flight record.
- **Trigger:** only a `Degraded` health verdict returned by an activation this
  execution actually performed with `switch` or `test`. `DegradedPreExisting`,
  `Unverified`, `PendingReboot`, probe errors, pre-activation failures,
  activation command failures and `boot` actions never trigger rollback. An
  already-running target closure is not activated again.
- **Action:** activate the captured closure under the existing deployment lock
  (`switch`, or `test` for a `test` release) and judge it again with the same
  settle window. This restores the previous system and container image version.
  Volumes under the profile `stateDir` are untouched; rollback does not restore
  application data.
- **No loops:** one rollback attempt per failed permit. If the restored system
  is also `Degraded`, record outcome `rollback_unhealthy` and stop. A closure
  that failed activation health enters a bounded quarantine (16 entries); a
  later permit for the same closure fails `gitops.pull_closure_quarantined`
  without activating. A fixed release is a new closure and is never blocked. A
  first boot with no previous closure records `skipped` with reason
  `no_previous_closure`.
- **Explicit rollback permit no-op:** a coordinator `Rollback` permit whose
  target closure is already running completes without activating again,
  preventing a double rollback after a local rollback.
- **Durable state:** rollback state lives in its own file
  `<state>/private/pull-local-rollback.json` (schema 1, mode 0600, atomic
  temp+fsync+rename+fsync directory). Its in-flight record progresses through
  durable stages `activating → observing → rolling_back → done`, so a nod binary
  replaced by a broken build (or a crash) resumes instead of losing the
  previous closure. `pull-permits.json` remains schema v2: an older nod binary
  restored by rollback must still be able to read its state.
- **Policy and evidence:** rollback runs as operation
  `gitops-permit:<id>:local-rollback` under the permit actor chain and plan
  hash. It emits event `PullLocalRollback`, audit operation `rollback`, and
  metrics `nod_pull_local_rollbacks_total{outcome}` and
  `nod_pull_health_verdicts_total{verdict}` without host or closure labels. No
  container logs enter events or audit (secret risk).

### 3. Offline catch-up reuses ADR-090

No new offline transport is built. A device with `availability = "intermittent"`
that is unreachable during a rollout is pending and does not block the verified
marker. On reconnect the existing ADR-090 catch-up path issues a permit for the
current head closure; intermediate revisions are never activated. Replays are
idempotent via permit sequence and the already-running closure check. The M2.4
VM check proves this path end to end.

### 4. Readable evaluation errors keep raw Nix detail

- Pure domain classifier `nod_domain::nix_diagnostics::classify` extracts a
  setting path from `Failed assertions:` lines and from messages starting
  `nod.`/`options.nod.`, and from upstream missing-option and wrongly-typed
  option errors. `options.` is normalized to the `nod.` spelling.
- `ErrorBody` gains `setting: Option<String>` and `raw_detail: Option<String>`
  carrying the last 16 KiB of Nix output. `message` is the readable text; CLI
  text output prints the message and, when present, the setting, and points to
  `--json` for the raw detail. The raw detail is not printed to the human
  terminal by default.
- The profile fills internal `nod.healthChecks.origins` (problem label → setting
  name) with the container unit, HTTP probe and TCP port labels it generated.
  A health finding is `HealthFinding { problem, setting, summary }`; for example
  `` `podman-web.service` from setting `nod.deviceProfile.containers.web` keeps
  restarting ``. The raw `HealthVerdict` remains in the `health` field of permit
  results and pull status; findings are shown by `nod sync pull-status` and the
  daemon status snapshot.

## Consequences

- A device running a digest-pinned container from a profile detects failed,
  stuck or crash-looping units and failing HTTP/TCP readiness, waits for its
  configured startup window, and rolls back to the previous closure without an
  operator, coordinator or network.
- Existing pull targets are unchanged by default; existing `pull-permits.json`
  v2 and `gitops-permit-v2` remain byte-compatible.
- The device can report readable setting names for both evaluation errors and
  health findings while retaining full raw detail for `--json` clients.
- A broken release can be re-delivered once and is refused by quarantine; the
  fix must build a new closure (normal Nix content addressing).
- Limits:
  - Health is mapped to systemd units and HTTP/TCP probes; there is no Podman
    native health check and no container log capture.
  - Rollback restores the system and image version, not application data; an
    application schema migration the old image cannot read is an application
    limit.
  - The Nix-only health contract is written only on daemons that enable
    `gitops.pull`; hosts without it keep today's defaults.
  - Boot/kernel-level failures and boot counting remain M3+/DEC-4; physical
    hardware is M3.2.
  - Customer-held authorization, local key signing and remote rollback refusal
    remain future work under ADR-091/the customer-held spec; the rollback
    setting and mechanism are shared.
