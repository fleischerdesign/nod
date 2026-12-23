# ADR-050: Fleet Ownership and Deployment Locks

> **Historical note (I8):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context.

- **Status:** Accepted
- **Date:** 2026-12-21
- **Deciders:** maintainers
- **Refines:** ADR-028 (GitOps reconciler semantics), ADR-029 (health verdicts), ADR-042 (configuration surface)
- **Related:** ADR-047 (machine interface contract), ADR-048 (daemon runtime and control protocol), ADR-049 (MCP adapter), ADR-051 (governance policy), ADR-052 (enforceable daemon ownership), ADR-053 (observability), ADR-054 (rollout gates), ADR-057 (VM verification), [daemon-control.spec.md](../spec/daemon-control.spec.md)

## Context

Two writers can reach the same host: an operator running `nod switch` (or an
agent deploying through `deploy_apply`) and a `nod daemon` sweeping on its
schedule. Activation and rollback are not serialized on the target today, and
health verification can run while a deployment is in progress, producing a
verdict about a half-applied system. A false `Degraded` triggers a rollback of
an unrelated activation; a false `Healthy` hides a real failure.

Separately, multiple daemons can be configured for the same repository,
branch and scope. The single-writer rule is an operator invariant, but nothing
exposes the identity of a running daemon or warns when scopes overlap. The
NixOS module in `modules/nixos/default.nix` describes the host profile
(`options.nod`) but has no `nod.daemon` surface, and the host `NodConfig` has
no daemon endpoint metadata for `nod daemon status --all`.

## Decision

### 1. Target-side deployment lock

Every host has one deployment lock at `/run/nod/deploy.lock`; the directory is
created when missing.

- The local deployer and the SSH deployer acquire an exclusive, non-blocking
  `flock` around activation and rollback. The lock is held for the duration of
  the activation or rollback, not for the whole fleet rollout.
- Contention maps to `NodError::Busy { detail }`: kind `busy`, code
  `host.busy`, retryable true, exit code 4 (ADR-047).
- The SSH wrapper uses `flock -n -E 75` (or equivalent) around the remote
  activation and rollback and maps the lock exit status to `NodError::Busy`.
- Health verification acquires the same lock non-blocking. When it is busy the
  checker returns `HealthVerdict::Unverified("deployment in progress")` rather
  than a false `Healthy` or `Degraded` verdict. Unverified never rolls back
  (ADR-029).
- `nod switch`, an agent `deploy_apply`, and a daemon sweep therefore
  serialize per host through this one lock. A second deployer fails fast with
  `host.busy` instead of interleaving activations.

The local state-dir PID lock of ADR-028 is unchanged; it serializes reconciler
processes per repository, while `/run/nod/deploy.lock` serializes deployments
per host.

### 2. Single-writer scope ownership

One daemon instance is the single writer for one `(repo, branch, scope)` tuple.
ADR-052 later made the declaration enforceable at startup: a daemon refuses to
start when its runtime scope differs from its own declared scope or
conservatively overlaps another enabled declared daemon. The live warning
below remains for daemons that are already running or whose configuration
changed underneath them. To make violations visible:

- `RuntimeSnapshot` exposes `repo`, `branch` and `scope` (`ScopeSummary {
  targets, all, tag, role }`) for every running daemon (ADR-048).
- `daemon_fleet_status` queries all inventory hosts whose host `NodConfig` has
  `daemon.enable == true` concurrently and computes overlap warnings: when two
  daemons share the same repo and branch and their scopes overlap, a warning
  naming the hosts is returned in `warnings: Vec<String>`.
- Per-host query failures remain in the result data; the command exits 0 if
  the query ran (ADR-047).

### 3. NixOS module `options.nod.daemon`

`modules/nixos/default.nix` gains `options.nod.daemon` (camelCase JSON, the
same convention as the rest of `options.nod`):

| Option | Type | Default | Role |
|---|---|---|---|
| `enable` | bool | `false` | Enable the daemon on this host and include it in daemon inventory queries |
| `socket` | str | `/run/nod/daemon.sock` | Socket the daemon binds; also the endpoint clients use |
| `package` | nullOr package | `null` (asserted when enabled) | `nod` package providing the binary |
| `flakePath` | nullOr str | `null` (asserted when enabled) | Flake root; also `WorkingDirectory` when non-null |
| `configFile` | nullOr str | `null` | Passed as `--config` |
| `policyFile` | nullOr str | `null` | Passed as `--policy` (ADR-051) |
| `eventNotify` | nullOr str | `null` | Passed as `--event-notify` (ADR-053) |
| `stateDir` | str | `/var/lib/nod` | Passed as `--state-dir` |
| `remote` | str | `"origin"` | Passed as `--remote` |
| `branch` | str | `"main"` | Passed as `--branch` |
| `interval` | int | sync CLI default (ADR-028) | Passed as `--interval` |
| `gateInterval` | int | sync CLI default (ADR-028) | Passed as `--gate-interval` |
| `targets` | listOf str | `[]` | Repeated `--target` |
| `all` | bool | `false` | Passed as `--all` |
| `tag` | nullOr str | `null` | Passed as `--tag` |
| `role` | nullOr str | `null` | Passed as `--role` |
| `strategy` | str | sync CLI default (ADR-028) | Passed as `--strategy` |
| `batchSize` | int | sync CLI default (ADR-028) | Passed as `--batch-size` |
| `concurrency` | int | sync CLI default (ADR-028) | Passed as `--concurrency` |
| `failFast` | bool | `false` | Passed as `--fail-fast` |
| `autoRollback` | bool | `true` | `--no-auto-rollback` when false |
| `canaryHoldSecs` | int | `0` | Passed as `--canary-hold-secs` (ADR-054) |
| `requireCanaryHealthy` | bool | `false` | Passed as `--require-canary-healthy` (ADR-054) |
| `allowDowngrade` | bool | `false` | Passed as `--allow-downgrade` |
| `requireSignature` | bool | `false` | Passed as `--require-signature` |
| `lastHosts` | listOf str | `[]` | Repeated `--last-host` |
| `reconcileProviders` | bool | `false` | Passed as `--reconcile-providers` |
| `environmentFiles` | list of paths/strings | `[]` | systemd `EnvironmentFile=` entries |
| `user` | str | `"root"` | systemd service user |
| `group` | str | `"root"` | systemd service group |
| `timeoutStopSec` | int | `900` | systemd `TimeoutStopSec` |
| `extraArgs` | listOf str | `[]` | Appended to `ExecStart` |

When `enable` is true the module renders `systemd.services.nod-daemon`:

- `ExecStart` runs the `nod` binary from `package` with `daemon` and flags
  rendered from the options, including `--socket <socket>`, `--flake
  <flakePath>`, the sync/selection flags above, and `extraArgs`.
- `WorkingDirectory = flakePath` when `flakePath` is non-null.
- `RuntimeDirectory = "nod"` with `RuntimeDirectoryMode = "0750"`.
- `StateDirectory` is set from the `/var/lib/`-relative path when `stateDir`
  is under `/var/lib/` (the default `stateDir = "/var/lib/nod"` yields
  `StateDirectory = "nod"`), and omitted otherwise.
- `Restart = "on-failure"`.
- `KillSignal = "SIGTERM"`.
- `EnvironmentFile=` entries from `environmentFiles` (paths or strings).
- `User` and `Group` from `user` and `group`.
- `path` includes bash, coreutils, gawk, git, nix and openssh (added in ADR-057
  so the service can run git, Nix, SSH and shell hooks without an ambient
  PATH).

`package` and `flakePath` are required when the daemon is enabled. The module
asserts those two options only; no other daemon option is asserted. Target
scope and selection options are passed through to `nod daemon`; the daemon
runtime validates options at startup and requires an explicit scope when
resolving its target selection (a missing scope is a configuration error, not
an implicit fleet-wide deploy).

### 4. NodConfig daemon endpoint discovery and multi-instance sockets

The host `NodConfig` type in `src/domain/config.rs` (emitted as `nod_config`)
deserializes an optional `daemon: DaemonEndpointConfig` with serde camelCase
and defaults (`enable = false`, `socket = "/run/nod/daemon.sock"`, `targets =
[]`, `all = false`, `tag = null`, `role = null`; ADR-052 added the scope
fields). `RuntimeConfig` in `src/domain/runtime_config.rs` is the operational
process configuration and does not carry the daemon endpoint.

- `nod daemon status --all` uses inventory hosts with `daemon.enable == true`
  and queries each host's configured `daemon.socket` through the local socket
  or SSH bridge (ADR-048).
- `DaemonTarget { host: Option<String>, socket: Option<String> }` selects a
  host and an explicit socket; omitting both targets the local default socket.
  On daemon control subcommands `--socket` is optional: a named host falls back
  to its configured `daemon.socket`; local targets default to
  `/run/nod/daemon.sock`.
- Multiple daemon instances on one host are addressed by distinct `--socket`
  paths (for example one per repository/scope). Each unit renders its own
  `--socket` and each inventory host entry names the matching `daemon.socket`.
- The socket path is part of the daemon's identity in `DaemonEndpointStatus {
  host, socket, result }`; a host with multiple sockets appears once per
  configured endpoint.

## Consequences

- Concurrent manual and daemon deployments on one host fail fast with a typed
  retryable `host.busy` instead of corrupting each other's activation.
- Health verification during a deployment reports `Unverified` rather than a
  false verdict; rollback decisions never act on a busy lock.
- Overlapping daemon scopes become visible in fleet status; ADR-052 adds the
  startup preflight that refuses a mismatched or conservatively overlapping
  scope before the daemon runs.
- A NixOS fleet can declare the reconciler unit from the core module instead
  of carrying a copy in every consuming repository.
- `nod daemon status --all` discovers endpoints from the host `NodConfig`, so
  the inventory and the module stay in sync through one option.
- Existing hosts without `daemon` configuration keep `enable = false` and are
  not queried.

## Rejected alternatives

- **A blocking lock with queueing** — a queued deployment behind a long
  rollout is indistinguishable from a hang; non-blocking with a typed retry
  keeps the caller in control.
- **A global cross-host coordination service** — violates the agentless model
  and introduces a new trust boundary; per-host locking and warnings are
  enough.
- **Serializing health verification through a separate lock** — a separate
  lock lets health run during activation; the same lock is what makes the
  verdict meaningful.
- **Enforcing single-writer ownership in the daemon** — requires a global
  registry; the invariant plus observable overlap warnings fits the existing
  operational model. *(Superseded by ADR-052: startup preflight enforces
  declaration equality and conservative overlap using the fleet declaration,
  without a global registry.)*
- **A second `.nod.toml [daemon]` configuration tier** — the systemd unit
  rendered from the module is the persistent configuration (ADR-028 §9);
  endpoint metadata in `nod_config` only tells clients where to connect.
- **One fixed socket for all instances** — prevents multiple repositories or
  scopes from running on one host; explicit socket addressing is required.

## Implementation

Phase D delivered the target-side deployment lock in the local and SSH
deployers, lock-aware health verification, `options.nod.daemon` and unit
rendering in `modules/nixos/default.nix`, `DaemonEndpointConfig` in the host
`NodConfig`, `nod daemon status --all` aggregation and overlap warnings, and
the lock-contention and module-evaluation tests. ADR-052 added the enforceable
preflight and `daemon_ownership`; ADR-057 added the real VM checks. See
[daemon-control.spec.md](../spec/daemon-control.spec.md) and
[machine-interface.spec.md](../spec/machine-interface.spec.md).
