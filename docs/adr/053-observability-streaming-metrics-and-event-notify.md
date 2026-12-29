# ADR-053: Observability, Streaming, Metrics, Dashboard and Event Notify

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. The catalog/MCP counts in this ADR were superseded by ADR-062 and later I10/GitOps/build additions (currently 59 operations, 58 tools, 30 read-only, 17 streaming including `build_plan`). GitOps 2.0 adds `gitops_permit_sent|accepted|rejected|executed` and `rollout_resumed|reset` events plus permit/rollout metrics (ADR-078/079); Distributed Build adds build lifecycle events, audit operation `build`, build usage and `nod_build_*` metrics (ADR-081/082/083). ADR-088 renames the provider-loop metrics/events to `integration_runs`/`integration_failures`, `integration_started`/`integration_finished` and `nod_integration_*`; the historical names below are superseded.

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface contract), ADR-048 (daemon runtime and control protocol), ADR-049 (MCP adapter)
- **Related:** ADR-051 (governance policy), ADR-054 (rollout gates), [observability-metrics.spec.md](../spec/observability-metrics.spec.md)

## Context

Long-running operations already emitted deployment and reconciliation events,
but `fleet_plan`, `fleet_diff`, `fleet_drift`, `integration_plan` and
`integration_apply` were opaque until they returned, MCP clients received no
progress, the daemon exposed no counters, the dashboard had no runtime view
and external integrations had to tail the journal file. Operators and agents
need one event vocabulary shared by CLI streams, MCP progress, the daemon
journal and notification hooks, plus bounded runtime metrics without adding a
network listener.

## Decision

### 1. Event vocabulary

`domain/event.rs` adds the following adjacently tagged (`{"type", "data"}`)
events to the ADR-048 set:

| Event | Data |
|---|---|
| `operation_started` | `{ run_id, operation, hosts: Vec<String> }` |
| `operation_progress` | `{ run_id, operation, host: Option<String>, step, message: Option<String> }` |
| `operation_finished` | `{ run_id, operation, ok: bool, error: Option<String> }` |
| `cycle_deferred` | `{ reason: String, until: Option<Timestamp> }` |
| `gate_evaluated` | `{ run_id, gate: String, passed: bool, detail: Option<String> }` |

`gate_evaluated` was added to the schema with the observability work and is
emitted by the canary promotion gate (ADR-054) with `gate: "canary"` and the
final verdict after any hold. `cycle_deferred` is emitted by the daemon runtime
when policy defers a sweep or provider run (ADR-051). The daemon remote-head
gate continues to emit `gate_head_changed`; it does not emit
`gate_evaluated`.

### 2. Operation events and streaming

`application/observability.rs` provides `OperationEvents`, which emits
`operation_started`, `operation_progress` and `operation_finished` through the
`EventSink` bound in `AppContext`. `fleet_plan`, `fleet_diff`, `fleet_drift`,
`integration_plan` and `integration_apply` emit operation events. Integration operations
have no host list (`operation_started.hosts: []`) and report progress with
`host: None` and step names such as `observe`, `plan`, `apply` and `verify`.
Fleet query operations report the targeted host list and per-host steps.

Deployments, rollbacks and reconciliation cycles keep their domain events
(`deployment_started`, `host_state_changed`, `deployment_finished`,
`cycle_started`, `cycle_finished`) rather than duplicating them as operation
events. `sync_plan` and `sync_apply` emit cycle events (and deployment events
when they activate hosts); `rollback_apply` emits deployment events with the
internal `rollback` action.

At the original decision nine catalog operations declared
`streaming_events: true`: `fleet_plan`,
`fleet_diff`, `fleet_drift`, `deploy_apply`, `rollback_apply`, `sync_plan`,
`sync_apply`, `integration_plan` and `integration_apply`; later I10/GitOps/build
additions bring the current total to 17 (including `store_pull`,
`store_serve`, cache push/verify/gc/fetch/prefetch and `build_plan`).
`RuntimeMetrics.store_distribution` adds core store-path pull/serve counters and
staging/active-export gauges to the JSON snapshot/status; Prometheus rendering
currently covers daemon/cycle/provider/permit/rollout/build sets. Store-path
metrics/events use bounded labels (path hashes, never tickets/secrets),
denial events are capped at one per peer per second and 100 globally, and
global rate limits are checked before denial/accounting.
`--json-stream` writes
NDJSON event lines and a final result line for these operations.
`daemon_events` remains `streaming_events: false`; `nod daemon events
--follow --json-stream` is the CLI-only streaming exception from ADR-047/048.

### 3. MCP progress notifications

When an MCP tool call supplies a progress token (request or request metadata),
the server installs a `ProgressSink` and forwards every event emitted during
that call as an MCP `notifications/progress` message with the same token. The
progress value is a strictly increasing counter starting at 1; the message
summarizes the event (`operation_started`, `operation_progress` with host/step,
`operation_finished`, or the event kind for other events). The final tool
result is unchanged: the envelope still returns synchronously with
`structuredContent` and text content. The forwarder is drained for up to two
seconds after the operation returns; a failed notification is logged at debug
level and never fails the tool call. MCP still does not follow `daemon_events`
and does not advertise MCP Tasks.

### 4. Runtime metrics

`RuntimeMetrics` is part of `RuntimeSnapshot.metrics`:

```text
cycles_started, cycles_finished, cycles_failed,
hosts_deployed, hosts_rolled_back, hosts_failed, hosts_unreachable,
provider_runs, provider_failures,
gate_checks, gate_failures,
events_emitted,
last_cycle_duration_ms,
permits_sent, permits_accepted, permits_rejected, permits_executed,
permits_failed, rollout_resumes, rollout_resets,
uptime_secs
```

Permit/rollout counters are updated from the GitOps permit/rollout events
(ADR-078/079); they are present in the JSON snapshot/metrics envelope and in
Prometheus text. Prometheus output renders every `RuntimeMetrics` counter
(base cycle/host/provider/gate/event plus `nod_permits_*_total` and
`nod_rollout_*_total`) with `# HELP`/`# TYPE ... counter`, followed by the
`nod_last_cycle_duration_ms` and `nod_uptime_seconds` gauges.

The event bus increments counters from emitted events: `events_emitted` on
every record; `cycles_started`/`cycles_finished`/`cycles_failed` and host
counters from cycle and deployment events; `provider_runs` from
`provider_finished` and `provider_failures` when its outcome is `failed`;
`gate_checks`/`gate_failures` from `gate_evaluated`. The runtime increments
gate counters for remote-head gate attempts and records the measured duration
of each sweep as `last_cycle_duration_ms`. `uptime_secs` is computed when the
snapshot is read.

The `daemon_metrics` catalog operation (read-only, `none` scope, pure,
`open_world: true`, MCP-exposed) takes `DaemonTarget` and returns
`{ metrics: RuntimeMetrics }`. The CLI exposes `nod daemon metrics [--host
HOST] [--socket PATH] [--format prometheus|json]`. The default human format is
Prometheus text exposition with counters named `nod_<name>_total` for every
counter, plus gauges `nod_last_cycle_duration_ms` (0 when no cycle completed)
and `nod_uptime_seconds`. `--format json` prints the JSON success envelope; the
global `--json` flag always emits the envelope. There is no metrics server and
no TCP listener.

### 5. Dashboard daemon panel

`nod dashboard` adds a fourth pane `Daemon` after `Matrix`, `Details` and
`Logs` (Tab cycles through all four). The event loop resolves the local daemon
socket from the self host's configured `config.nod.daemon.socket`, falling
back to `/run/nod/daemon.sock`, and refreshes the panel about once per second.
Each refresh reads `status` with a 500 ms timeout and the latest eight journal
records with a 500 ms timeout. The pane shows lifecycle, paused state, current
activity, next sweep/gate deadlines, all runtime metrics, provider state, the
last cycle summary and up to six recent events (newest first). When the daemon
is unreachable or times out, the pane shows `Daemon not running` with the
diagnostic and keeps the rest of the dashboard usable. The dashboard does not
add new daemon control actions.

### 6. Event notification hook

`nod daemon` accepts `--event-notify COMMAND`; the NixOS module exposes
`options.nod.daemon.eventNotify`, rendered as `--event-notify`. Each
`EventRecord` is serialized as one JSON line and written to the stdin of
`sh -c COMMAND`; stdout and stderr of the hook are discarded and its failures
are logged without stopping the daemon. Delivery is asynchronous through a
bounded queue of 256 records: when the hook cannot keep up, records are dropped
with a warning. One invocation has a 30-second timeout and is killed on
timeout or drop. On shutdown the queue is closed and the worker is awaited for
up to two seconds. The hook is a generic command bridge (for example a webhook
script); the core gains no HTTP dependency.

## Consequences

- Agents can observe long-running plan/diff/drift/provider work through one
  event vocabulary, both in CLI NDJSON streams and in MCP progress messages.
- Metrics are available through the same daemon snapshot and control transport
  as status; Prometheus scrapers can pull text through `nod daemon metrics`
  without a listener.
- The dashboard shows daemon health and recent events locally and degrades
  gracefully when no daemon runs.
- Event hooks are isolated from the daemon: a slow or failing hook cannot
  block scheduling, and bounded buffering prevents unbounded memory growth.
- `daemon_metrics` grows the catalog to 24 operations and MCP to 23 tools
  (14 read-only).

## Rejected alternatives

- **A separate operation event model per adapter** — CLI, MCP and journal would
  drift; one `Event` enum and `EventSink` keeps them aligned.
- **A TCP/HTTP metrics endpoint** — violates the no-listener, SSH-only remote
  model; pull through the existing daemon client instead.
- **Blocking the event bus on notification hooks** — a slow webhook would stall
  scheduling and journal writes; a bounded async queue isolates it.
- **MCP streaming/following events** — MCP progress notifications cover live
  feedback while the synchronous result remains the contract; event following
  stays CLI-only.
- **A separate dashboard daemon connection model** — reuses the daemon client
  and snapshot contract from ADR-048.

## Implementation

Delivered by the observability phase: `domain/event.rs` event variants,
`application/observability.rs`, operation emissions in
`application/operations/{fleet,provider}.rs`, MCP progress forwarding in
`commands/mcp.rs`, `RuntimeMetrics` in `domain/control.rs` and
`application/daemon/event_bus.rs`, `daemon_metrics` operation and CLI
rendering, the dashboard `Daemon` pane in `src/ui/`, and
`application/daemon/event_notify.rs` with `--event-notify` and the module
option. See [observability-metrics.spec.md](../spec/observability-metrics.spec.md).
