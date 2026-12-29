# ADR-085: Restart-Safe Activation, Rollback, Journal Recovery and Stale Rollout Reconciliation

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** maintainers
- **Refines:** ADR-003 (deployment state machine), ADR-026 (universal target activation), ADR-028 (GitOps reconciler semantics), ADR-029 (health verdicts), ADR-047 (machine interface), ADR-050 (deployment locks), ADR-067 (target lock and local activation), ADR-075 (unified runtime), ADR-078 (rollout state/resume), ADR-079 (target-side pull execution), ADR-084 (store-path distribution); refined by ADR-086 (failed `store.pull` journal retry) and ADR-087 (bounded shutdown, persistent activation record, resumed health/rollout reconciliation)
- **Related:** [ssh-free-execution-and-routing.spec.md](../spec/ssh-free-execution-and-routing.spec.md), [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md), [gitops-pull-permits.spec.md](../spec/gitops-pull-permits.spec.md), [deployment-pipeline.spec.md](../spec/deployment-pipeline.spec.md), [store-distribution.md](../operations/store-distribution.md)

## Context

Activating a host whose new closure contains `nod` stops or restarts
`nod-daemon.service`. The pre-6.0.2 local deployer launched
`systemd-run --wait` as a child of `nod-daemon.service`; stopping the daemon
killed the waiting client, so the old daemon observed a non-zero status even
though the transient activation unit finished successfully, attempted a
rollback while being stopped, and could reset `/nix/var/nix/profiles/system`
while `/run/current-system` stayed on the new generation. The same class of
false failure applied to remote `exec.activate` calls when the target daemon
restarted during the switch, and to pull-permit replay after a daemon restart
(an orphaned `InProgress` journal record blocked the same idempotency key).
Rollback itself could also stop the daemon that was executing it.

Separately, a successful no-change GitOps reconciliation left a stale
terminal `failed`/`aborted` rollout state visible forever, because rollout
completion only ran for a resumed incomplete rollout.

## Decision

### 1. Durable detached activation records

Root/systemd local activation is split into a durable record and an
independent transient unit:

- Before launching, the daemon writes
  `<deploy-lock-dir>/activation.json` (schema version 1) containing the
  activation id, host, canonical target closure, action, unit name, generic
  flag, previous profile target, start time and per-attempt started/done/stdout/
  stderr paths. Writes are atomic (temp file + sync + rename).
- `systemd-run --no-block --collect --unit nod-activate-...` starts a POSIX
  shell wrapper in its own transient unit, forwarding the caller daemon's
  `PATH` (and `HOME` when set) with `--setenv` so NixOS switch scripts and
  helper commands see the same tool environment as a direct activation. The
  wrapper:
  1. touches its started marker,
  2. opens the deployment lock (`/run/nod/deploy.lock`) and acquires it with
     `flock -w 30` (the launcher holds it during spawn handoff and releases it
     immediately afterwards; the wrapper owns it for the whole switch),
  3. runs the profile update (`nix-env -p ... --set` for `switch`/`boot`) and
     the closure's activation binary with captured stdout/stderr,
  4. closes the lock descriptor, then writes `exit_code=<n>` (and
     `lock_busy=1` when lock acquisition failed) to its done file.
- The launcher, or a fresh daemon after a restart, reconciles the record:
  - a matching `running` record is waited for (no second activation, no lock
    contention); the record is considered stale only when its wrapper never
    started and the transient unit is gone, or when its unit ended without a
    done file, in which case live profile/current-system consistency may let a
    completed switch be accepted;
  - a matching `succeeded` record returns success without activating again
    when the live state is consistent; a split state where
    `/run/current-system` already equals a real NixOS closure but the profile
    does not is repaired by pinning the profile;
  - the record and lock file live in `/run/nod`, which the NixOS service
    preserves across stop/restart with `RuntimeDirectoryPreserve = "yes"`
    (ADR-087); the `flock` itself is released when its holder exits;
  - a matching `failed` record reports a typed activation error (or
    `host.busy` for lock contention), and is consumed so a later attempt can
    start fresh;
  - live state already matching the target closure/action is idempotent and
    does not run `switch-to-configuration` again.
- Post-activation verification for a real NixOS closure requires profile and
  `/run/current-system` consistency for `switch` (profile only for `boot`);
  generic and test/fake closures keep exit-status-based success because they
  do not own the host system links. A resumed/idempotent activation runs a
  fresh health observation with `baseline = None` after releasing the
  activation lock (ADR-087): disabled probes -> `Unverified`, reboot marker
  -> `PendingReboot`, otherwise the real probe verdict (`Healthy` when clean,
  `Degraded` when problems exist because no baseline survives to attribute
  them). A normal in-process activation keeps the baseline comparison and
  `DegradedPreExisting` attribution.
- `exec.status` gains kind `activation`, returning the durable record state,
  closure/action, exit code, profile/current targets and consistency flag.
  This is local capability status only; no protocol feature or wire schema is
  added.

### 2. Restart-safe rollback and generation selection

Rollback uses the same detached wrapper and record mechanism (action
`rollback`) so rolling back a `nod` package does not kill the rollback client.
The target generation is resolved in Rust from the profile directory's numeric
`system-N-link` generations: a normal rollback selects the greatest generation
below the profile's current generation; when `/run/current-system` and the
profile disagree, the older of the two observed generations is selected so a
half-finished activation or premature profile reset is repaired rather than
skipping another generation. A successful rollback record for an already
converged state makes replay idempotent.

### 3. Interrupted capability journal recovery

On daemon startup, after acquiring the single runtime lock and before workers
start, `LocalCapabilityHandler::recover_interrupted_operations` drops journal
records left `InProgress` by the previous process. Such records cannot still
belong to a live in-process operation; dropping them lets an idempotent
pull-permit replay run `store.pull`/`exec.activate` again while the durable
activation record and deployment lock prevent duplicate activation. Completed
records keep their replay semantics; failed `store.pull` records are reopened
for retry under the same key per ADR-086, while failed records for other
capabilities keep their fail-closed replay semantics.

### 4. Remote activation reconciliation

When a remote `exec.activate` call fails with an unknown outcome (transport
loss, unavailable or timeout, never a typed activation refusal), the
execution router polls `exec.status` kind `activation` within a bounded
window. It waits for a matching running record, verifies the target's
reported consistency on success, reports a recorded failure as a deployment
error, and only reissues `exec.activate` when a new target explicitly reports
`state: none` (safe because the target de-duplicates through its record and
lock). Empty health observation after a converged activation becomes
`Unverified`, never a false rollback; targets without activation records fall
back to checking `current_closure` for `switch`/`test`.

### 5. Stale terminal rollout supersession and resumed host reconciliation

A successful no-change reconciliation where every host is settled supersedes a
terminal `failed` or `aborted` rollout state with a fresh completed state built
from the current deterministic plan (`from_plan_after`), preserving monotonic
per-host permit sequence watermarks and using the next authority epoch.
Terminal stale state is treated as needing a full evaluation, so the
revision-unchanged fast path cannot keep it forever. Incomplete rollouts keep
their existing semantic-resume completion path and are never replaced by a
fresh plan; active/unsettled cycles never overwrite rollout state. Previews
still write nothing.

On an incomplete-rollout resume (ADR-087), every saved host whose fresh
inspection observes its current closure equal to the target is settled
(`Unchanged` preserved, otherwise `Deployed`) with current/target closures,
cleared detail and fresh health recorded in the rollout state and `SyncState`;
this runs for the `changed_hosts`-empty completion path too so stale
`prepared`/`failed`/old-closure entries never survive. Resume forces fresh
health verification even when `HEALTH_REFRESH_SECS` has not elapsed, so
`last_verified_rev` is set immediately once all always-on and present
intermittent selected hosts are healthy (absent intermittent hosts excused
under ADR-090).

## Consequences

- Upgrading a node's `nod` package can restart the daemon without the
  activation being misclassified as failed, and the new daemon observes the
  real result instead of re-activating or rolling back a successful switch.
- Lock ownership follows the switch itself, so a dead daemon does not release
  the lock while the switch is still running.
- Genuine activation failures still report typed errors and roll back to the
  previous generation; a failed switch's profile/current split is detected and
  repaired by rollback.
- Pull-permit targets and pushed targets converge after daemon restarts without
  duplicate activation; stale failed rollout documents clear on the next clean
  reconciliation, and resumed rollouts reconcile already-at-target hosts and
  establish `last_verified_rev` immediately once healthy (ADR-087).
- Retention/cleanup of per-attempt log files under `/run/nod` is best-effort
  (tmpfs cleared on reboot); no new configuration fields or wire messages are
  introduced. The NixOS module adds `util-linux` to the daemon path so the
  wrapper's `flock` is available and sets `RuntimeDirectoryPreserve = "yes"`
  (ADR-087) so activation records/logs/lock file survive daemon stop/restart;
  older daemons can still resolve the NixOS system profile's `flock` fallback.

## Honest limits

- The detached flow requires root, systemd and resolvable `systemd-run`,
  `flock`, `sh` and `nix-env`; other environments keep the legacy direct
  wrapper path without a cross-reconnect activation record.
- The first upgrade performed by a daemon older than 6.0.2 still executes the
  old daemon's wait logic during that switch; the restart-safe behavior applies
  once the 6.0.2 daemon performs or reconciles activations.
- If the wrapper unit itself is killed after changing the host but before
  writing its done file, only the live profile/current-system consistency
  check can infer success; an unobservable exit status is not fabricated.
- Health for a resumed/idempotent activation is a fresh probe with
  `baseline = None`: probes disabled -> `Unverified`, reboot required ->
  `PendingReboot`, otherwise the real verdict (`Healthy` or `Degraded` for
  existing problems, since no pre-activation baseline survived); the
  coordinator's verification pass still evaluates fleet health.
- The local activation record is per-host tmpfs state (preserved across daemon
  stop/restart by `RuntimeDirectoryPreserve = "yes"`, cleared on reboot), not
  a distributed transaction log; remote callers reconcile through the
  target's `exec.status` kind `activation`.
