# nod — Daemon Runtime and Control Protocol Specification

> Gherkin feature specification for ADR-048
> (`../adr/048-daemon-runtime-and-control-protocol.md`) and the lock and
> ownership parts of ADR-050
> (`../adr/050-fleet-ownership-and-deployment-locks.md`). Scenarios are
> observable against an in-process runtime with mock ports and a temporary
> socket; no real Nix/SSH/systemd is required unless stated.

---

## Feature: Runtime startup and status snapshot

```gherkin
@daemon @runtime @snapshot @adr-048
Feature: The daemon runtime starts in order and exposes a snapshot

  Scenario: startup follows the fixed order
    Given valid daemon options
    When the daemon starts
    Then it validates options before acquiring the sync lock
    And it acquires the sync lock before binding the UDS
    And it binds the UDS and serves control with lifecycle `starting`
    And it runs the ownership preflight before the local self-check
    And it runs the local self-check before loading providers
    And it sets lifecycle `running` and emits `daemon_started`
    And it enters the event loop

  Scenario: a refused ownership preflight aborts startup cleanly
    Given the ownership preflight refuses the runtime scope
    When the daemon starts
    Then startup returns a refused error
    And `daemon_stopped` is emitted and `daemon_started` is not
    And the socket is removed and the lock released

  Scenario: the status snapshot carries the runtime identity and schedule
    Given a running daemon
    When `status` is requested
    Then the snapshot has `schema_version`
    And it has `instance_id`, `pid`, `version` and `started_at`
    And `lifecycle` is `running`
    And `paused` is false
    And `activity` is `idle`
    And `schedule` has `interval_secs` and `gate_interval_secs`
    And `providers` lists each configured provider with `name`, `order`,
      `apply`, `interval_secs`, `next_run_at` and `failures`
    And `scope` has `targets`, `all`, `tag` and `role`
    And `metrics` has cycle, host, provider, gate, event and uptime counters
    And it has `repo`, `branch`, `flake_path` and `state_dir`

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

  Scenario: events are written as JSONL to the state directory
    Given a daemon with state directory `S`
    When events are emitted
    Then `S/events.jsonl` contains one JSON `EventRecord` per line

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

  Scenario: pause while idle prevents new sweeps and provider runs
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
    And a due provider run starts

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
Feature: Reload applies provider and declaration changes, deferred on SIGHUP

  Scenario: control reload while idle succeeds
    Given the daemon is idle
    When `reload` is called
    Then providers and the fleet declaration are reloaded
    And the result is `{ "providers": N }`
    And `daemon_reloaded` is emitted with the provider count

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

  Scenario: a failed reload is observable
    Given a reload fails
    Then the failure is logged and emitted as `daemon_reload_failed`
    And the daemon keeps running with the previous configuration
```

---

## Feature: Drain, SIGTERM and SIGINT

```gherkin
@daemon @drain @shutdown @adr-048
Feature: Drain finishes the active activity and exits cleanly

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

  Scenario: SIGTERM and SIGINT behave like drain
    Given a running activity
    When SIGTERM or SIGINT arrives
    Then the activity completes before exit
    And the daemon exits 0 after `daemon_stopped`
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
      trigger, pause, resume, reload, drain and ping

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

  Scenario: mutating methods require matching peer UID
    Given a connected peer whose UID equals the daemon process UID
    When it calls `trigger`, `pause`, `resume`, `reload` or `drain`
    Then the call is allowed

  Scenario: a different UID is unauthorized for mutating methods
    Given a connected peer whose UID differs from the daemon process UID
    When it calls `trigger`
    Then the error kind is `auth`
    And the error code is `control.unauthorized`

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

## Feature: SSH bridge and fleet queries

```gherkin
@control @ssh @fleet @adr-048
Feature: Remote daemon control travels through the SSH bridge

  Scenario: the hidden bridge relays bytes
    Given `nod daemon bridge --socket PATH` runs on a host
    When bytes arrive on stdin
    Then they are relayed to the local UDS byte-for-byte
    And bytes from the UDS are relayed to stdout byte-for-byte

  Scenario: --host uses the resolved SSH profile
    Given `nod daemon status --host web-01`
    When the command runs
    Then the host's `SshProfile` is resolved from fleet configuration
    And `ssh ... nod daemon bridge --socket PATH` is spawned with piped stdio
    And the same JSON-RPC handshake and methods are used
    And non-interactive SSH options compatible with the profile apply

  Scenario: local host uses the UDS directly
    When `nod daemon status --host local` or `--host` is omitted
    Then the local UDS is used without spawning SSH

  Scenario: control subcommands use the configured socket when --socket is omitted
    Given a fleet host whose `nod_config.daemon.socket` is `/run/nod/web.sock`
    When `nod daemon status --host web-01` runs without `--socket`
    Then the SSH bridge command uses `/run/nod/web.sock`
    When `nod daemon status --host web-01 --socket /tmp/other.sock` runs
    Then the explicit socket overrides the configured socket

  Scenario: local daemon control defaults to the default socket
    Given no `--host` and no `--socket` are passed
    When a daemon control subcommand runs
    Then the local UDS `/run/nod/daemon.sock` is used

  Scenario: unknown host is not found
    When `nod daemon status --host ghost-01` runs
    Then the error code is `scope.unknown_host`
    And the error kind is `not_found`
    And the exit code is 2

  Scenario: unreachable host is unavailable
    Given the SSH connection to the host fails
    When `nod daemon status --host web-01` runs
    Then the error code is `daemon.unavailable`
    And the error kind is `unavailable`
    And the exit code is 4

  Scenario: --all queries enabled daemons concurrently
    Given inventory hosts whose host `nod_config` has `daemon.enable` true and false
    When `nod daemon status --all` runs
    Then only hosts with `daemon.enable == true` are queried
    And each host is queried on its configured `daemon.socket`
    And queries run concurrently
    And the result lists each queried host with its socket and status result

  Scenario: partial failures remain per-host data
    Given one enabled host is unreachable and another answers
    When `daemon_fleet_status` runs
    Then the unreachable host's error is in its own result entry
    And the reachable host's snapshot is in its own result entry
    And the command exits 0 because the query ran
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
    And `state.json` still has `in_progress`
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

  Scenario: the SSH deployer maps lock exit 75 to busy
    Given the remote wrapper exits with status 75 from `flock -n -E 75`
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

  Scenario: the state-dir PID lock still admits one reconciler per repository
    Given a daemon holds the state-dir PID lock
    When a second daemon starts for the same repository
    Then it refuses to start
```

---

## Feature: NixOS daemon module

```gherkin
@module @adr-050
Feature: options.nod.daemon renders the daemon unit and endpoint metadata

  Scenario: package and flakePath are the only asserted daemon options
    Given `options.nod.daemon.enable` is true
    When `options.nod.daemon.package` is null
    Then evaluation fails with an assertion naming `package`
    When `options.nod.daemon.flakePath` is null
    Then evaluation fails with an assertion naming `flakePath`
    And no other daemon option is asserted by the module

  Scenario: explicit scope is validated by the daemon runtime
    Given `options.nod.daemon.enable` is true with no target scope configured
    When the daemon runtime resolves its target scope
    Then it fails with a configuration error
    And it does not deploy the whole fleet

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
    Given `options.nod.daemon` configures enable, socket, targets, all, tag and role
    Then `config.nod.daemon` carries enable, socket, targets, all, tag and role

  Scenario: governance, canary and notify options render flags
    Given `policyFile`, `eventNotify`, `canaryHoldSecs` and `requireCanaryHealthy`
    When the unit is rendered
    Then ExecStart contains `--policy`, `--event-notify`, `--canary-hold-secs`
      and `--require-canary-healthy` with the configured values

  Scenario: the service path includes the runtime tools
    When the unit is rendered
    Then its path includes bash, coreutils, gawk, git, nix and openssh
```

---

## Feature: Metrics, ownership and event notify

```gherkin
@daemon @metrics @ownership @adr-053 @adr-052
Feature: Daemon metrics, declared ownership and event notify are exposed

  Scenario: daemon metrics returns runtime counters
    When `nod daemon metrics --json` runs
    Then stdout is an envelope with operation `daemon_metrics`
    And `data.metrics` contains the snapshot counters

  Scenario: Prometheus output renders counters and gauges
    When `nod daemon metrics --format prometheus` runs
    Then stdout contains `nod_*_total` counters
    And `nod_last_cycle_duration_ms` and `nod_uptime_seconds` gauges

  Scenario: daemon ownership reports declarations and conflicts
    When `nod daemon ownership --json` runs
    Then stdout is an envelope with operation `daemon_ownership`
    And `data.daemons` is sorted by host and `data.conflicts` lists pairwise overlaps

  Scenario: event notify receives serialized records
    Given `--event-notify` is configured
    When daemon events are emitted
    Then each record is written as one JSON line to the hook's stdin
    And hook failures are logged without stopping the daemon

  Scenario: policy deferral emits cycle_deferred
    Given a daemon policy defers a sweep or provider run
    Then `cycle_deferred` is emitted with reason and optional until
```

---

## Feature: Provider runtime state

```gherkin
@daemon @provider @adr-048
Feature: Provider schedules and outcomes are visible in the snapshot and events

  Scenario: provider runs emit start and finish events
    Given a provider run starts
    When it completes with outcome `applied`
    Then `provider_started` is emitted with the provider name
    And `provider_finished` is emitted with outcome `applied` and optional detail

  Scenario: a provider rate limit or backoff is reflected
    Given a provider reports a rate limit
    When the runtime records the outcome
    Then the snapshot provider entry records the failure and next run time
    And the provider is deferred until its backoff elapses

  Scenario: a provider lock deferral is visible
    Given a provider cannot acquire its lock
    When its run is skipped
    Then `provider_finished` reports outcome `deferred`
    And the snapshot reflects the deferred state
```
