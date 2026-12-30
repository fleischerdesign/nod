# nod — Machine Interface Specification

> Gherkin feature specification for ADR-047
> (`../adr/047-machine-interface-contract.md`): the capability catalog, JSON
> envelope, error taxonomy, exit codes, stdout/stderr discipline, global
> output flags, schema snapshots, signed audit v5 and offline sync status.
> Scenarios are observable against the operation functions and mock adapters;
> no real Nix/network is required. Governance/signed-audit details live in
> `governance-policy.spec.md`, `policy-composition-and-reload.spec.md`,
> `approvals-and-state-layout.spec.md` and `signed-audit-chain.spec.md`.

---

## Feature: Success and error envelopes

```gherkin
@contract @envelope @adr-047
Feature: Every machine-facing operation returns one envelope shape

  Scenario: a successful operation returns the success envelope
    Given the operation `fleet_status` succeeds with data `{ "hosts": [] }`
    When the result is serialized for `--json`
    Then stdout is exactly one JSON object
    And it has `schema_version` 1
    And it has `ok` true
    And it has `operation` "fleet_status"
    And it has `data` `{ "hosts": [] }`
    And it has no `error` member

  Scenario: a failed operation returns the error envelope
    Given the operation `deploy_apply` fails with `NodError::Deployment`
    When the result is serialized for `--json`
    Then stdout is exactly one JSON object
    And it has `schema_version` 1
    And it has `ok` false
    And it has `operation` "deploy_apply"
    And it has no `data` member
    And it has `error.kind` "deployment"
    And it has `error.code` "deployment"
    And it has `error.retryable` false

  Scenario: an error body carries optional hint and details
    Given an error raised with hint "run nod status" and details `{ "host": "web-01" }`
    When the error envelope is serialized
    Then `error.hint` is "run nod status"
    And `error.details` is `{ "host": "web-01" }`

  Scenario Outline: NodError variants map to error kinds and retryability
    Given a failure with `<nod_error>`
    When the error is converted to `ErrorBody`
    Then `kind` is `<kind>`
    And `retryable` is `<retryable>`

    Examples:
      | nod_error            | kind          | retryable |
      | Evaluation           | evaluation    | false     |
      | Deployment           | deployment    | false     |
      | Config               | config        | false     |
      | HealthCheck          | health_check  | true      |
      | Auth                 | auth          | false     |
      | Secret               | secret        | false     |
      | Refused              | refused       | false     |
      | Internal             | internal      | false     |
      | Provider             | provider      | false     |
      | RateLimited          | rate_limited  | true      |
      | Busy                 | busy          | true      |
      | Capability           | capability    | false     |
      | Transport            | transport     | true      |
      | Conflict             | conflict      | true      |
      | Timeout              | timeout       | true      |
      | Unavailable          | unavailable   | true      |
      | CursorExpired        | not_found     | false     |

  Scenario Outline: control codes override the default code
    Given a control error with code `<code>`
    When the error is converted to `ErrorBody`
    Then `code` is `<code>`
    And `kind` is `<kind>`
    And `retryable` is `<retryable>`

    Examples:
      | code                      | kind        | retryable |
      | daemon.unavailable        | unavailable | true      |
      | daemon.starting           | unavailable | true      |
      | daemon.busy               | busy        | true      |
      | daemon.paused             | refused     | false     |
      | daemon.draining           | refused     | false     |
      | daemon.version_mismatch   | protocol    | false     |
      | daemon.protocol_error     | protocol    | false     |
      | daemon.cursor_expired     | not_found   | false     |
      | daemon.subscription_lagged| unavailable | true      |
      | control.unauthorized      | auth        | false     |
      | auth.invalid_token        | auth        | false     |
      | auth.owner_mismatch       | auth        | false     |
      | auth.unavailable          | auth        | false     |
      | audit.unavailable         | unavailable | true      |
      | audit.forward_invalid     | refused     | false     |
      | audit.forward_rejected    | refused     | true      |
      | mcp.read_only             | refused     | false     |
      | host.busy                 | busy        | true      |
      | scope.required            | invalid_input | false   |
      | scope.unknown_host        | not_found   | false     |
      | ownership.scope_mismatch  | refused     | false     |
      | ownership.overlap         | refused     | false     |
      | policy.denied             | refused     | false     |
      | policy.window_closed      | refused     | true      |
      | policy.max_hosts          | refused     | false     |
      | policy.approval_required  | refused     | false     |
      | policy.approval_invalid   | refused     | false     |
      | policy.replay             | refused     | false     |
      | policy.platform_invalid   | refused     | false     |
      | policy.platform_expired   | refused     | false     |
      | policy.stale_version      | refused     | false     |
      | authority.stale_epoch     | refused     | false     |
      | authority.stale_version   | refused     | false     |
      | authority.lease_conflict  | refused     | false     |
      | authority.lease_not_found | refused     | false     |
      | plan.required             | refused     | false     |
      | plan.mismatch             | refused     | false     |
      | plan.unsupported          | refused     | false     |

  Scenario: mcp.read_only is refused with exit 3
    Given a mutating tool is called on `nod mcp --read-only`
    Then the tool execution error has `isError` true
    And the error code is `mcp.read_only`
    And the error kind is `refused`
    And the error is not retryable
    And the mapped exit code is 3

  Scenario: error kinds cover input, operation, refusal and availability classes
    Then `ErrorKind` has exactly `invalid_input`, `config`, `evaluation`,
      `deployment`, `health_check`, `auth`, `secret`, `refused`, `provider`,
      `rate_limited`, `unavailable`, `busy`, `not_found`, `protocol`,
      `capability`, `transport`, `conflict`, `timeout` and `internal`

  Scenario: daemon.subscription_lagged is a stream-close error mapping
    Given a follow stream closes with reason `lagged`
    When the close reason is represented as an error
    Then the error code is `daemon.subscription_lagged`
    And the error kind is `unavailable`
    And the error is retryable
    And the exit code is 4
```

---

## Feature: Exit codes

```gherkin
@contract @exit-code @adr-047
Feature: Process exit codes are a function of the error kind

  Scenario Outline: error kind determines the exit code
    Given an operation fails with error kind `<kind>`
    When the CLI exits
    Then the exit code is `<code>`

    Examples:
      | kind          | code |
      | evaluation    | 1    |
      | deployment    | 1    |
      | health_check  | 1    |
      | auth          | 1    |
      | secret        | 1    |
      | provider      | 1    |
      | rate_limited  | 1    |
      | internal      | 1    |
      | invalid_input | 2    |
      | config        | 2    |
      | not_found     | 2    |
      | refused       | 3    |
      | unavailable   | 4    |
      | busy          | 4    |
      | protocol      | 4    |
      | capability    | 4    |
      | transport     | 4    |
      | conflict      | 4    |
      | timeout       | 4    |

  Scenario: a successful operation exits zero
    Given the operation succeeds
    When the CLI exits
    Then the exit code is 0

  Scenario: an unknown host is an input error
    Given `nod daemon status --host nowhere` resolves an unknown host
    When the command exits
    Then the error code is `scope.unknown_host`
    And the error kind is `not_found`
    And the exit code is 2

  Scenario: a protocol version mismatch is an availability error
    Given the daemon answers `initialize` with a different protocol version
    When the command exits
    Then the error code is `daemon.version_mismatch`
    And the error kind is `protocol`
    And the exit code is 4
```

---

## Feature: stdout, stderr and logging discipline

```gherkin
@contract @streams @logging @adr-047
Feature: Results go to stdout and logs always go to stderr

  Scenario: logs never corrupt JSON stdout
    Given logging is initialized at info level
    When `nod status --all --json` runs
    And the command emits log records while evaluating
    Then stdout parses as exactly one envelope
    And every log record is written to stderr

  Scenario: human mode prints errors to stderr
    Given a command fails with a deployment error
    When it runs without `--json`
    Then the human error message is written to stderr
    And stdout contains only human result text, if any

  Scenario: JSON mode prints errors to stdout and keeps the exit code
    Given a command fails with a refused error
    When it runs with `--json`
    Then stdout is one error envelope
    And stderr may contain logs
    And the exit code is 3

  Scenario: log format can be switched to JSON
    Given `--log-format json` is passed
    When the command emits log records
    Then each log record on stderr is JSON

  Scenario: color is controlled by policy
    Given `--color never` is passed
    When human output and logs are written
    Then no ANSI color escapes are emitted

  Scenario: broken pipe ends cleanly
    Given the stdout consumer closes the pipe early
    When the CLI writes the result
    Then the CLI exits without a panic or error trace
```

---

## Feature: Global `--json` and `--json-stream`

```gherkin
@contract @json @stream @adr-047
Feature: Global output flags replace per-command JSON flags

  Scenario: --json emits one envelope on stdout
    When `nod status --all --json` runs successfully
    Then stdout is exactly one success envelope
    And the operation is `fleet_status`

  Scenario: per-command --json flags are rejected
    Given `--json` is a global flag
    When a command defines its own `--json` flag
    Then the CLI build fails the catalog/CLI consistency test

  Scenario: --json-stream emits event lines and a final result line
    Given `deploy_apply` runs with `--json-stream`
    And the deployment emits `deployment_started` and `deployment_finished`
    When the command finishes
    Then each event line on stdout is `{"type":"event","record":<EventRecord>}`
    And the last line on stdout is `{"type":"result", ...envelope fields...}`
    And the result line has `ok` true and operation `deploy_apply`

  Scenario: --json-stream fails on a non-streaming operation
    Given `fleet_status` has `streaming_events` false
    When it is invoked with `--json-stream`
    Then the command fails with `invalid_input`
    And the exit code is 2

  Scenario: a failed streaming operation still ends with a result line
    Given `deploy_apply` emits events and then fails
    When it runs with `--json-stream`
    Then the event lines are emitted
    And the final line is a result envelope with `ok` false
    And the exit code reflects the error kind

  Scenario: rollback streaming events use the internal rollback action
    Given `rollback_apply` runs with `--json-stream`
    When `deployment_started` is emitted
    Then its action is `rollback`
    And `rollback` is internal/event-only and not accepted by CLI `--action` parsing
    And CLI `--action` accepts only `switch`, `test` and `boot`

  Scenario: streaming operations include query, provider, store, cache and build operations
    Given the catalog entries `fleet_plan`, `fleet_diff`, `fleet_drift`,
      `deploy_apply`, `rollback_apply`, `sync_plan`, `sync_apply`,
      `integration_plan`, `integration_apply`, `store_pull`, `store_serve`,
      `cache_push`, `cache_verify`, `cache_gc`, `cache_fetch`,
      `cache_prefetch` and `build_plan`
    Then all seventeen declare `streaming_events: true`
    And query/provider/store/cache/build-plan operations emit operation_started,
      operation_progress and operation_finished events
    And deploy/rollback/sync keep their deployment/cycle events
    And `daemon_events` declares `streaming_events: false`

  Scenario: streaming event records use the event contract
    Given an event record is emitted in a CLI one-shot stream
    Then the record has a generated stream id
    And its `seq` starts at 1 and increases monotonically
    And its `at` is an RFC 3339 UTC timestamp
```

---

## Feature: Capability catalog and schema snapshots

```gherkin
@catalog @schema @adr-047
Feature: The catalog is the single source for operations, schemas and annotations

  Scenario: nod capabilities lists the v1 catalog
    When `nod capabilities --json` runs
    Then the envelope operation is `capabilities_list`
    And the data contains 60 operations
    And the operations are in deterministic catalog order

  Scenario Outline: catalog entries carry their contract flags
    Given the catalog entry `<operation>`
    Then its effect is `<effect>`
    And its scope is `<scope>`
    And its idempotency is `<idempotency>`
    And its open_world is `<open_world>`
    And its streaming_events is `<streaming>`

    Examples:
      | operation          | effect         | scope       | idempotency     | open_world | streaming |
      | capabilities_list  | read_only      | none        | pure            | false      | false     |
      | fleet_status       | read_only      | optional    | pure            | true       | false     |
      | fleet_plan         | read_only      | required    | pure            | true       | true      |
      | fleet_diff         | read_only      | required    | pure            | true       | true      |
      | fleet_drift        | read_only      | required    | pure            | true       | true      |
      | deploy_apply       | destructive    | required    | non_idempotent  | true       | true      |
      | rollback_apply     | destructive    | single_host | non_idempotent  | true       | true      |
      | sync_status        | read_only      | optional    | pure            | true       | false     |
      | pull_status        | read_only      | none        | pure            | false      | false     |
      | sync_plan          | read_only      | required    | pure            | true       | true      |
      | sync_apply         | destructive    | required    | idempotent      | true       | true      |
      | sync_rollback      | destructive    | required    | non_idempotent  | true       | true      |
      | daemon_status      | read_only      | none        | pure            | true       | false     |
      | daemon_metrics     | read_only      | none        | pure            | true       | false     |
      | daemon_fleet_status| read_only      | none        | pure            | true       | false     |
      | daemon_ownership   | read_only      | none        | pure            | true       | false     |
      | daemon_events      | read_only      | none        | pure            | true       | false     |
      | daemon_trigger     | destructive    | none        | non_idempotent  | true       | false     |
      | daemon_pause       | state_changing | none        | idempotent      | true       | false     |
      | daemon_resume      | state_changing | none        | idempotent      | true       | false     |
      | daemon_reload      | state_changing | none        | idempotent      | true       | false     |
      | daemon_drain       | state_changing | none        | idempotent      | true       | false     |
      | integration_status    | read_only      | none        | pure            | true       | false     |
      | integration_plan      | read_only      | none        | pure            | true       | true      |
      | integration_apply     | destructive    | none        | idempotent      | true       | true      |
      | integration_rollback  | destructive    | none        | non_idempotent  | true       | false     |
      | integration_check     | read_only      | none        | pure            | false      | false     |
      | audit_list         | read_only      | none        | pure            | false      | false     |
      | approval_request   | state_changing | none        | non_idempotent  | false      | false     |
      | coordinator_status | read_only      | none        | pure            | false      | false     |
      | coordinator_nodes  | read_only      | none        | pure            | false      | false     |
      | coordinator_queue  | read_only      | none        | pure            | false      | false     |
      | coordinator_leases | read_only      | none        | pure            | false      | false     |
      | store_pull         | state_changing | none        | idempotent      | true       | true      |
      | store_serve        | state_changing | none        | idempotent      | true       | true      |
      | cache_serve        | state_changing | none        | idempotent      | true       | false     |
      | cache_status       | read_only      | none        | pure            | false      | false     |
      | cache_push         | state_changing | none        | idempotent      | true       | true      |
      | cache_verify       | read_only      | none        | idempotent      | false      | true      |
      | cache_gc           | destructive    | none        | idempotent      | false      | true      |
      | cache_pin          | state_changing | none        | non_idempotent  | false      | false     |
      | cache_unpin        | state_changing | none        | idempotent      | false      | false     |
      | cache_export       | state_changing | none        | idempotent      | false      | false     |
      | cache_delete       | destructive    | none        | non_idempotent  | false      | false     |
      | cache_rebuild_index| destructive    | none        | idempotent      | false      | false     |
      | cache_peers        | read_only      | none        | pure            | false      | false     |
      | cache_fetch        | state_changing | none        | idempotent      | true       | true      |
      | cache_prefetch     | state_changing | none        | idempotent      | true       | true      |
      | cache_keys         | read_only      | none        | pure            | false      | false     |
      | cache_key_rotate   | state_changing | none        | idempotent      | false      | false     |
      | cache_key_retire   | state_changing | none        | idempotent      | false      | false     |
      | cache_key_revoke   | destructive    | none        | idempotent      | false      | false     |
      | cache_scrub        | read_only      | none        | pure            | false      | false     |
      | cache_repair       | destructive    | none        | idempotent      | false      | false     |
      | build_plan         | read_only      | none        | pure            | true       | true      |
      | build_status       | read_only      | none        | pure            | false      | false     |
      | build_cancel       | destructive    | none        | idempotent      | true       | false     |
      | build_builders     | read_only      | none        | pure            | false      | false     |
      | build_queue        | read_only      | none        | pure            | false      | false     |
      | build_leases       | read_only      | none        | pure            | false      | false     |

  Scenario: distributed build operations expose typed outputs and policy bindings
    Then `build_plan` is read-only, scope `none`, pure, streamable, MCP-exposed
      and requires node capabilities `exec.eval` and `exec.build`
    And `build_status`/`build_builders`/`build_queue`/`build_leases` are
      read-only, scope `none`, pure, non-streaming, MCP-exposed and require
      `exec.status`
    And `build_cancel` is destructive, scope `none`, idempotent, open approval,
      MCP-exposed and requires `coordinate.plan`; cancel approval binds the
      campaign `plan_hash`
    And `build_plan`/`build_status`/`build_cancel` schemas are committed under
      `docs/reference/schemas/`
    And `store_pull`/`store_serve` schemas expose path-wise closure
      pull/publication (no legacy closure artifact manifest/flags), and
      protocol schemas include `store_path_*`, `gitops_permit` v2 and
      `build_*` v2 messages with removed cache-peer/artifact-closure schemas
      absent
    And `store_pull`/`store_serve` require `store.pull`/`store.serve`
      node capabilities and identity/Iroh preconditions; `store_serve`
      probes a running local daemon and routes publication through capability
      `store.serve` when present, otherwise uses one-shot publication
    And CLI `store pull` binds Ctrl-C cooperative cancellation while MCP
      pulls have no external transport cancel trigger; idempotency keys reject
      `/`, `\` and `|` and journal ids use `store_pull:<blake3(key\0digest)>`;
      Iroh endpoint tickets are public addressing metadata, not secret keys,
      and are omitted from reports/events/audit/metrics

  Scenario: schemas are JSON Schema 2020-12 generated from Rust DTOs
    Given the schema for `SyncRunInput` is generated with `schemars`
    When the schema is inspected
    Then it declares the 2020-12 dialect
    And it contains the typed fields of `SyncRunInput`
    And `scope` is required

  Scenario: Envelope output schemas keep an object root
    Given the schema for `Envelope<DeployOutput>` is generated with `schemars`
    When the schema is inspected
    Then its root declares `"type": "object"`
    And it contains the success and error branches

  Scenario: GitOps plan outputs carry the deterministic plan
    Given `fleet_plan` or `sync_plan`/`sync_apply` output schemas
    Then they include optional `gitops_plan` and `plan_hash`
    And `sync_status` includes optional `rollout`, `rollout_error` and `pull`
    And `pull_status` returns `PullPermitStatus` read-only with scope `none`,
      `open_world` false and MCP exposure

  Scenario: daemon_events target is optional
    Given a `daemon_events` input with only `tail` 10
    When the input is deserialized
    Then `target` defaults to `{ "host": null, "socket": null }`
    And the operation resolves to the local default socket

  Scenario: capability inputs reject unknown fields
    Given a `deploy_apply` input with an unknown member `bogus`
    When the input is deserialized
    Then deserialization fails
    And the error kind is `invalid_input`

  Scenario: schema snapshots are committed and checked
    Given the committed schema snapshots under `docs/reference/schemas/`
    When the schema snapshot test runs
    Then every capability input and output schema matches its snapshot
    And the success and error envelope schemas match their snapshots
    And the test fails if a Rust DTO changes without regenerating the snapshots

  Scenario: schema snapshots can be regenerated explicitly
    Given `UPDATE_SCHEMAS=1` is set
    When `cargo test --test schema_snapshots` runs
    Then the snapshot files are rewritten from the generated schemas

  Scenario: MCP annotations derive from catalog fields
    Given a capability with effect `read_only` and idempotency `pure`
    Then its derived annotations are readOnlyHint true, destructiveHint false,
      idempotentHint true
    Given a capability with effect `destructive` and idempotency `non_idempotent`
    Then its derived annotations are readOnlyHint false, destructiveHint true,
      idempotentHint false
    And openWorldHint equals the catalog `open_world` value

  Scenario: operations outside the catalog are not listed
    When the catalog is inspected
    Then it contains no operation named `exec`, `ssh`, `repl`, `dashboard`,
      `bootstrap`, `iso`, `init`, `gc`, `update`, `secrets rekey`, `approve`,
      `approvals` or `agent add|list|revoke|rotate`
```

---

## Feature: Central scope validation

```gherkin
@scope @validation @adr-047
Feature: Target scope is validated in one place for CLI and MCP

  Scenario: a required-scope operation without scope fails
    Given `fleet_plan` has scope `required`
    When it is called with an empty scope
    Then the error code is `scope.required`
    And the error kind is `invalid_input`
    And the exit code is 2

  Scenario: a required-scope operation does not default to all hosts
    Given `deploy_apply` has scope `required`
    When it is called with `{ "scope": { "all": false } }`
    Then it is refused with `scope.required`
    And no host is deployed

  Scenario: all requires the explicit all flag
    Given `deploy_apply` is called with `{ "scope": { "all": true } }`
    Then every discovered host is selected

  Scenario: optional scope accepts an empty selection
    Given `fleet_status` has scope `optional`
    When it is called with an empty scope
    Then every discovered host is included

  Scenario: a single-host operation requires exactly one host
    Given `rollback_apply` has scope `single_host`
    When it is called with a scope selecting two hosts
    Then the error kind is `invalid_input`
    And no rollback runs

  Scenario: an unknown host is not found
    Given a scope names host `ghost-01` which is not in the fleet
    When the operation validates the scope
    Then the error code is `scope.unknown_host`
    And the error kind is `not_found`
    And the exit code is 2

  Scenario: scope validation is shared by CLI and MCP
    Given the same invalid scope
    When the operation is invoked from the CLI
    And the same operation is invoked through MCP
    Then both receive the same `scope.required` error body
```

---

## Feature: Signed audit v5

```gherkin
@audit @adr-061 @adr-051
Feature: The audit store records signed v5 entries with actor identity and chain context

  Scenario: an audit entry carries the v5 fields
    Given a deployment outcome is recorded for host `atlas`
    When the entry is serialized
    Then it has `at` as an RFC 3339 UTC timestamp
    And it has `host` "atlas"
    And `operation` is an open validated id (for example deploy, rollback,
      sync, provider, reconcile, agent, approval, store, cli, command, policy,
      identity, authority, audit)
    And it has `outcome`
    And optional `revision`, `duration_ms`, `detail`, `actor`, `actor_chain`,
      `correlation_id`, `executor`, `capability`, `plan_hash`, `approval_id`
      and `run_id`
    And daemon-signed entries carry `version` 5, `seq`, `prev_hash`, `hash`,
      `signature` and `key_id`

  Scenario: audit entries are signed and stored privately
    Given the daemon audit log
    Then it is `<state-dir>/private/audit.jsonl` with mode 0600
    And each entry's hash chains to the previous hash and is Ed25519 signed
    And `nod audit --verify` verifies chain, signatures and head anchor
    And legacy per-user JSON history files are not used

  Scenario: nod audit --json returns the audit list envelope
    Given two recorded audit entries
    When `nod audit --json` runs
    Then stdout is an envelope with operation `audit_list`
    And `data.entries` contains the entries newest first
    And `--host` filters by host
    And `--limit` caps the number of entries

  Scenario: audit timestamps are RFC 3339 strings
    Given an audit entry recorded at a known time
    When it is serialized
    Then `at` matches an RFC 3339 UTC timestamp string
    And JSON Schema validation accepts it as `format: date-time`
```

---

## Feature: Offline sync status

```gherkin
@sync @offline @adr-047
Feature: sync_status can skip the remote head check

  Scenario: offline mode skips the remote head check
    Given the local revision is `abc123`
    And the reconciler has a stored status
    When `sync_status` is called with `{ "offline": true }`
    Then no remote head check runs
    And `remote_revision` is null
    And `behind` is null
    And the local revision and stored status are still returned

  Scenario: online mode checks the remote head
    Given the remote head is `def456`
    When `sync_status` is called without `offline`
    Then the remote head check runs
    And `remote_revision` is `def456`
    And `behind` is true when the applied revision differs

  Scenario: sync status timestamps are RFC 3339
    Given a status with `verified_at`, `observed_at`, a host `since` and a
      `health_at`
    When the status is serialized
    Then every present timestamp is an RFC 3339 UTC string
    And no timestamp is a Unix integer

  Scenario: sync status maps to nod sync status
    When `nod sync status --json` runs
    Then the operation is `sync_status`
    And the envelope data is the `SyncStatus` document

  Scenario: sync status surfaces per-host reachability detail
    Given a host probe returns an unreachable, misconfigured or deferred verdict
    Then `SyncHostStatus.detail` carries the reason (`deferred: ...` when
      deferred) while `error` remains only for a declared-closure failure
    And older host payloads without `detail` still deserialize
    And `nod sync status --drift` renders the detail under the affected host
    And `--drift` documents that it never builds
```
