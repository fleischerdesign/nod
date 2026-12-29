# nod — Observability, Streaming, Metrics and Event Notify Specification

> Gherkin feature specification for ADR-053
> (`../adr/053-observability-streaming-metrics-and-event-notify.md`): new
> event variants, operation event streams, MCP progress notifications, runtime
> metrics, the dashboard daemon panel and the asynchronous event notify hook.
> Scenarios are observable against mock adapters, the CLI/MCP binaries and an
> in-process daemon; no real Nix/network is required.

---

## Feature: Event vocabulary

```gherkin
@observability @events @adr-053
Feature: Operation, deferral and gate events share one event contract

  Scenario: operation events serialize with their fields
    Given an `operation_started` event
    Then it has run_id, operation and hosts
    Given an `operation_progress` event
    Then it has run_id, operation, optional host, step and optional message
    Given an `operation_finished` event
    Then it has run_id, operation, ok and optional error

  Scenario: cycle_deferred carries reason and optional until
    Given a `cycle_deferred` event
    Then it has a reason
    And it has an optional `until` timestamp

  Scenario: gate_evaluated carries run_id, gate, passed and optional detail
    Given a `gate_evaluated` event
    Then it has run_id, gate, passed and optional detail
    And the canary gate emits it with gate `canary`

  Scenario: events are adjacently tagged snake_case records
    When an event is serialized in an EventRecord
    Then it is `{"type": "...", "data": {...}}`
    And the record has instance_id, monotonic seq, RFC 3339 at and event
```

---

## Feature: Operation event streaming

```gherkin
@observability @streaming @adr-053
Feature: Long-running operations emit operation events and stream them over --json-stream

  Scenario Outline: operation event producers
    Given the operation `<operation>` runs successfully
    Then `operation_started` is emitted first
    And at least one `operation_progress` is emitted
    And `operation_finished` is emitted last with ok true
    And all events share one run_id and the operation id

    Examples:
      | operation      |
      | fleet_plan     |
      | fleet_diff     |
      | fleet_drift    |
      | integration_plan  |
      | integration_apply |

  Scenario: fleet operations report hosts and steps
    Given `fleet_plan` targets two hosts
    When it emits operation events
    Then `operation_started.hosts` lists both hosts
    And progress events carry the host and steps such as `build` and `plan`

  Scenario: provider operations have no hosts
    Given `integration_plan` or `integration_apply` runs
    Then `operation_started.hosts` is an empty array
    And progress events have `host: null`
    And progress steps include `observe`, `plan`, `apply` or `verify` as applicable

  Scenario Outline: streaming catalog operations
    Given the catalog entry `<operation>`
    Then its `streaming_events` is true

    Examples:
      | operation      |
      | fleet_plan     |
      | fleet_diff     |
      | fleet_drift    |
      | deploy_apply   |
      | rollback_apply |
      | sync_plan      |
      | sync_apply     |
      | sync_rollback  |
      | integration_plan  |
      | integration_apply |
      | store_pull     |
      | store_serve    |
      | cache_push     |
      | cache_verify   |
      | cache_gc       |
      | cache_fetch    |
      | cache_prefetch |
      | build_plan     |

  Scenario: deployments and cycles keep their domain events
    Given `deploy_apply` or `rollback_apply` streams events
    Then it emits `deployment_started`, `host_state_changed` and `deployment_finished`
    Given `sync_plan` or `sync_apply` streams events
    Then it emits `cycle_started` and `cycle_finished` (and deployment events when activating)
    And `daemon_events` remains `streaming_events: false`

  Scenario: --json-stream writes NDJSON and a final result
    Given a streaming operation runs with `--json-stream`
    When it finishes
    Then event lines are `{"type":"event","record":<EventRecord>}`
    And the last line is a result line with the envelope fields
    And a non-streaming operation rejects `--json-stream` as invalid input
```

---

## Feature: MCP progress notifications

```gherkin
@observability @mcp @progress @adr-053
Feature: MCP progress tokens receive notifications while a tool runs

  Scenario: progress notifications are forwarded for operation events
    Given an MCP client calls `integration_plan` with a progress token
    When the operation emits events
    Then the client receives `notifications/progress` messages with that token
    And progress values are finite and strictly increase
    And messages mention operation_started, operation_progress and operation_finished
    And the final tool result is the unchanged success envelope

  Scenario: calls without a progress token emit no progress notifications
    Given an MCP client calls a tool without a progress token
    Then the server emits no `notifications/progress`
    And the tool returns its final envelope synchronously

  Scenario: a failed progress notification does not fail the tool
    Given sending a progress notification fails
    When the tool completes
    Then the failure is logged at debug level
    And the final tool result is unchanged

  Scenario: MCP still does not follow daemon events or run tasks
    Given an MCP client calls `daemon_events`
    Then it returns a page synchronously
    And MCP does not follow the event stream
    And MCP does not advertise MCP Tasks
```

---

## Feature: Runtime metrics

```gherkin
@observability @metrics @adr-053
Feature: Daemon runtime counters and gauges are exposed through status and metrics

  Scenario: metrics appear in the runtime snapshot
    Given a running daemon
    When `status` is read
    Then `metrics` has cycles_started, cycles_finished, cycles_failed,
      hosts_deployed, hosts_rolled_back, hosts_failed, hosts_unreachable,
      integration_runs, integration_failures, gate_checks, gate_failures,
      events_emitted, last_cycle_duration_ms, permits_sent,
      permits_accepted, permits_rejected, permits_executed, permits_failed,
      rollout_resumes, rollout_resets, build_campaigns_planned/started/
      resumed/completed/failed/cancelled, build_leases_issued/accepted/
      rejected/expired/cancelled, build_steps_completed/failed/cached/
      verified, build_retries, build_fallbacks, build_verification_failures,
      build_bytes_in/out, build_active_leases/steps/queue_depth/active_slots/
      total_slots, `store_distribution` (pulls_completed/failed, paths_total/
      imported/already_present, bytes_missing/downloaded, chunks_downloaded/
      reused, served_requests/bytes, denied, publications, quarantines,
      fallbacks, staging_bytes, active_exports) and uptime_secs

  Scenario: events update counters
    Given the event bus emits events
    Then events_emitted increments for every record
    And cycle/deployment events update cycle and host counters
    And integration_finished updates integration_runs and failed outcomes update integration_failures
    And gate_evaluated updates gate_checks and failed gates update gate_failures
    And last_cycle_duration_ms records the last completed cycle duration when known
    And gitops_permit_sent/accepted/rejected/executed update
      permits_sent/permits_accepted/permits_rejected/permits_executed or
      permits_failed on failed execution
    And rollout_resumed and rollout_reset update rollout_resumes and
      rollout_resets
    And build campaign/lease/step/verification events update the matching
      build counters and active lease/step/queue/slot gauges
    And `store_path_pull_*`, `store_path_served/denied/publication_changed/
      source_quarantined/fallback` events update `store_distribution` counters;
      store-path events/metrics use bounded labels (path hashes, no tickets/
      secrets), denial events are capped at one per peer per second and 100
      globally, and global rate limits are checked before denial/accounting

  Scenario: uptime is computed when the snapshot is read
    Given a daemon started at a known time
    When the snapshot is read later
    Then uptime_secs reflects the elapsed seconds

  Scenario: daemon_metrics operation returns the metrics
    When `daemon_metrics` runs with a daemon target
    Then its output is `{ "metrics": RuntimeMetrics }`

  Scenario: Prometheus format uses nod counters and gauges
    When `nod daemon metrics --format prometheus` runs
    Then it prints counters named `nod_*_total` with `# HELP`/`# TYPE ... counter`
    And it prints gauge `nod_last_cycle_duration_ms` (0 when unset)
    And it prints gauge `nod_uptime_seconds`
    And metric names include `nod_cycles_started_total`,
      `nod_events_emitted_total`, `nod_gate_checks_total` and
      `nod_integration_failures_total`
    And it renders the daemon/cycle/provider/permit/rollout/build counter sets,
      including `nod_permits_sent_total`, `nod_permits_accepted_total`,
      `nod_permits_rejected_total`, `nod_permits_executed_total`,
      `nod_permits_failed_total`, `nod_rollout_resumes_total`,
      `nod_rollout_resets_total` and the `nod_build_*_total` build counters
      plus `nod_build_active_leases`, `nod_build_active_steps`,
      `nod_build_queue_depth`, `nod_build_active_slots` and
      `nod_build_total_slots` gauges
    And `store_distribution` is exposed in the JSON snapshot/`daemon_metrics`
      metrics object but is not currently Prometheus-rendered
    And the permit/rollout/build metrics match the JSON snapshot and
      `--format json`/`--json` envelope values

  Scenario: JSON format returns the daemon_metrics envelope
    When `nod daemon metrics --format json` runs
    Then stdout is one success envelope with operation `daemon_metrics`
    And the global `--json` flag also emits that envelope

  Scenario: no metrics listener is opened
    Given the daemon runs
    Then metrics are served only through the daemon client transport
    And no metrics TCP listener is created (the only opt-in inbound listener in
      nod is the separate HTTP cache frontend, `[cache.http]`, ADR-072)
```

---

## Feature: Dashboard daemon panel

```gherkin
@observability @dashboard @adr-053
Feature: The dashboard shows local daemon runtime state and recent events

  Scenario: Tab cycles through four panes
    Given the dashboard is on Matrix
    When Tab is pressed repeatedly
    Then the active pane cycles Matrix -> Details -> Logs -> Daemon -> Matrix

  Scenario: the daemon panel shows the runtime snapshot and recent events
    Given the local daemon answers status and events
    When the Daemon pane renders
    Then it shows lifecycle, paused and activity
    And it shows next sweep and next gate deadlines
    And it shows cycle, host, provider, gate, event, last-cycle and uptime metrics
    And it lists provider state and the last cycle summary
    And it shows up to six recent events newest first

  Scenario: the daemon panel degrades when no daemon is running
    Given the local daemon socket is missing or times out
    When the Daemon pane renders
    Then it shows `Daemon not running` and the diagnostic
    And the rest of the dashboard remains usable

  Scenario: refresh uses bounded timeouts
    Given the dashboard loop refreshes the daemon about once per second
    Then status and events reads use 500 ms timeouts
    And the last eight journal records are requested
```

---

## Feature: Event notification hook

```gherkin
@observability @notify @adr-053
Feature: The daemon forwards event records to an asynchronous command hook

  Scenario: each event record is written as one JSON line to stdin
    Given the daemon starts with `--event-notify COMMAND`
    When events are emitted
    Then the command is invoked through `sh -c`
    And it receives one serialized EventRecord per line on stdin
    And hook stdout and stderr are discarded

  Scenario: the hook is isolated from the daemon
    Given the hook exits non-zero, cannot start or times out
    Then the failure is logged
    And the daemon keeps running

  Scenario: delivery is bounded
    Given more than 256 records are queued while the hook is slow
    Then records beyond the queue capacity are dropped with a warning
    And the event bus never blocks on the hook

  Scenario: shutdown drains queued notifications briefly
    When the daemon shuts down
    Then the queue is closed and the worker is awaited for up to two seconds
    And a timeout is logged without failing shutdown

  Scenario: the module renders the hook option
    Given `options.nod.daemon.eventNotify = "/path/to/hook"`
    When the module renders `nod-daemon`
    Then `ExecStart` contains `--event-notify /path/to/hook`
```
