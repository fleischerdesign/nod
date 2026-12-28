# ADR-087: Bounded Service Shutdown, Persistent Activation Records, Pull Progress/Keepalive and Resumed Rollout Reconciliation

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** maintainers
- **Refines:** ADR-029 (health verdicts), ADR-048 (daemon runtime and control protocol), ADR-050 (fleet ownership and deployment locks), ADR-057 (real NixOS VM verification), ADR-065 (Iroh transport), ADR-067 (SSH-free execution and target lock), ADR-078 (rollout state, authority and resume), ADR-079 (signed pull permits and target execution), ADR-084 (store-path distribution), ADR-085 (restart-safe activation and stale rollout recovery), ADR-086 (failed `store.pull` journal retry)
- **Related:** [daemon-control.spec.md](../spec/daemon-control.spec.md), [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md), [ssh-free-execution-and-routing.spec.md](../spec/ssh-free-execution-and-routing.spec.md), [store-path-distribution.spec.md](../spec/store-path-distribution.spec.md), [deployment-pipeline.spec.md](../spec/deployment-pipeline.spec.md), [store-distribution.md](../operations/store-distribution.md), [configuration.md](../reference/configuration.md), [agent-guide.md](../agent-guide.md)

## Context

The real 6.0.3 fleet rollout surfaced four coupled issues beyond the failed
`store.pull` journal fix:

1. **No progress while a pull runs, and a 60 s idle timeout.** `store.pull` in
   `LocalCapabilityHandler` ignored the capability progress callback, so a
   target spent ~69 s pulling a closure without sending any `OperationProgress`
   frame. The coordinator's QUIC connection hit the default `idle_timeout_secs`
   of 60 s while waiting on the operation stream, closed it, and recorded the
   target as failed; the target's pull completed 13 s later and was recovered
   through an idempotent replay with no duplicate bytes. Iroh also set
   `keep_alive_interval` only when `keepalive_interval_secs` was explicitly
   configured.
2. **Self-switch drain deadlock.** When the failing target advanced the
   rollout to the self-host wave, `switch-to-configuration` stopped
   `nod-daemon`. SIGTERM drained the daemon: it waited for the active sweep,
   the sweep waited for the in-flight detached activation to finish, and the
   activation unit's `switch-to-configuration` waited for `nod-daemon` to
   stop. systemd only broke the cycle at `TimeoutStopSec=900` with SIGKILL.
3. **Lost durable activation record on daemon stop.** `/run/nod` is the
   service's `RuntimeDirectory`; systemd removes it on stop by default. The
   detached activation record, done/started markers and logs disappeared when
   the daemon stopped during its own switch, so the restarted daemon could not
   reconcile the completed activation and treated idempotent replay as
   `Unverified`.
4. **Stale resolved state after restart.** Idempotent and resumed activation
   always returned `HealthVerdict::Unverified` (even when probes were enabled
   and the host was healthy), and an incomplete-rollout resume updated only
   `changed_hosts`. Hosts that had finished or already matched the target while
   the daemon was down kept stale `prepared`/old-closure/empty-health entries,
   and `HEALTH_REFRESH_SECS=900` delayed the fleet `last_verified_rev` marker
   until a later refresh. Operators had to repair `hosts.<self>` manually.

All four were reproducible in the shipped 6.0.3 daemon and are fixed together
without changing catalog operations, wire messages, rollout/permit schemas or
MCP surfaces.

## Decision

### 1. `store.pull` progress forwarding and default Iroh keepalive

`Operations` gains an internal `store_pull_with_progress(ctx, input,
Option<CapabilityProgressCallback>)` wrapper; public `store_pull` calls it with
`None`, keeping CLI/MCP events, audit, policy, approvals and result shapes
unchanged. For every validated `StorePathProgress` the wrapper:

- emits the existing `operation_progress` and `store_path_pull_progress`
  events/fields as before;
- invokes the capability callback with `step = phase.as_str()`, a concise
  bounded (<=256-character control-free) message and an optional percent
  derived from `paths_done/paths_total` when known, else
  `bytes_done/bytes_total`, clamped to `0..=100` (omitted when no counts are
  known).

`LocalCapabilityHandler` dispatch for `builtin::STORE_PULL` calls
`store_pull_with_progress` with the request's progress callback, so the node
protocol relay emits `OperationProgress` frames during long pulls and keeps the
coordinator's operation stream observably live.

Iroh transport configuration derives a default keepalive when
`keepalive_interval_secs` is unset: `max(1, effective_idle_timeout_secs / 3)`
(the default idle timeout stays 60 s, yielding 20 s; an explicit
`keepalive_interval_secs` always wins, including values above the derived
default). This keeps a quiet connection with a long-running operation alive
while still honoring an operator's explicit idle/keepalive settings. Config
validation still requires configured idle/keepalive values to be greater than
zero.

### 2. Bounded service shutdown (SIGTERM/SIGINT)

Service shutdown is a separate runtime command from the `drain` control
operation:

- `nod daemon` SIGTERM/SIGINT calls `RuntimeHandle::shutdown(SERVICE_SHUTDOWN_GRACE)`
  with a 5-second grace. The runtime enters `draining` (rejecting new
  triggers/reloads/pauses/resumes as before), emits `daemon_draining` once and
  waits up to the grace for the active activity.
- If the activity finishes in time its result is processed normally. If the
  grace expires, the runtime aborts the active activity task (and bounds the
  join wait), resets the activity snapshot to `idle`, and continues through
  the normal cleanup path without running the cycle's failure handling: no
  failed rollout state is written and no automatic rollback is issued. The
  detached activation unit is an independent systemd unit that continues to
  completion; persisted rollout state plus the durable activation record let
  the restarted daemon resume and reconcile it.
- Cleanup emits and flushes `daemon_stopped`, closes event subscriptions,
  shuts down worker tasks (build, pull, audit forward), the protocol server,
  artifacts/cache/store-path runtimes and transports, closes the event bus,
  and returns `Ok(())`; the composition root shuts the local control server,
  releases the GitOps and runtime locks and the process exits 0. A service
  shutdown arriving during startup is likewise bounded: the startup task is
  aborted at the deadline and `daemon_stopped` is flushed before exiting 0.
- `nod daemon drain` keeps its existing semantics: it drains and waits for the
  active activity without a deadline (a blocked activity does not cause drain
  to abort it). Existing drain/control tests remain intact.

### 3. Persistent `/run/nod` across daemon stop/restart

`modules/nixos/default.nix` sets `RuntimeDirectoryPreserve = "yes"` on
`nod-daemon.service` alongside `RuntimeDirectory = "nod"` and mode `0750`.
systemd therefore keeps `/run/nod` across stop/restart (it is still tmpfs and
cleared at reboot), preserving `activation.json`, per-attempt started/done/
stdout/stderr files and the `/run/nod/deploy.lock` file; the `flock` itself is
released when the holding process exits and the wrapper continues to own it
while switching.

The durable record remains per-activation and self-cleaning as before: a new
activation overwrites it; a matching failed record is reported and consumed;
stale running records are detected through the started marker/unit state/live
consistency; records for another closure/action do not satisfy the new
activation and are replaced/cleared appropriately; live-state idempotency
still applies. `module-eval` asserts the systemd setting and `vm-daemon`
writes a marker in `/run/nod`, restarts the daemon and verifies the directory
survived.

### 4. Fresh health probes for idempotent/resumed activation

`LocalDeployer` falls back to a fresh health observation with `baseline = None`
when activation is idempotent (already-applied live state or a matching
succeeded record) or resumed after a caller/daemon restart. The activation
lock is released before probing; verification re-takes the shared lock
non-blocking. The verdict rules are:

- probes disabled for the host -> `Unverified`;
- reboot marker present -> `PendingReboot`;
- otherwise the real probe result with no baseline attribution: clean host ->
  `Healthy`, any problem -> `Degraded` (existing problems are not hidden
  behind `Unverified` and are not attributed as pre-existing without a
  baseline).

Normal in-process activation continues to use the pre-activation baseline and
keeps `DegradedPreExisting`/regression attribution.

### 5. Resumed rollout host reconciliation and immediate verification

When an incomplete GitOps rollout resumes:

- Every saved host whose fresh inspection observes its current closure equal
  to the target closure is settled immediately: `Unchanged` is preserved;
  `prepared`/`pending`/`activating`/failed entries become `Deployed`, with
  `current_closure`/`target_closure` set to the observed target and error
  detail cleared. Fresh health is observed for that host (through the routed
  deployer's `exec.health`/local probe), recorded in `SyncState` and stored in
  the rollout host entry/cycle report.
- Hosts still to deploy continue through the normal build/activation wave
  path; completed hosts continue to be skipped as before. Because matching
  hosts are no longer only considered if they appear in `changed_hosts`,
  stale `prepared`/`failed`/old-closure/empty-health entries cannot survive.
- The `changed_hosts`-empty resume completion path applies the same
  reconciliation to all saved hosts before marking the rollout `completed`
  (preserving `Unchanged` entries, clearing stale details and `last_error`),
  so a resume where every host already matches settles all host entries.
- Resuming an incomplete rollout forces fresh fleet health verification even
  when `HEALTH_REFRESH_SECS` has not elapsed: resumed matching hosts are
  probed above, deployed hosts carry their activation health, and any
  remaining missing/stale host health is refreshed by
  `VerifyFleetUseCase::observe_stale`. Thus `last_verified_rev` is set
  immediately once every selected host is healthy, without manual state edits
  or waiting for the 15-minute refresh interval.

## Consequences

- Long `store.pull` operations emit progress frames and quiet pre-existing
  connections stay alive under the default keepalive; explicit idle/keepalive
  settings still take effect. CLI/MCP behavior and schemas are unchanged.
- Stopping `nod-daemon` during its own activation is bounded to the grace and
  cannot deadlock on the activation it started; the detached unit finishes and
  the restarted daemon resumes from durable rollout/activation state. A
  service shutdown does not mark an interrupted rollout failed or trigger a
  rollback, while `nod daemon drain` still waits for active work.
- `/run/nod` activation records and lock files now survive service stop/
  restart on NixOS hosts, enabling reconciliation without manual repair; they
  remain local tmpfs state cleared at reboot.
- Idempotent/resumed activation reports the real fresh health verdict rather
  than `Unverified`; operators see existing failures as `Degraded`, while
  disabled probes and reboot-required states remain distinct.
- Resumed rollouts settle host entries and establish `last_verified_rev`
  promptly once healthy; stale `prepared`/failed entries and old closures no
  longer linger after restart.

## Honest limits

- The service shutdown grace is a fixed 5 seconds; an activity blocked inside
  non-yielding synchronous work may not observe cancellation immediately,
  though the runtime bound on the join prevents cleanup from blocking
  indefinitely. The detached activation unit itself is not stopped.
- Persistent `/run/nod` is still tmpfs: a reboot clears activation records and
  lock files. A record for an activation that never completed and whose unit
  is gone is handled by the existing stale-record rules.
- Fresh resumed/idempotent health has no pre-activation baseline, so existing
  problems are reported as `Degraded` rather than `DegradedPreExisting`;
  normal in-process activation keeps baseline attribution.
- `store.pull` progress percent is derived from per-event counts (closure page
  progress, per-path bytes/chunk progress); it is a coarse progress signal,
  not a bounded-total estimate across the whole closure.
- The default keepalive interval reduces idle-closure risk but does not
  replace explicit timeout/keepalive configuration for unusual networks or
  workloads.
- No wire protocol, catalog, MCP or rollout/permit schema changes are
  introduced; existing schema snapshot suites remain unchanged.

## Implementation

- `crates/nod-application/src/operations/store.rs` (`store_pull_with_progress`,
  bounded progress message/percent), `crates/nod-infrastructure/src/execution.rs`
  (`STORE_PULL` dispatch), `crates/nod-infrastructure/src/transport/iroh.rs`
  (`default_keepalive_interval_secs`, `effective_keepalive_interval_secs`).
- `crates/nod-node/src/daemon/runtime.rs` (`SERVICE_SHUTDOWN_GRACE`,
  `ControlCommand::Shutdown`, retained active task handles for bounded abort),
  `src/commands/daemon.rs` (SIGTERM/SIGINT handler).
- `modules/nixos/default.nix` (`RuntimeDirectoryPreserve = "yes"`),
  `flake.nix` module assertions, `tests/nixos/vm-daemon.nix` restart
  preservation check.
- `crates/nod-infrastructure/src/deployment/local_deployer.rs`
  (`fresh_health_report`, resumed/idempotent probes, injectable probe/reboot
  test seams).
- `crates/nod-application/src/use_cases/sync_reconciler.rs` (observed-target
  saved-host reconciliation, forced fresh verification on resume).
- Regression tests: store pull capability progress forwarding and bounded
  message/percent (application/store-path integration and infrastructure
  capability handler); default keepalive derivation/override and real Iroh
  idle-timeout/keepalive behavior; runtime blocked-activity bounded shutdown vs
  graceful drain and lock/activity cancellation cleanup; fresh idempotent/
  resumed probe verdicts (healthy, degraded baseline-less, disabled, pending
  reboot); resumed rollout with a prepared host at target plus one deploying
  host; resumed rollout with all hosts at target settling stale entries; fresh
  verification/marker on resume when the refresh interval is not yet due.
