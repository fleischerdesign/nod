# nod — Daemon Runtime and Control Protocol Specification

> Gherkin feature specification for ADR-048
> (`../adr/048-daemon-runtime-and-control-protocol.md`), the lock and
> ownership parts of ADR-050
> (`../adr/050-fleet-ownership-and-deployment-locks.md`), and the optional
> worker/runtime model of ADR-075 (`../adr/075-unified-runtime-optional-gitops-workers.md`).
> Scenarios are observable against an in-process runtime with mock ports and a
> temporary socket; no real Nix/systemd/network is required unless stated.

---

## Feature: Runtime startup and status snapshot

```gherkin
@daemon @runtime @snapshot @adr-048
Feature: The daemon runtime starts in order and exposes a snapshot

  Scenario: startup follows the fixed order
    Given valid daemon options
    When the daemon starts
    Then it validates options before acquiring the runtime lock
    And it acquires `shared/runtime.lock` for every daemon
    And it acquires `shared/sync.lock` only when a GitOps worker is enabled
    And it binds the UDS and serves control with lifecycle `starting`
    And for a GitOps worker it runs the ownership preflight before the local
      self-check
    And it runs the local self-check before loading integrations
    And it loads integrations only when the integration reconciliation loop is
      enabled
    And it requires the node identity/optional enrollment/revocation config
      to initialize security and transports before serving
    And it starts configured transports, core store-path distribution (when
      `[store.serve].enabled` or a store capability is enabled; startup
      reloads `published.json` and periodic maintenance at
      `[store.staging].cleanup_interval_secs` runs non-destructive dead-pid/
      TTL cleanup and publication reconciliation), artifacts, cache and node
      protocol
    And it sets lifecycle `running` and emits `daemon_started`
    And it enters the event loop
    And a runtime-only daemon needs no flake path and skips GitOps lock,
      ownership preflight, self-check, gate and sweep scheduling

  Scenario: integration-only daemon runs without GitOps
    Given `[integrations].reconcile = true` or `--reconcile-integrations` with a
      flake/config path
    And no GitOps scope
    When the daemon starts
    Then no GitOps lock/ownership preflight/self-check runs
    And integration entries are loaded and scheduled
    And control `trigger` starts an integration pass
    And control `trigger` with no worker returns `invalid_input`

  Scenario: a refused ownership preflight aborts startup cleanly
    Given the ownership preflight refuses the runtime scope
    When the daemon starts
    Then startup returns a refused error
    And `daemon_stopped` is emitted and `daemon_started` is not
    And the socket is removed and the lock released

  Scenario: the status snapshot carries the runtime identity and schedule
    Given a running GitOps daemon
    When `status` is requested
    Then the snapshot has `schema_version`
    And it has `instance_id`, `pid`, `version` and `started_at`
    And `lifecycle` is `running`
    And `paused` is false
    And `activity` is `idle`
    And `schedule` has `interval_secs` and `gate_interval_secs`
    And `integrations` lists each configured integration with `integration`, `order`,
      `apply`, `interval_secs`, `next_run_at`, `failures` and `last_outcome`
    And `scope` has `targets`, `all`, `tag` and `role`
    And `workers` reports `gitops`, `integrations`, `pull` and `build` booleans
    And `metrics` has cycle, host, integration, gate, event, permit, rollout and
      build counters, `store_distribution` pull/serve/staging/export
      counters/gauges and uptime
    And it has `repo`, `branch`, `flake_path`, optional `rollout` summary,
      optional `pull` worker snapshot, optional `build` worker/campaign
      snapshot and `state_dir`
    And `node_descriptor` carries the secret-free node id, labels/tags/roles,
      protocol versions, effective capabilities, limits and transport
      readiness (Iroh ticket/relay state, optional TLS fallback)

  Scenario: runtime-only snapshot omits GitOps fields
    Given a running runtime-only daemon started without a flake path
    When `status` is requested
    Then `schedule`, `scope`, `repo`, `branch`, `flake_path`, `last_cycle`,
      `last_gate` and `rollout` are null/absent (and `pull`/`build` are absent
      unless their workers are configured; a builder node may run the build
      worker without GitOps scope)
    And `workers` reports only the configured workers

  Scenario: snapshot deadlines are wall-clock timestamps
    Given the runtime schedules the next sweep using a monotonic instant
    When the snapshot is read
    Then `next_sweep_at` and `next_gate_at` are wall-clock timestamps
    And `next_sweep_at` is not a raw monotonic value

  Scenario: status reads do not block an activity
    Given a sweep activity is running
    When `status` is requested
    Then the snapshot reports activity `sweep` with its `started_at`,
      `trigger` and host progress
    And the status request returns while the sweep continues

  Scenario: the gate still runs while paused
    Given the daemon is paused
    And the gate cadence is enabled
    When the gate interval elapses
    Then the gate observes the remote head
    And no sweep starts because the daemon is paused

  Scenario: a gate head change marks a sweep due
    Given the gate observes a head different from its previous observation
    When the observation is processed
    Then `gate_head_changed` is emitted with previous and new head
    And the next sweep is due
    And the gate does not replace the configured sweep cadence
```

---

## Feature: Event journal, reading and cursors

```gherkin
@daemon @events @journal @adr-048
Feature: Events are recorded in a durable cursor-addressed journal

  Scenario: each daemon instance numbers events monotonically
    Given a daemon with instance id `I`
    When it emits its first event
    Then the `EventRecord` has `instance_id` `I`, `seq` 1 and an RFC 3339 `at`
    And the next event has `seq` 2

  Scenario: events are written as JSONL to the shared state directory
    Given a daemon with state directory `S`
    When events are emitted
    Then `S/shared/events.jsonl` contains one JSON `EventRecord` per line
    And private state (node key, identity, audit, approvals, agents,
      authority, platform policy, journal) lives under `S/private` (0700)
    And old pre-layout files at `S/` are rejected at startup

  Scenario: reading after a cursor returns later records only
    Given records with seq 1, 2 and 3 in the journal
    When `events.read` is called with `after` cursor `I:1`
    Then the returned records are seq 2 and 3 in journal order
    And `next_cursor` is `I:3`

  Scenario: reading without a cursor and with tail returns the last N records
    Given 150 records in the journal
    When `events.read` is called with `tail` 100
    Then 100 records are returned
    And `truncated` is true
    And the records are the last 100 in order

  Scenario: reading with after and tail together is rejected
    Given `events.read` input contains both `after` and `tail`
    When the request is validated
    Then the error kind is `invalid_input`
    And no journal read occurs

  Scenario: daemon_events input target defaults to local
    Given a `daemon_events` input without `target`
    When the input is deserialized
    Then `target` defaults to `{ "host": null, "socket": null }`
    And the operation targets the local default socket

  Scenario: limit defaults and caps the page
    Given `events.read` is called without `limit`
    Then the page limit is 100
    Given `events.read` is called with `limit` 5000
    Then the request is rejected or capped at the maximum 1000

  Scenario: an unknown or rotated cursor is cursor_expired
    Given a cursor naming a record no longer in the journal or its archives
    When `events.read` is called with that cursor
    Then the error code is `daemon.cursor_expired`
    And the error kind is `not_found`
    And the error is not retryable
    And the exit code is 2
    And the error details contain `earliest_cursor` and/or `latest_cursor`

  Scenario: journal rotation keeps bounded archives
    Given `events.jsonl` would exceed 8 MiB
    When a new record is appended
    Then the current file rotates to `events.jsonl.1`
    And existing archives shift up to `events.jsonl.3`
    And no archive beyond `.3` is kept

  Scenario: reads merge archives oldest to newest
    Given archives `.3`, `.2`, `.1` and the current `events.jsonl`
    When `events.read` reads the full history
    Then records are returned from `.3` to `.2` to `.1` to current
    And record order within each file is preserved
```

---

## Feature: Event following

```gherkin
@daemon @events @follow @adr-048
Feature: A follow subscription delivers live events without gaps or duplicates

  Scenario: follow returns a subscription id
    When `events.follow` is called
    Then the result is `{ "subscription_id": "<id>" }`

  Scenario: follow subscribes before replaying the journal
    Given a cursor `I:2` and a live event arrives while the journal is replayed
    When `events.follow` is called with `after` cursor `I:2`
    Then the subscription is registered before replay
    And journal records after `I:2` are delivered
    And the live event is delivered once
    And records are deduplicated by `(instance_id, seq)`

  Scenario: live events arrive as notifications
    Given an active subscription
    When the daemon emits an event
    Then the client receives `events.event` with `subscription_id` and `record`

  Scenario: a lagging subscription is closed with reason lagged
    Given the broadcast buffer overflows for a subscription
    When the subscriber falls behind
    Then the server sends `events.closed` with `subscription_id` and reason `lagged`
    And no further event notifications are sent to that subscription

  Scenario: a lagged stream close maps to daemon.subscription_lagged as an error
    Given a follow stream closes with reason `lagged`
    When the close reason is represented as an error
    Then the error code is `daemon.subscription_lagged`
    And the error kind is `unavailable`
    And the error is retryable
    And the exit code is 4

  Scenario: follow is a CLI-only streaming mode
    Given the catalog entry `daemon_events`
    Then its `streaming_events` is false
    And the CLI-only streaming mode is `nod daemon events --follow --json-stream`
    And MCP never follows the event stream

  Scenario: follow rejects incompatible flags
    When `nod daemon events --follow --json` is invoked
    Then the command fails with `invalid_input`
    And the exit code is 2
    When `nod daemon events --follow --tail 10` is invoked
    Then the command fails with `invalid_input`
    And the exit code is 2
    When `nod daemon events --follow --limit 10` is invoked
    Then the command fails with `invalid_input`
    And the exit code is 2

  Scenario: follow with --json-stream emits events and exits 0 on shutdown without a result line
    Given a daemon emits an event and then shuts down
    When `nod daemon events --follow --json-stream` runs
    Then event lines on stdout are `{"type":"event","record":<EventRecord>}`
    And the process exits 0 after the shutdown close
    And no final result line is emitted

  Scenario: follow with --json-stream emits a result error on lagged
    Given the subscription closes with reason `lagged`
    When `nod daemon events --follow --json-stream` runs
    Then a final `result` line is an error envelope with code `daemon.subscription_lagged`
    And the error kind is `unavailable`
    And the error is retryable
    And the process exits 4

  Scenario: shutdown closes subscriptions with reason shutdown
    Given an active follow subscription
    When the daemon drains and stops
    Then the server sends `events.closed` with reason `shutdown`

  Scenario: unsubscribe stops notifications
    Given an active follow subscription
    When `events.unsubscribe` is called with its `subscription_id`
    Then the result is `{}`
    And no further notifications are sent for that subscription
```

---

## Feature: Trigger, queuing and coalescing

```gherkin
@daemon @trigger @adr-048
Feature: Manual triggers start or queue exactly one sweep

  Scenario: trigger while idle starts a sweep
    Given the daemon is running, idle and not paused
    When `trigger` is called
    Then the result is `{ "outcome": "started" }`
    And a sweep starts with trigger kind `manual`

  Scenario: trigger while an activity runs queues one trigger
    Given a sweep is running
    When `trigger` is called
    Then the result is `{ "outcome": "queued" }`
    And the snapshot has a pending trigger
    And a second `trigger` while still running coalesces into the same pending trigger

  Scenario: a pending trigger starts a sweep after the activity completes
    Given a pending trigger and a running sweep
    When the current sweep completes
    Then a new sweep starts with trigger kind `manual`
    And the pending trigger is cleared

  Scenario: trigger while paused is rejected
    Given the daemon is paused
    When `trigger` is called
    Then the error code is `daemon.paused`
    And the error kind is `refused`
    And the pending trigger is unchanged

  Scenario: trigger while draining is rejected
    Given the daemon is draining
    When `trigger` is called
    Then the error code is `daemon.draining`
    And the error kind is `refused`

  Scenario: trigger while starting is rejected
    Given the daemon is in lifecycle `starting`
    When `trigger` is called
    Then the error code is `daemon.starting`
    And the error kind is `unavailable`
    And the error is retryable
```

---

## Feature: Pause and resume

```gherkin
@daemon @pause @resume @adr-048
Feature: Pause stops new work without interrupting the active activity

  Scenario: pause while idle prevents new sweeps and integration runs
    Given the daemon is idle
    When `pause` is called
    Then the result is `{ "paused": true }`
    And `daemon_paused` is emitted
    And the snapshot has `paused` true

  Scenario: pause during an activity lets the activity finish
    Given a sweep is running
    When `pause` is called
    Then the sweep continues to completion
    And no new sweep starts afterwards

  Scenario: pause is idempotent
    Given the daemon is paused
    When `pause` is called again
    Then the result is `{ "paused": true }`
    And no error is returned

  Scenario: a pending trigger remains pending while paused
    Given a trigger is queued and the daemon is paused
    When the current activity completes
    Then no sweep starts
    And the pending trigger remains in the snapshot

  Scenario: resume reevaluates due work immediately
    Given the daemon is paused with a due sweep and a backoff that has expired
    When `resume` is called
    Then the result is `{ "paused": false }`
    And `daemon_resumed` is emitted
    And the due sweep starts
    And a due integration run starts

  Scenario: resume respects backoff
    Given the daemon is paused and a sweep backoff is still active
    When `resume` is called
    Then no sweep starts before the backoff expires

  Scenario: pause and resume are rejected while draining
    Given the daemon is draining
    When `pause` or `resume` is called
    Then the error code is `daemon.draining`
    And the error kind is `refused`

  Scenario: pause is runtime-only and not persisted
    Given a paused daemon
    When the daemon restarts
    Then the new runtime is not paused
```

---

## Feature: Reload and SIGHUP

```gherkin
@daemon @reload @sighup @adr-048
Feature: Reload applies integration and declaration changes, deferred on SIGHUP

  Scenario: control reload while idle succeeds
    Given the daemon is idle
    When `reload` is called
    Then integrations and the fleet declaration are reloaded
    And the result is `{ "integrations": N }`
    And `daemon_reloaded` is emitted with the integration count

  Scenario: control reload while busy fails
    Given an activity is running
    When `reload` is called
    Then the error code is `daemon.busy`
    And the error details name the current activity
    And the error is retryable

  Scenario: SIGHUP while idle reloads immediately
    Given the daemon is idle
    When SIGHUP arrives
    Then the reload runs immediately
    And the outcome is emitted as an event

  Scenario: SIGHUP while busy is deferred
    Given an activity is running
    When SIGHUP arrives
    Then `reload_pending` is remembered
    And the activity finishes normally
    When the activity completes and the loop is idle
    Then the reload runs
    And the outcome is emitted

  Scenario: a failed reload is observable and keeps last-known-good policy
    Given a reload fails
    Then the failure is logged and emitted as `daemon_reload_failed`
    And the daemon keeps running with the previous configuration and policy
    And an invalid/replayed/expired platform policy layer also fails closed
      without swapping the live policy slot

  Scenario: reload recomposes policy atomically
    Given system/local policy or a signed platform policy layer changes
    When control reload or SIGHUP applies while idle
    Then the complete policy set is verified before the live slot is swapped
    And operations after the reload evaluate the new policy
    And a daemon sweep that the new policy denies defers with
      `cycle_deferred`
```

---

## Feature: Drain, SIGTERM and SIGINT

```gherkin
@daemon @drain @shutdown @adr-048 @adr-087
Feature: Drain finishes the active activity; SIGTERM/SIGINT performs bounded service shutdown

  Scenario: drain while idle stops immediately
    Given the daemon is idle
    When `drain` is called
    Then `daemon_draining` is emitted
    And `daemon_stopped` is emitted
    And the journal is flushed
    And the socket is removed
    And the lock is released
    And the process exits 0

  Scenario: drain waits for the active activity
    Given a sweep is running
    When `drain` is called
    Then the sweep completes
    And no new activity starts
    And `daemon_stopped` is emitted afterwards
    And the process exits 0

  Scenario: drain is idempotent
    Given the daemon is already draining
    When `drain` is called again
    Then the result is `{ "draining": true }`
    And no error is returned

  Scenario: drain rejects control that starts work
    Given the daemon is draining
    When `trigger` or `reload` is called
    Then the error code is `daemon.draining`
    And the error kind is `refused`

  Scenario: status and events remain served while draining
    Given the daemon is draining and an activity is finishing
    When `status` or `events.read` is requested
    Then the request is served
    And the snapshot lifecycle is `draining`

  Scenario: drain control still waits for the active activity
    Given a blocked active activity
    When `nod daemon drain` is requested
    Then the daemon stays draining without a deadline
    And the activity is not aborted
    And after the activity completes `daemon_stopped` is emitted and the daemon exits 0

  Scenario: SIGTERM or SIGINT waits a bounded grace then aborts the active activity
    Given a blocked active activity (for example a sweep awaiting a detached activation)
    When SIGTERM or SIGINT arrives
    Then `daemon_draining` is emitted and no new activity starts
    And the daemon waits at most the 5-second service shutdown grace for the activity
    And at the deadline the active activity task is aborted/reset to idle without
      writing a failed rollout or triggering rollback
    And `daemon_stopped` is emitted and flushed, workers, protocol server,
      artifacts/cache/store-path runtimes and transports shut down, event
      subscribers close, the local socket is removed and runtime/GitOps locks
      are released
    And the process exits 0
    And a detached activation unit continues independently and the restarted
      daemon reconciles it from persisted rollout/activation state

  Scenario: service shutdown while idle exits without waiting for the grace
    Given the daemon is idle
    When SIGTERM or SIGINT arrives
    Then `daemon_draining` and `daemon_stopped` are emitted, cleanup runs and the process exits 0

  Scenario: service shutdown during a blocked startup is bounded
    Given startup is blocked and no activity has started
    When SIGTERM or SIGINT arrives with the grace deadline
    Then the startup task is aborted at the deadline, `daemon_stopped` is flushed and the process exits 0
```

---

## Feature: Control transport, handshake and errors

```gherkin
@control @jsonrpc @adr-048
Feature: The UDS speaks newline-delimited JSON-RPC 2.0

  Scenario: initialize is required first
    Given a new connection
    When the client sends `status` before `initialize`
    Then the server returns error code `daemon.protocol_error`

  Scenario: initialize negotiates protocol version 1
    When the client sends `initialize` with `protocol_version` 1 and a client name/version
    Then the result has `protocol_version` 1
    And it has `server_version`, `instance_id` and `methods`
    And `methods` lists status, events.read, events.follow, events.unsubscribe,
      trigger, pause, resume, reload, drain, ping, auth.resolve, agent.add,
      agent.list, agent.revoke, agent.rotate, approval.create,
      approval.request, approval.list, approval.consume, audit.record,
      audit.list, audit.verify, audit.info and capability.execute

  Scenario: a repeated initialize is a protocol error
    Given the connection is already initialized
    When the client sends `initialize` again
    Then the error code is `daemon.protocol_error`
    And the error kind is `protocol`

  Scenario: ping returns an empty object
    Given the connection is initialized
    When the client calls `ping`
    Then the result is `{}`
    And no daemon state changes

  Scenario: status snapshot carries private/shared state layout
    Given a daemon state directory `S`
    Then `S` is `0750`, `S/private` is `0700` (`0600` files for node key,
      identity state, approvals, agents, journal, signed audit/key/head,
      authority state, platform policy, `pull-permits.json` schema v2 and
      builder `build/state.json` schema v2)
    And `S/audit.pub` is `0644`
    And `S/shared` is `2770` with `0660` files (`state.json` schema v3 with
      bounded `verified_history`, `gitops-rollout.json` schema v3 with
      integration node states (schema 2 loads and migrates on save),
      `sync.lock`, `runtime.lock`, `events.jsonl`, `integrations/` (ownership,
      plan, lock and `<name>.revisions.json` verified declaration history schema
      v1 bounded to 20; legacy `shared/providers/` read/migrated),
      `coordinator-state.json`, generic
      `artifacts/`, core `store/{staging,tmp,leases,roots,locks,published.json}`
      (staging includes `.lock` and owner/pid/expiry/needs/touched operation
      records; locks include `root-*`/`path-*`/`published.lock`; leases are
      pid-labeled; cleanup is non-destructive by dead pid/TTL per
      `staging.ttl_secs`/`cleanup.*_ttl_secs`),
      `build-artifacts/{graphs,blobs}`, `build-campaigns/<campaign-id>.{json,lock}`
      schema v2 and `cache/` schema v2)
    And legacy root-level state/layout files and old cache formats are
      rejected at startup

  Scenario: a protocol version mismatch is rejected
    When the client sends `initialize` with `protocol_version` 2
    Then the error code is `daemon.version_mismatch`
    And the error kind is `protocol`

  Scenario: malformed JSON is a parse error
    When the client sends a line that is not valid JSON
    Then the server returns a standard JSON-RPC parse error
    And the connection remains framed by newlines

  Scenario: an unknown method is method-not-found
    Given the connection is initialized
    When the client calls `events.delete`
    Then the server returns a standard JSON-RPC method-not-found error

  Scenario: invalid params use standard invalid-params errors
    Given the connection is initialized
    When `events.read` receives wrong parameter types
    Then the server returns a standard JSON-RPC invalid-params error

  Scenario: application and control errors use -32000 with ErrorBody
    Given the connection is initialized
    When `reload` fails because an activity is running
    Then the JSON-RPC error code is -32000
    And `error.data` is an `ErrorBody` with code `daemon.busy`

  Scenario: oversized frames are rejected and close the connection
    Given a request line larger than 8 MiB
    When the server reads the frame
    Then the server returns an error and closes the connection

  Scenario: one request per line
    When the client sends two newline-delimited requests
    Then the server processes each independently and replies per request
```

---

## Feature: Socket lifecycle, authorization and stale sockets

```gherkin
@control @socket @auth @adr-048
Feature: The daemon socket is private, peer-authorized and cleaned up

  Scenario: default socket and permissions
    Given no `--socket` flag
    Then the daemon binds `/run/nod/daemon.sock`
    And the socket mode is 0660
    And a missing parent directory is created or supplied by systemd RuntimeDirectory

  Scenario: read-only methods are allowed to socket-permitted peers
    Given a connected peer permitted by the socket permissions
    When it calls `status`, `events.read`, `events.follow` or `ping`
    Then the call is allowed

  Scenario: mutating methods require matching peer authorization
    Given a connected peer that is root or the daemon process UID
    When it calls a mutating method (`trigger`, `pause`, `resume`, `reload`,
      `drain`, agent.*, `approval.request` or `capability.execute`)
    Then the call is allowed
    Given a different UID with a loaded daemon policy allowing the mapped
      capability unscoped
    Then the call is allowed
    Given a different UID without such a policy grant (or with a closed
      window/require_approval)
    Then the error kind is `auth`
    And the error code is `control.unauthorized`

  Scenario: read-only and approval/audit methods follow the socket permissions
    Given a socket-permitted peer
    When it calls status, events.read/follow, auth.resolve, approval.create/
      list/consume, audit.record/list/verify/info or ping
    Then the call is permitted by socket permissions
    And service-level approval/audit validation still applies

  Scenario: a live stale-socket candidate is not removed
    Given a socket path where a live daemon answers
    When a second daemon starts on that path
    Then binding is refused
    And the existing socket is left intact

  Scenario: a dead socket is removed and rebound
    Given a socket file with no live listener
    When the daemon starts on that path
    Then the stale socket is removed and the daemon binds successfully

  Scenario: the socket is removed on clean exit
    Given a running daemon
    When it drains and exits 0
    Then the socket file is removed

  Scenario: a missing socket is daemon-unavailable
    Given no daemon is listening on the target socket
    When a CLI or MCP daemon operation runs
    Then the error code is `daemon.unavailable`
    And the error kind is `unavailable`
    And the exit code is 4
```

---

## Feature: Overlapping daemon scopes

```gherkin
@fleet @ownership @adr-050
Feature: Fleet status warns about overlapping single-writer scopes

  Scenario: equal repo and branch with overlapping scopes warns
    Given two enabled daemons with the same repo and branch
    And their scopes both select host `web-01`
    When `daemon_fleet_status` runs
    Then `warnings` contains a warning naming both hosts

  Scenario: different repos or branches do not warn
    Given two enabled daemons with different repo or branch
    When `daemon_fleet_status` runs
    Then no overlap warning is emitted for them

  Scenario: disjoint scopes on the same repo and branch do not warn
    Given two enabled daemons with the same repo and branch
    And their scopes select disjoint host sets
    When `daemon_fleet_status` runs
    Then no overlap warning is emitted for them
```

---

## Feature: Crash, restart and cursor semantics

```gherkin
@daemon @recovery @adr-048
Feature: A restarted daemon preserves the journal and reports stale cursors

  Scenario: a crash mid-cycle leaves an incomplete journal and in_progress state
    Given a daemon crashes after starting a cycle and before `cycle_finished`
    When a new daemon starts
    Then the new daemon has a new `instance_id`
    And the journal still contains the previous instance's records
    And `S/shared/state.json` still has `in_progress`
    And the new run performs a drift check instead of assuming success

  Scenario: a cursor from a previous instance replays from the journal
    Given records from old instance `I1` remain in the journal or archives
    When a client reads with cursor `I1:3`
    Then records after `I1:3` are returned in journal order

  Scenario: a cursor from a previous instance can expire
    Given the records for old instance `I1` were rotated out
    When a client reads with cursor `I1:3`
    Then the error code is `daemon.cursor_expired`
    And the error details include the available cursor bounds

  Scenario: state.json is internal and deleting it is safe
    Given `state.json` is deleted
    When the daemon starts
    Then it does not read the public observation contract from `state.json`
    And it costs one drift check to rebuild state
    And events and snapshot remain the public observation contract
```

---

## Feature: Deployment lock contention and health verification

```gherkin
@lock @health @adr-050
Feature: Per-host deployment locks serialize activation and protect health verdicts

  Scenario: a concurrent deployment on the same host fails busy
    Given a deployment holds `/run/nod/deploy.lock` on host `web-01`
    When a second deployment targets `web-01`
    Then it fails with `NodError::Busy`
    And the error code is `host.busy`
    And the error kind is `busy`
    And the error is retryable
    And the exit code is 4

  Scenario: the target deployer maps lock exit 75 to busy
    Given the local activation wrapper exits with status 75 from `flock -n -E 75`
    When the deployer classifies the result
    Then it returns `NodError::Busy` with code `host.busy`

  Scenario: health verification during a deployment is unverified
    Given another process holds `/run/nod/deploy.lock` on the host
    When health verification acquires the lock non-blocking
    Then the lock is busy
    And the verdict is `HealthVerdict::Unverified("deployment in progress")`
    And it is not `Healthy` or `Degraded`
    And no rollback is triggered from that verdict

  Scenario: manual and daemon deployments serialize per host
    Given a daemon sweep is activating host `web-01`
    When an operator runs `nod switch web-01`
    Then the manual switch fails with `host.busy` rather than interleaving

  Scenario: the runtime lock and GitOps writer lock admit distinct writers
    Given a runtime-only daemon holds `shared/runtime.lock`
    When `nod sync --once` acquires `shared/sync.lock`
    Then the one-shot sync runs
    Given a second daemon runtime starts on the same state dir/identity/socket
    Then it refuses to start (runtime lock)
    Given a GitOps worker holds `shared/sync.lock`
    When a one-shot apply/sync or second GitOps worker tries to acquire it
    Then it refuses to write until released
```

---

## Feature: Target pull-permit worker

```gherkin
@daemon @pull @adr-048
Feature: A pull-only runtime runs the permit worker without GitOps scope

  Scenario: pull-only daemon starts and exposes status
    Given `[gitops.pull] enabled = true`, `[authority]` and required capabilities
    And no GitOps scope
    When the daemon starts
    Then it runs without flake path, sync lock or ownership preflight
    And `workers.pull` is true while `workers.gitops` is false
    And the snapshot `pull` carries the private queue status, latest result and
      processed count
    And the worker executes queued permits through the local capability handler
      and emits `gitops_permit_executed` plus audit entries

  Scenario: daemon metrics and events reflect permit and rollout activity
    When `gitops_permit_sent`, `gitops_permit_accepted`,
      `gitops_permit_rejected`, `gitops_permit_executed`, `rollout_resumed`
      or `rollout_reset` are emitted
    Then the runtime snapshot metrics update the matching permit/rollout
      counters and event count

  Scenario: builder/coordinator workers run without GitOps scope
    Given configured `[build].adapters` and a builder node with `build.execute`
    When the daemon starts
    Then `workers.build` is true
    And no GitOps scope, flake path, sync lock or ownership preflight is needed
    And `build` status exposes the builder worker snapshot and latest campaign
      summary when campaigns exist
    And build lifecycle events (`build_plan_previewed`, `build_plan_fallback`,
      `build_campaign_*`, `build_lease_*`, `build_step_*`,
      `build_verification_failed`, `build_policy_denied`, `build_revoked`)
      update the build counters/gauges and event journal
```

---

## Feature: NixOS daemon module

```gherkin
@module @adr-050
Feature: options.nod.daemon renders the runtime unit and node.gitops config

  Scenario: package is the only required daemon option
    Given `options.nod.daemon.enable` is true
    When `options.nod.daemon.package` is null
    Then evaluation fails with an assertion naming `package`
    And a runtime-only daemon needs no flake path, GitOps scope or declarations

  Scenario: GitOps scope and integration loop validate their paths
    Given `options.nod.node.gitops` declares a scope
    When neither `node.gitops.flakePath` nor `daemon.flakePath` is set
    Then evaluation fails with an assertion naming the missing flake path
    Given `options.nod.node.integrations.reconcile` is true
    When neither `daemon.flakePath` nor `daemon.configFile` is set
    Then evaluation fails with an assertion
    Given `gitops.pull.enabled` is true without `node.authority`
    Then evaluation fails with an assertion

  Scenario: StateDirectory is derived from stateDir under /var/lib
    Given `options.nod.daemon.stateDir` is `/var/lib/nod`
    When the unit is rendered
    Then `StateDirectory` is `nod`
    Given `options.nod.daemon.stateDir` is `/srv/nod`
    When the unit is rendered
    Then `StateDirectory` is omitted

  Scenario: environmentFiles accepts paths and strings
    Given `options.nod.daemon.environmentFiles` contains a path and a string
    When the unit is rendered
    Then both are rendered as `EnvironmentFile` entries

  Scenario: WorkingDirectory is set when flakePath is non-null
    Given `options.nod.daemon.flakePath` is `/srv/fleet`
    When the unit is rendered
    Then `WorkingDirectory` is `/srv/fleet`

  Scenario: endpoint metadata is emitted in config.nod.daemon
    Given `options.nod.daemon` configures enable and socket
    Then `config.nod.daemon` carries enable and socket; GitOps scope lives
      under `options.nod.node.gitops`

  Scenario: options.nod.daemon renders runtime flags including node config
    Given `policyFile`, `eventNotify` and `node` options are configured
    When the unit is rendered
    Then ExecStart contains `--node-config /etc/nod/node.toml`,
      `--socket`, `--state-dir`, `--policy` and `--event-notify`
    And ExecStart contains no GitOps sync/selection flags
    And the rendered node config appends `desired.gitops` when
      `options.nod.node.gitops` is set
    And the module installs `/etc/nod/node.toml` (0644) from the strict node
      config schema and `/etc/nod/policy.toml` when policyFile differs
    And state dirs tmpfiles are `0750`/`0700`/`2770` and UMask is `0007`

  Scenario: the service path includes the runtime tools
    When the unit is rendered
    Then its path includes bash, coreutils, gawk, git and nix (no SSH package)
```
