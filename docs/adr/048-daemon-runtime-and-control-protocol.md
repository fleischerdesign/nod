# ADR-048: Daemon Runtime and Control Protocol

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. The hidden SSH bridge/remote daemon control and the shared approvals/audit files were later replaced by node capabilities, daemon-private H1–H4 state stores and signed audit (ADR-058–061, 067).
>
> **Amended by GitOps 2.0 (ADRs 075–079):** `nod daemon` always starts the node runtime and GitOps/provider/pull workers are optional. The startup order now acquires `shared/runtime.lock` for every daemon and `shared/sync.lock` only for a GitOps worker, runs ownership preflight/self-check only for a GitOps worker, loads providers only for the provider loop, and starts transports/artifacts/cache/protocol before `daemon_started`. `RuntimeSnapshot` makes GitOps fields optional and adds `workers`, `rollout` and `pull`; new GitOps permit/rollout events and metrics exist; the NixOS module moved GitOps options to `options.nod.node.gitops`. Details below are updated where practical; see ADR-075 for the contract.

> **Amended by ADR-088 (2026-12-29):** the provider reconciliation loop and its runtime/control surface are integration-named: `RuntimeSnapshot.integrations` (`IntegrationRuntimeSnapshot.integration`), `workers.integrations`, `integration_runs`/`integration_failures`, `integration_started`/`integration_finished`, `Activity::Integration`, and `daemon_reload` returns `{ "integrations": N }`. The provider adapter plugin runner configuration remains `[providers]` in node config. The historical names in the snapshot and event tables below are superseded.

- **Status:** Accepted
- **Date:** 2026-12-21
- **Deciders:** maintainers
- **Refines:** ADR-028 (GitOps reconciler semantics), ADR-030 (provider protocol)
- **Related:** ADR-047 (machine interface contract), ADR-049 (MCP adapter), ADR-050 (fleet ownership and deployment locks), ADR-051 (governance policy), ADR-052 (enforceable daemon ownership), ADR-053 (observability and metrics), ADR-054 (rollout gates), [daemon-control.spec.md](../spec/daemon-control.spec.md)

## Context

The reconciler loop lives in `commands/daemon.rs`: it owns scheduling, provider
orchestration, backoff, SIGHUP and SIGTERM handling. Presentation and runtime
policy are mixed in one module, there is no way to observe what the daemon is
doing, and there is no way to control it beyond sending a signal. Agents and
operators need to read the runtime state, follow the event stream, trigger a
sweep, pause and resume reconciliation, reload configuration, and drain the
daemon before maintenance.

The transport must respect the agentless model: a Unix domain socket on the
host, peer-credential authorization on Linux, and the existing SSH profile as
the only remote trust boundary. No TCP listener is introduced.

## Decision

### 1. The runtime moves into the application layer

`application/daemon/` contains `DaemonRuntime`, `RuntimeHandle`,
`ControlCommand`/`ControlResult`, the event bus and journal wiring, the
schedule/backoff/pause/trigger/drain state machine, and provider scheduling
moved out of `commands/daemon.rs`. `commands/daemon.rs` becomes thin CLI
wiring.

Domain pieces:

- `domain/time.rs`: `Timestamp`, `now()`.
- `domain/event.rs`: `Event`, `EventRecord`, `EventCursor`, `RunId` and
  `CycleId` (UUID v4 string newtypes).
- `domain/control.rs` (or `domain/runtime.rs`): `RuntimeSnapshot`,
  `Lifecycle`, `Activity`, `CycleSnapshot`, `HostProgress`,
  `ProviderRuntimeSnapshot`, `ScheduleSnapshot`, `ScopeSummary`,
  `TriggerKind`, `TriggerOutcome`.
- `domain/ports/events.rs`: `EventSink` (`fn emit(&self, event: Event)`) and
  `EventLogPort` (`append`, `read`).
- `domain/ports/daemon_control.rs`: typed client port for daemon
  control/observation (`status`, `events_read`, `events_follow`, `trigger`,
  `pause`, `resume`, `reload`, `drain`), implemented by the UDS and SSH
  clients and used by CLI and MCP.
- `DeploymentState` moves to the domain (`domain/plan.rs` or
  `domain/deployment.rs`) so events can carry it; the application pipeline
  re-exports it.

`infrastructure/control/` holds the JSON-RPC 2.0 protocol types, the UDS
server with peer-credential authorization, the UDS client, the SSH-bridge
client, the hidden bridge relay and shared framing.
`infrastructure/state/event_journal.rs` holds the JSONL journal with rotation
and the in-memory ring/broadcast adapter.

### 2. Runtime model and lifecycle

The runtime is a single event loop that spawns at most one activity at a time
(`Gate`, `Sweep`, `Provider`, `Reload`) and remains responsive to control
commands and signals while an activity runs.

Startup order is fixed:

1. validate options and normalize scope;
2. acquire `shared/runtime.lock`; when a GitOps worker is enabled also acquire
   `shared/sync.lock` (ADR-050/075/078);
3. bind the UDS;
4. serve control with lifecycle `starting`;
5. when a GitOps worker is enabled, run the ownership preflight (ADR-052/075)
   and the local self-check; when the provider loop is enabled load providers;
6. start configured transports, artifacts/cache and node protocol server;
7. set lifecycle `running` and emit `daemon_started`;
8. enter the loop.

A runtime-only daemon skips steps 2/5's GitOps pieces and needs no flake path.

A preflight refusal emits `daemon_stopped` (not `daemon_started`), flushes the
journal, removes the socket and releases the lock. Policy deferrals
(`cycle_deferred`, ADR-051/054) and event notify hooks (ADR-053) extend the
loop without changing the one-activity-at-a-time rule.

Scheduling keeps ADR-028 semantics: sweep cadence (`interval`, jitter,
backoff), gate cadence (`gate_interval`, jitter), and provider schedules. The
gate observes the remote head; a change marks a sweep due and never replaces
the sweep cadence. The gate continues while paused. Error and backoff rules
are unchanged from ADR-028.

Pause is runtime-only and not persisted; a restart clears it. While
`paused = true`, no new sweep or provider run starts, an active activity
finishes, the gate still runs, and a pending trigger remains pending. Resume
makes the loop reevaluate due work immediately, respecting backoff; due sweeps
and providers start. Pause and resume are idempotent, allowed while an
activity runs, and rejected while draining.

Trigger semantics:

| State | Result |
|---|---|
| Idle | Start a sweep now; outcome `started` |
| Activity running | Set the single coalesced `pending_trigger`; outcome `queued` |
| Paused | Error `daemon.paused` |
| Draining or starting | Error (`daemon.draining` / `daemon.starting`) |

A pending trigger starts a sweep after the current activity completes unless
the runtime is paused or draining, with trigger kind `manual`.

Reload (control) fails with `daemon.busy` and the current activity when an
activity is active. Otherwise it reloads providers and the fleet declaration,
returns the provider count, and emits `daemon_reloaded` or a reload error.
SIGHUP keeps deferred semantics: while busy it records `reload_pending` and
applies the reload when idle; success emits an event, failure logs and emits
an event.

Drain sets `draining` and emits `daemon_draining`, waits for the active
activity to finish, then emits `daemon_stopped`, flushes the journal, removes
the socket, releases the lock and exits 0. An idle daemon drains immediately.
SIGTERM and SIGINT behave like drain. While draining, trigger and reload are
rejected, pause and resume are rejected, and status/events are still served
until exit.

On activity completion the snapshot updates `last_cycle` as `{ cycle_id,
trigger, started_at, finished_at, report }`. The next sweep is `now +
(report.backoff_secs if > 0 else jittered interval)`. A pending trigger
overrides the next sweep when not paused or draining.

### 3. Runtime snapshot

`RuntimeSnapshot` is the public observation document:

```text
schema_version, instance_id, pid, version, started_at,
lifecycle: starting | running | draining,
paused: bool,
activity:
  idle
  | sweep { started_at, trigger, cycle_id?, hosts: Vec<HostProgress> }
  | provider { provider, order, started_at }
  | gate { started_at }
  | reload { started_at },
schedule { next_sweep_at?, next_gate_at?, interval_secs, gate_interval_secs,
           backoff_until?, backoff_rev? },
providers: Vec<ProviderRuntimeSnapshot {
  name, order, apply, interval_secs, next_run_at, failures,
  condition?, last_run_at?, last_outcome?
}>,
last_cycle?,
pending_trigger,
last_gate? { observed_at, head },
metrics: RuntimeMetrics {
  cycles_started, cycles_finished, cycles_failed,
  hosts_deployed, hosts_rolled_back, hosts_failed, hosts_unreachable,
  provider_runs, provider_failures, gate_checks, gate_failures,
  events_emitted, last_cycle_duration_ms,
  permits_sent, permits_accepted, permits_rejected, permits_executed,
  permits_failed, rollout_resumes, rollout_resets, uptime_secs
},
scope: Option<ScopeSummary>, repo: Option<String>, branch: Option<String>,
flake_path: Option<String>, state_dir,
workers: { gitops, providers, pull },
rollout: Option<RolloutSummary>, pull: Option<PullWorkerSnapshot>
```

GitOps fields (`schedule`, `scope`, `repo`, `branch`, `flake_path`,
`last_cycle`, `last_gate`) are absent/null on runtime-only nodes; `rollout`
and `pull` are present when the corresponding worker/cycle has data.

Monotonic `Instant` deadlines are converted to wall-clock timestamps for
display. Snapshot consistency uses one shared `Arc<RwLock<RuntimeSnapshot>>`
updated by the loop and event bus; `status` reads it without blocking
activities.

### 4. Events and observation

`EventRecord` is `{ instance_id, seq, at, event }`. `seq` is monotonic per
daemon instance starting at 1; `instance_id` is a UUID v4 per daemon start. A
CLI one-shot stream uses its own generated stream id (UUID) and `seq` starting
at 1.

`Event` is adjacently tagged as `{"type": "...", "data": {...}}` with
`rename_all = "snake_case"`:

| Event | Data |
|---|---|
| `daemon_started` | `{ pid, version }` |
| `daemon_reloaded` | `{ providers }` |
| `daemon_reload_failed` | `{ message }` |
| `daemon_paused` | `{}` |
| `daemon_resumed` | `{}` |
| `daemon_draining` | `{}` |
| `daemon_stopped` | `{}` |
| `cycle_deferred` | `{ reason, until: Option<Timestamp> }` (ADR-051/054) |
| `gate_head_changed` | `{ previous: Option<String>, head: String }` |
| `gate_evaluated` | `{ run_id, gate, passed, detail: Option<String> }` (ADR-054) |
| `operation_started` | `{ run_id, operation, hosts: Vec<String> }` (ADR-053) |
| `operation_progress` | `{ run_id, operation, host: Option<String>, step, message: Option<String> }` |
| `operation_finished` | `{ run_id, operation, ok: bool, error: Option<String> }` |
| `cycle_started` | `{ cycle_id, trigger: "schedule" \| "gate" \| "manual" }` |
| `cycle_finished` | `{ cycle_id, report: SyncReport }` |
| `deployment_started` | `{ run_id, action, dry_run, hosts: Vec<String> }` |
| `host_state_changed` | `{ run_id, host, state: DeploymentState }` |
| `deployment_finished` | `{ run_id, aborted, outcomes: Vec<HostOutcomeDto>, duration_ms: Option<u64> }` |
| `provider_started` | `{ provider }` |
| `provider_finished` | `{ provider, outcome: ProviderRunOutcome ("unchanged" \| "planned" \| "applied" \| "refused" \| "failed" \| "deferred"), detail: Option<String> }` |
| `gitops_permit_sent` | `{ permit_id, target, action, sequence, authority_epoch, plan_hash }` (ADR-079) |
| `gitops_permit_accepted` | `{ permit_id, target, action, sequence, authority_epoch, plan_hash }` |
| `gitops_permit_rejected` | `{ permit_id, target: Option<String>, code, detail }` |
| `gitops_permit_executed` | `{ permit_id, target, action, sequence, authority_epoch, plan_hash, ok, detail: Option<String> }` |
| `rollout_resumed` | `{ revision, plan_hash, authority_epoch, phase, wave_index }` (ADR-078) |
| `rollout_reset` | `{ code, previous_revision?, previous_plan_hash?, revision?, plan_hash?, detail }` |

`deployment_started.action` serializes `DeploymentAction`; `rollback` is
emitted by `rollback_apply` and is internal/event-only, not accepted by CLI
`--action` parsing.

`EventCursor` serializes and parses as the string `"<instance_id>:<seq>"`.

Emission uses an optional `EventSink` bound in `AppContext` via
`with_event_sink`. `DeployFleetUseCase` generates a `run_id` (or accepts one
through internal `DeploymentOptions.run_id`) and emits deployment and host
events around state-machine transitions. `SyncReconcilerUseCase` generates
`cycle_id`, sets the deployment `run_id = cycle_id`, and emits cycle events.
The daemon runtime binds a sink that feeds the event bus: the bus assigns
`seq`, timestamp and instance id, appends to the journal, broadcasts and
updates shared snapshot host progress. CLI `--json-stream` binds a sink that
writes NDJSON. Runtime-level events (pause, reload, gate, lifecycle) are
emitted by the runtime.

Journal rules:

- `events.jsonl` in the state directory; each line is an `EventRecord`.
- Rotate at 8 MiB, keeping three archives: `events.jsonl.1` through
  `events.jsonl.3`. Reads merge archives oldest to newest, then the current
  file.
- `events.read` with a cursor returns records after that record in journal
  order. An unknown or rotated cursor fails with `daemon.cursor_expired` and
  details `{ earliest_cursor?, latest_cursor? }`.
- Without a cursor, `tail` returns the last N records and sets `truncated:
  true` when more existed. `tail` and `after` are mutually exclusive.
- Follow subscribes to the broadcast first, replays the journal after the
  cursor when given, and deduplicates by `(instance_id, seq)`. On lag the
  server sends `events.closed { subscription_id, reason: "lagged" }`; on
  shutdown it sends reason `"shutdown"`. When represented as an error, the
  lagged close maps to `daemon.subscription_lagged` (`unavailable`, retryable,
  exit 4); it is never returned by a unary operation.

### 5. Control transport: JSON-RPC 2.0 over UDS

Framing is newline-delimited JSON-RPC 2.0 over a Unix domain socket, UTF-8,
one request per line, with a maximum frame of 8 MiB. An oversized frame is
answered with an error and the connection is closed.

The first request must be `initialize` with `{ "protocol_version": 1,
"client": { "name", "version" } }`. The result is `{ "protocol_version": 1,
"server_version", "instance_id", "methods" }`. A version mismatch is the
application error `daemon.version_mismatch`; any request before `initialize`
is `daemon.protocol_error`, and a repeated `initialize` on an initialized
connection is `daemon.protocol_error`.

| Method | Parameters | Result |
|---|---|---|
| `initialize` | `{ protocol_version, client: { name, version } }` | `{ protocol_version, server_version, instance_id, methods }` |
| `status` | none | current `RuntimeSnapshot` |
| `events.read` | `{ after?, tail?, limit? }` | `EventsPage` |
| `events.follow` | `{ after? }` | `{ subscription_id }` |
| `events.unsubscribe` | `{ subscription_id }` | `{}` |
| `trigger` | none | `{ outcome: "started" \| "queued" }` |
| `pause` | none | `{ paused: true }` |
| `resume` | none | `{ paused: false }` |
| `reload` | none | `{ providers: u32 }` |
| `drain` | none | `{ draining: true }` |
| `ping` | none | `{}` (liveness; no state change) |

`events.follow` sends server notifications `events.event { subscription_id,
record }` and a terminal `events.closed { subscription_id, reason }`.
`events.unsubscribe` returns `{}`.

JSON-RPC standard codes are used for parse, invalid request, method not
found, invalid params and internal errors. Every application or control error
uses JSON-RPC code `-32000` with `data = ErrorBody` (ADR-047). Protocol and
transport errors use the standard codes.

### 6. Socket lifecycle, peer credentials and remote transport

The daemon listens on `--socket PATH`, default `/run/nod/daemon.sock`. It
creates the parent directory when missing (or relies on systemd
`RuntimeDirectory`), binds, and sets mode `0660`. A stale socket is detected by
a connection attempt: if a live daemon answers, binding is refused; otherwise
the socket file is removed. The socket is removed on clean exit.

On Linux, peer credentials are read with `SO_PEERCRED` (via tokio peer
credentials or libc). Read-only methods are allowed to any connected peer
permitted by socket permissions. Mutating methods (`trigger`, `pause`,
`resume`, `reload`, `drain`) require peer UID equal to the daemon process UID
(root for a system daemon). An unauthorized peer receives kind `auth` with
code `control.unauthorized`. On platforms without peer credentials, socket
permissions are the authorization boundary and this limitation is documented.

Remote access uses a hidden `nod daemon bridge --socket PATH` command that
relays stdin/stdout to the local UDS byte-for-byte. `nod daemon ... --host
HOST` resolves the `SshProfile` from fleet configuration, spawns `ssh ... nod
daemon bridge --socket PATH` with piped stdio, and speaks the same JSON-RPC
protocol. Local host or `local` uses the UDS directly. `--all` queries
inventory hosts whose host `nod_config` has `daemon.enable == true`
concurrently on each configured `daemon.socket` and reports partial failures
per host. The SSH bridge uses non-interactive SSH options compatible
with the existing resolved profile (BatchMode where appropriate); the remote
side needs `nod` in `PATH`.

`ResolvedDaemonTarget` is internal (`Local { socket }` or `Ssh { host,
profile, socket }`): an explicit target socket always wins; a named remote
host falls back to its `nod_config.daemon.socket`; local targets use the
explicit socket or `/run/nod/daemon.sock`.

### 7. CLI

Global output flags from ADR-047 (`--json`, `--json-stream`, `--log-format`,
`--color`) are available to daemon subcommands; `--json-stream` is valid only
for the CLI-only `events --follow` mode. The synopsis lists the
command-specific flags.

```text
nod daemon status   [--host HOST | --all] [--socket PATH]
nod daemon metrics  [--host HOST] [--socket PATH] [--format prometheus|json]
nod daemon ownership [--flake PATH]
nod daemon events   [--host HOST] [--socket PATH] [--after CURSOR] [--tail N]
                    [--limit N] [--follow]
nod daemon trigger | pause | resume | reload | drain [--host HOST] [--socket PATH]
nod daemon          [run mode; same flags as sync without --once] [--socket PATH]
                    [--policy PATH] [--event-notify COMMAND]
nod daemon bridge   --socket PATH   (hidden)
```

The NixOS module exposes runtime service options under `options.nod.daemon`
(`policyFile` → `--policy`, `eventNotify` → `--event-notify`, etc.); GitOps
worker options including `canaryHoldSecs`/`requireCanaryHealthy` live under
`options.nod.node.gitops` and are rendered into `/etc/nod/node.toml`
(ADR-050/052/053/054/075). Runtime metrics are served through
`daemon_metrics`; Prometheus text renders every `RuntimeMetrics` counter as a
`nod_*_total` counter (including the permit/rollout counters) plus gauges
`nod_last_cycle_duration_ms` and `nod_uptime_seconds`, and the JSON
snapshot/envelope carries the same metrics; there is no metrics listener.

Control subcommands also accept `--flake PATH` (default `.`) to resolve remote
host profiles. `--socket` is optional: a named host falls back to its
configured `nod_config.daemon.socket`; local targets default to
`/run/nod/daemon.sock`.

`events --follow` is CLI-only and not an MCP streaming mode: `--json` and
`--tail`/`--limit` with `--follow` are rejected as `invalid_input`. With
`--json-stream`, event lines are emitted; a `shutdown` close exits 0 without a
final result line, while a `lagged` close writes a final `result` error line
(`daemon.subscription_lagged`) and exits 4. The catalog operation
`daemon_events` has `streaming_events: false` and MCP never follows.

An unknown `--host` maps to `scope.unknown_host` (`not_found`, exit 2); an
unreachable host or a daemon that is not running maps to `unavailable`
(exit 4). The typed client port keeps the CLI and MCP independent of whether
the peer is local or behind the SSH bridge.

### 8. State, crash and restart

`state.json` remains internal reconciler memory and is not part of the public
contract. `in_progress` recovery is unchanged: a run that starts with a
non-empty `in_progress` performs a drift check instead of assuming the previous
attempt succeeded. GitOps 2.0 adds the durable rollout document
`shared/gitops-rollout.json` and target-private `private/pull-permits.json`
(ADR-078/079); events, journal and snapshot remain the public observation
contract, and deleting `state.json` still costs one drift check.

After a crash or restart mid-cycle the journal may lack `cycle_finished`, and
the new daemon has a new `instance_id`. A cursor from the old instance replays
from the journal if its records are still present; otherwise the read fails
with `daemon.cursor_expired`. A lagging follow subscription closes with reason
`"lagged"` and the client resumes from its last cursor.

## Consequences

- Runtime policy is testable in the application layer with mock ports and
  deterministic time; the CLI is reduced to argument parsing and rendering.
- Every state change is observable through a durable, cursor-addressed event
  stream; agents can reconstruct what the daemon did without reading
  `state.json`.
- One activity at a time preserves the deployment serialization guarantees of
  ADR-028 while control commands remain responsive.
- Peer credentials give local mutating control an OS-level authorization
  check; remote control stays inside SSH and needs no inbound port.
- The journal is bounded (8 MiB current plus three archives); clients that
  fall behind receive a typed lag close reason or cursor-expiry error and
  re-read from a valid cursor.
- The daemon is stateful in memory (pause, pending trigger) and restarts
  clear that state, which is documented rather than persisted.

## Rejected alternatives

- **Keep the loop in `commands/daemon.rs`** — mixes presentation with runtime
  policy and cannot be driven by tests or an in-process control server.
- **Control over TCP or HTTP** — adds a network listener and a new trust
  boundary; the agentless model keeps SSH as the only remote transport.
- **A separate control binary or state file protocol** — the UDS JSON-RPC
  server is the single contract, with the SSH bridge as a byte relay.
- **Persisting pause and pending triggers** — restart semantics are clearer
  when pause is a live operator action; persistent desired state is the
  configuration, not runtime memory.
- **Reading `state.json` as the public status** — internal reconciler memory
  is not a contract and lacks live activity; the snapshot is.
- **Blocking control while an activity runs** — the event loop remains
  responsive and queues or rejects commands explicitly instead of hanging.
- **Unbounded event history** — rotation with cursor expiry is predictable
  and bounds disk usage.

## Implementation

Phase B delivers domain events and snapshots, `EventSink` in `AppContext`,
use-case emissions, `DaemonRuntime` with the journal/ring/event bus, thin
`commands/daemon.rs`, the UDS JSON-RPC server/client with peer credentials,
the SSH bridge, daemon CLI subcommands, and runtime/control tests. See
[daemon-control.spec.md](../spec/daemon-control.spec.md).
