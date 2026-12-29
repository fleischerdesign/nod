# ADR-047: Machine Interface Contract

> **Amended by ADR-088 (2026-12-29):** catalog operations `provider_*` are renamed `integration_*`, `integration_check` is added, and integration inputs use the `integration` field; `daemon_reload` returns `{ "integrations": N }`. The historical 24-operation snapshot below is superseded in names by the current 59-operation catalog.

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. The v1 catalog was subsequently extended (currently 59 operations after agent/approval/coordinator/store/cache/GitOps/build additions, including `pull_status` and `build_plan`/`build_status`/`build_cancel`/`build_builders`/`build_queue`/`build_leases`; 58 MCP tools and 30 read-only; 17 streaming), audit moved to signed v5 and errors added `capability`/`transport`/`conflict`/`timeout`, GitOps refusal codes and `build.*` codes (ADR-058–062, 075–083).

- **Status:** Accepted
- **Date:** 2026-12-21
- **Deciders:** maintainers
- **Refines:** ADR-027 (lifecycle exit status), ADR-028 (GitOps reconciler semantics), ADR-030 (provider protocol)
- **Related:** ADR-048 (daemon runtime and control protocol), ADR-049 (MCP adapter), ADR-050 (fleet ownership and deployment locks), ADR-051 (governance policy and actor audit), ADR-052 (enforceable daemon ownership), ADR-053 (observability and metrics), ADR-054 (rollout gates), ADR-055 (provider settings), ADR-056 (performance), ADR-057 (VM verification), [machine-interface.spec.md](../spec/machine-interface.spec.md)

## Context

`nod` exposes a human CLI whose machine-readable surface grew command by
command. `--json` is declared per subcommand, each command shapes its own JSON
output, errors are free-form text on stderr, timestamps in reports are Unix
seconds, and the audit log is a v1 record of `{host_name, outcome, recorded_at}`.
There is no machine-readable list of what `nod` can do, no shared schema for
inputs and outputs, and no stable mapping from error classes to process exit
codes beyond the lifecycle rules in ADR-027 and ADR-028.

Agents and automation need the opposite: one discoverable catalog of
operations, schemas derived from the actual Rust types, one envelope for
success and failure, deterministic exit codes, and a strict separation between
result bytes and logs. The same contract must serve the CLI, the MCP server
(ADR-049), and contract tests, without forking logic per adapter.

No backward compatibility is required. The per-command `--json` flags, the v1
audit format and the Unix-seconds public timestamps are replaced, not
deprecated.

## Decision

### 1. One capability catalog is the source of truth

`application/catalog.rs` defines `CapabilityId`, `CapabilitySpec`,
`CapabilityDescriptor` and a static catalog of every machine-facing operation.
Each specification carries:

| Field | Type | Meaning |
|---|---|---|
| `id` | capability id | Stable operation name; also the MCP tool name |
| `title`, `description` | strings | Human-facing text; descriptions state scope requirements and side effects |
| `group` | string | Grouping for listings |
| `effect` | `read_only \| state_changing \| destructive` | What the operation may do to the world |
| `scope` | `none \| optional \| required \| single_host` | How target selection applies |
| `idempotency` | `pure \| idempotent \| non_idempotent` | Repeat semantics |
| `open_world` | bool | Whether the operation may interact with an open world of external entities (SSH hosts, Nix builds/store, provider APIs, remote daemon endpoints); false only for purely local metadata, audit or catalog operations |
| `long_running` | bool | Whether the operation may run for a long time |
| `streaming_events` | bool | Whether the operation emits `EventRecord` stream lines |
| `mcp_exposed` | bool | Whether the operation is exposed as an MCP tool |
| input / output schema functions | functions | JSON Schema generated from the typed DTOs |

The catalog is the single source for `nod capabilities`, MCP tool registration
and annotations, and the contract tests. There is no second list of operations
or annotations.

Each operation has one typed input, one typed output and one async function in
`application/operations/`. Those functions call the existing use cases and are
the only implementation used by the CLI and MCP. Inputs derive `JsonSchema` and
use `#[serde(deny_unknown_fields)]`.

Schemas are generated from the Rust DTOs with `schemars` as JSON Schema
2020-12. `SCHEMA_VERSION` is `1`. The generated schemas for every capability
input and output, and for the envelopes, are committed under
`docs/reference/schemas/`; a test asserts equality and a regeneration helper is
enabled through an environment variable. Catalog and tool ordering is
deterministic. `Envelope<T>` output schemas keep a root `"type": "object"`
alongside the success/error branches so legacy MCP clients that require an
object root accept `outputSchema`.

### 2. Shared input types and scope validation

- `TargetScope { target: Option<String>, tag: Option<String>, role: Option<String>, all: bool }`
  has the same semantics as the existing target selector (`[TARGET/GLOB]
  [--tag] [--role] [--all]`); selecting every host requires `all`.
- `SyncRunInput` carries `scope: TargetScope`, `remote?`, `branch?`,
  `state_dir?`, `strategy?`, `batch_size?`, `concurrency?`, `builder?`
  (`local` or host name), `fail_fast?`, `auto_rollback?`,
  `allow_downgrade?`, `require_signature?`, `last_hosts`,
  `offline_backoff_secs?`, `offline_backoff_max_secs?`, `gone_after_secs?`,
  `jitter_percent?`, optional `plan_hash`/`approval_id`, and
  `canary_hold_secs`/`require_canary_healthy`; omitted fields take the
  existing `SyncOptions` defaults. `SyncReport` and `FleetPlanOutput` carry
  `plan_hash` and an optional full `gitops_plan` (ADR-076).
- `DaemonTarget { host: Option<String>, socket: Option<String> }` defaults to
  the local default socket.

Scope validation is central: `none` rejects a scope, `optional` accepts an
empty scope (empty means all where the operation says so), `required` refuses
to run without an explicit selection and never guesses, and `single_host`
requires exactly one host. Missing scope and unknown hosts map to the typed
control codes `scope.required` and `scope.unknown_host`.

### 3. Capability catalog v1

> **Amended 2026-12-22 (ADRs 051–057):** the catalog then contained 24
> operations.
>
> **Amended 2026-12-24 (ADRs 072–079):** the catalog then contained 52
> operations (51 MCP tools, 24 read-only), adding cache operations
> (`cache_*`), `pull_status` and the GitOps plan/rollout/pull fields on
> existing sync/fleet/daemon operations; `fleet_plan`/`sync_plan` return
> `gitops_plan` plus `plan_hash`. The table below records the 24-operation
> state and is historical. `daemon_metrics` (ADR-053) and `daemon_ownership` (ADR-052) were
> added; `fleet_plan`, `fleet_diff`, `fleet_drift`, `integration_plan` and
> `integration_apply` now stream operation events; destructive inputs gained
> plan/approval/canary fields (ADR-051, ADR-054); and error codes gained
> `policy.*`, `plan.*` and `ownership.*`. The table and details below reflect
> the extended catalog.
>
> **Amended 2026-12-25 (ADRs 080–083, Distributed Build):** the catalog now
> contains 59 operations (58 MCP tools, 30 read-only, 17 streaming), adding
> `build_plan` (read-only preview, streaming), `build_status`, `build_cancel`
> (destructive/open approval), `build_builders`, `build_queue` and
> `build_leases`; `build_plan` requires `exec.eval`+`exec.build`,
> status/list operations require `exec.status`, `build_cancel` requires
> `coordinate.plan`, and `build.*` error codes are mapped through the same
> envelope/exit-code contract. The table below remains the historical
> 24-operation snapshot.

| # | Operation | Effect | Scope | Idempotency | `open_world` | `long_running` | `streaming_events` | `mcp_exposed` |
|---|---|---|---|---|---|---|---|---|
| 1 | `capabilities_list` | read_only | none | pure | no | no | no | no |
| 2 | `fleet_status` | read_only | optional | pure | yes | no | no | yes |
| 3 | `fleet_plan` | read_only | required | pure | yes | yes | yes | yes |
| 4 | `fleet_diff` | read_only | required | pure | yes | yes | yes | yes |
| 5 | `fleet_drift` | read_only | required | pure | yes | yes | yes | yes |
| 6 | `deploy_apply` | destructive | required | non_idempotent | yes | yes | yes | yes |
| 7 | `rollback_apply` | destructive | single_host | non_idempotent | yes | yes | yes | yes |
| 8 | `sync_status` | read_only | optional | pure | yes | no | no | yes |
| 9 | `sync_plan` | read_only | required | pure | yes | yes | yes | yes |
| 10 | `sync_apply` | destructive | required | idempotent | yes | yes | yes | yes |
| 11 | `daemon_status` | read_only | none | pure | yes | no | no | yes |
| 12 | `daemon_metrics` | read_only | none | pure | yes | no | no | yes |
| 13 | `daemon_fleet_status` | read_only | none | pure | yes | no | no | yes |
| 14 | `daemon_ownership` | read_only | none | pure | yes | no | no | yes |
| 15 | `daemon_events` | read_only | none | pure | yes | no | no | yes |
| 16 | `daemon_trigger` | destructive | none | non_idempotent | yes | no | no | yes |
| 17 | `daemon_pause` | state_changing | none | idempotent | yes | no | no | yes |
| 18 | `daemon_resume` | state_changing | none | idempotent | yes | no | no | yes |
| 19 | `daemon_reload` | state_changing | none | idempotent | yes | no | no | yes |
| 20 | `daemon_drain` | state_changing | none | idempotent | yes | no | no | yes |
| 21 | `integration_status` | read_only | none | pure | yes | no | no | yes |
| 22 | `integration_plan` | read_only | none | pure | yes | yes | yes | yes |
| 23 | `integration_apply` | destructive | none | idempotent | yes | yes | yes | yes |
| 24 | `audit_list` | read_only | none | pure | no | no | no | yes |

`open_world` is true for every operation that reaches hosts, builds closures,
calls provider APIs or can target a remote daemon; only `capabilities_list`
and `audit_list` are false.

Operation details:

- `capabilities_list` takes `{}` and returns `{ operations: Vec<CapabilityDescriptor> }`.
- `fleet_status` returns `FleetStatusOutput { hosts: Vec<FleetHostStatus { host, target, role, tags, online }> }`.
- `fleet_plan` takes `{ scope, action?: "switch" | "test" | "boot" }` and returns the typed plan per host.
- `fleet_diff` returns the typed package/unit diff per host.
- `fleet_drift` returns `{ rows: Vec<DriftRow> }`.
- `deploy_apply` takes `{ scope, action?: "switch" | "test" | "boot" (default switch), strategy?, batch_size?, concurrency?, fail_fast?, auto_rollback?, plan_hash?, approval_id?, canary_hold_secs?, require_canary_healthy? }` and returns `DeploymentOutput { run_id, aborted, abort_reason, outcomes: Vec<HostOutcomeDto> }`; `abort_reason` is `null` when absent.
- `rollback_apply` takes `{ host: String, approval_id? }` and returns `RollbackOutput`; its streaming `deployment_started` event uses `DeploymentAction::Rollback`, which is internal/event-only. CLI `--action` parsing accepts only `switch`, `test` and `boot`.
- `sync_status` takes `{ scope?: TargetScope, drift?: bool, offline?: bool }` and returns `SyncStatus`; `offline = true` skips the remote head check (`remote_revision: None`, `behind: None`).
- `sync_plan` takes `SyncRunInput`, runs one dry-run cycle and returns `SyncReport` (including `plan_hash`).
- `sync_apply` takes `SyncRunInput` (including optional `plan_hash`, `approval_id`, `canary_hold_secs`, `require_canary_healthy`), runs one real cycle and returns `SyncReport`; the same head is a no-op.
- `daemon_status` takes `DaemonTarget` and returns `{ snapshot: RuntimeSnapshot }`.
- `daemon_metrics` takes `DaemonTarget` and returns `{ metrics: RuntimeMetrics }`.
- `daemon_ownership` takes `{}` and returns `{ daemons: Vec<DeclaredDaemonInfo>, conflicts: Vec<OwnershipConflict> }` (ADR-052).
- `daemon_fleet_status` takes `{}` and returns `{ daemons: Vec<DaemonEndpointStatus { host, socket, result: DaemonStatusResult }>, warnings: Vec<String> }`; it queries all inventory hosts whose host `nod_config` has `daemon.enable == true` concurrently and connects to each host's configured `daemon.socket`. A per-host error is data and the command exits 0 if the query ran; warnings report overlapping scope ownership.
- `daemon_events` takes `{ target?: DaemonTarget, after?: EventCursor, tail?: u32, limit?: u32 }`; omitted `target` defaults to the local `DaemonTarget` (local default socket); `after` and `tail` are mutually exclusive, `tail` defaults to 100, `limit` defaults to 100 with a maximum of 1000; it returns `EventsPage { records: Vec<EventRecord>, next_cursor: Option<EventCursor>, latest_cursor: Option<EventCursor>, truncated: bool }`. The catalog entry has `streaming_events: false`; `--follow` is a CLI-only mode and is not exposed in MCP.
- `daemon_trigger` takes `DaemonTarget` and returns `{ outcome: "started" | "queued" }`; it can fail with `daemon.paused`, `daemon.draining` or `daemon.starting`.
- `daemon_pause` returns `{ paused: true }`; `daemon_resume` returns `{ paused: false }`; `daemon_reload` returns `{ integrations: u32 }` and fails with `daemon.busy` while an activity is active; `daemon_drain` returns `{ draining: true }`.
- `integration_status` returns the existing integration status rows; `integration_plan` takes `{ integration: String }` and returns the reconcile report from observe + plan without apply (including `plan_hash`); `integration_apply` takes `{ integration: String, plan_hash?, approval_id? }` and returns the reconcile report from apply.
- `audit_list` takes `{ host?: String, limit?: u32 }` and returns `{ entries: Vec<AuditEntry> }`.

CLI mapping:

| Capability | CLI |
|---|---|
| `capabilities_list` | `nod capabilities` |
| `fleet_status` | `nod status` |
| `fleet_plan` | `nod plan` |
| `fleet_diff` | `nod diff` |
| `fleet_drift` | `nod drift` |
| `deploy_apply` | `nod switch`, `nod test`, `nod boot` (action defaults to switch) |
| `rollback_apply` | `nod rollback` |
| `sync_status` | `nod sync status` |
| `sync_plan` | `nod sync --once --dry-run` / `--plan` |
| `sync_apply` | `nod sync --once` |
| `daemon_status` | `nod daemon status` |
| `daemon_metrics` | `nod daemon metrics` |
| `daemon_fleet_status` | `nod daemon status --all` |
| `daemon_ownership` | `nod daemon ownership` |
| `daemon_events` | `nod daemon events` |
| `daemon_trigger` | `nod daemon trigger` |
| `daemon_pause` | `nod daemon pause` |
| `daemon_resume` | `nod daemon resume` |
| `daemon_reload` | `nod daemon reload` |
| `daemon_drain` | `nod daemon drain` |
| `integration_status` | `nod integration status` |
| `integration_plan` | `nod integration plan <name>` |
| `integration_apply` | `nod integration apply <name>` |
| `audit_list` | `nod audit` |

Deliberately outside the catalog and never exposed to agents: `exec`, `ssh`,
`repl`, `dashboard`, `bootstrap`, `iso`, `init`, `gc`, `update`,
`secrets rekey`. They stay CLI-only. There is no generic shell operation.

### 4. Envelope and error model

`application/contract.rs` defines the machine envelope, `ErrorKind`,
`ErrorBody`, `ApiError` and `StreamLine`.

Success and error envelopes are untagged variants of `Envelope<T>`:

```json
{ "schema_version": 1, "ok": true, "operation": "<id>", "data": { } }
```

```json
{ "schema_version": 1, "ok": false, "operation": "<id>", "error": {
  "kind": "unavailable",
  "code": "daemon.unavailable",
  "message": "...",
  "retryable": true,
  "hint": null,
  "details": null
} }
```

`ErrorBody` fields are `kind: ErrorKind`, `code: String`, `message: String`,
`retryable: bool`, `hint: Option<String>`, `details: Option<serde_json::Value>`.
`code` defaults to the kind string; the specific codes below override it.

`ErrorKind` (snake_case) has exactly these values: `invalid_input`, `config`,
`evaluation`, `deployment`, `health_check`, `auth`, `secret`, `refused`,
`provider`, `rate_limited`, `unavailable`, `busy`, `not_found`, `protocol`,
`internal`.

Mapping from `NodError`:

| `NodError` | `ErrorKind` | Default code | Retryable |
|---|---|---|---|
| `Evaluation` | `evaluation` | `evaluation` | no |
| `Deployment` | `deployment` | `deployment` | no |
| `Config` | `config` | `config` | no |
| `HealthCheck` | `health_check` | `health_check` | yes |
| `Auth` | `auth` | `auth` | no |
| `Secret` | `secret` | `secret` | no |
| `Refused` | `refused` | `refused` | no |
| `Internal` | `internal` | `internal` | no |
| `Provider` | `provider` | `provider` | no |
| `RateLimited` | `rate_limited` | `rate_limited` | yes |
| `Busy { detail }` (new) | `busy` | `busy` (host lock: `host.busy`) | yes |
| `Unavailable { detail }` (new) | `unavailable` | `unavailable` | yes |
| `CursorExpired { detail, earliest_cursor, latest_cursor }` (new) | `not_found` | `daemon.cursor_expired` | no |

`ApiError` wraps `NodError` and adds `invalid_input`, `not_found` and
`protocol`, plus the control codes. Retryable is true for `rate_limited`,
`unavailable`, `busy` and `health_check`; all other kinds are false unless
explicitly set. `auth` is never retryable.

Control codes and their error mapping:

| Code | `ErrorKind` | Retryable | Exit |
|---|---|---|---|
| `daemon.unavailable` | `unavailable` | yes | 4 |
| `daemon.starting` | `unavailable` | yes | 4 |
| `daemon.busy` | `busy` | yes | 4 |
| `daemon.paused` | `refused` | no | 3 |
| `daemon.draining` | `refused` | no | 3 |
| `daemon.version_mismatch` | `protocol` | no | 4 |
| `daemon.protocol_error` | `protocol` | no | 4 |
| `daemon.cursor_expired` | `not_found` | no | 2 |
| `daemon.subscription_lagged` | `unavailable` | yes | 4 |
| `control.unauthorized` | `auth` | no | 1 |
| `mcp.read_only` | `refused` | no | 3 |
| `host.busy` | `busy` | yes | 4 |
| `scope.required` | `invalid_input` | no | 2 |
| `scope.unknown_host` | `not_found` | no | 2 |
| `ownership.scope_mismatch` | `refused` | no | 3 |
| `ownership.overlap` | `refused` | no | 3 |
| `policy.denied` | `refused` | no | 3 |
| `policy.window_closed` | `refused` | yes | 3 |
| `policy.max_hosts` | `refused` | no | 3 |
| `policy.approval_required` | `refused` | no | 3 |
| `policy.approval_invalid` | `refused` | no | 3 |
| `plan.required` | `refused` | no | 3 |
| `plan.mismatch` | `refused` | no | 3 |
| `plan.unsupported` | `refused` | no | 3 |

`policy.window_closed` carries `details.next_open` and is retryable;
`policy.approval_invalid` carries `details.reason`; ownership refusals carry
`details.hosts` for `ownership.overlap`. The policy/plan/ownership codes and
their input fields are defined in ADRs 051 and 052.

`daemon.subscription_lagged` is the error form of the `lagged` follow-stream
close reason (ADR-048); it is not returned by a unary operation. `mcp.read_only`
is returned by the MCP adapter as a tool execution error (`isError: true`) when
a mutating tool is called on `nod mcp --read-only`; those tools are omitted
from `tools/list`. Invalid input failures use the `invalid_input` kind and its
default code `invalid_input` (exit 2).

### 5. Exit codes

| Code | Meaning | `ErrorKind` |
|---|---|---|
| 0 | Success | — |
| 1 | Operation failure | `evaluation`, `deployment`, `health_check`, `auth`, `secret`, `provider`, `rate_limited`, `internal` |
| 2 | Invalid input or configuration | `invalid_input`, `config`, `not_found` |
| 3 | Refused before acting | `refused` |
| 4 | Unavailable, busy or incompatible | `unavailable`, `busy`, `protocol` |

`not_found` maps to 2 because an unknown host or target is input-shaped.
`protocol` maps to 4 because protocol and version mismatch are connectivity and
compatibility failures. The mapping lives in one method on `ApiError`; the CLI
uses it and never re-derives an exit status.

### 6. stdout/stderr discipline and global flags

stdout carries only the machine or human result. Logs always go to stderr,
including under `--json` and `--json-stream`; logging initialization moves to
stderr with a JSON option and the color policy. Broken pipe is handled cleanly.

Global flags replace the per-command `json` flags:

| Flag | Behaviour |
|---|---|
| `--json` | One `Envelope<T>` on stdout for success and failure; the exit code is still set. Human mode prints errors to stderr |
| `--json-stream` | NDJSON stream lines on stdout, only for operations with `streaming_events: true` and the CLI-only `nod daemon events --follow` mode (not an MCP streaming tool); each event line is `{"type":"event","record":<EventRecord>}` and the final line is normally `{"type":"result", ...Envelope fields...}` (see the CLI follow exception below) |
| `--log-format text\|json` | Tracing output format on stderr |
| `--color auto\|always\|never` | Color policy for human output and logs |
| `-v` / `-q` | Existing verbosity flags |

Per-command `--json` flags are removed. Human rendering stays in `commands/`;
JSON and stream serialization is central in `commands/output.rs`.

`StreamLine` in `application/contract.rs` is the tagged union of `event` and
`result` lines. `event` carries an `EventRecord`; `result` carries the
envelope fields. `nod daemon events --follow --json-stream` is the one
exception to the final-result-line rule: a `shutdown` close ends with exit 0
and no result line, while a `lagged` close writes a final `result` error line
(`daemon.subscription_lagged`, exit 4). `--json` and `--tail`/`--limit` cannot
be combined with `--follow` (invalid input).

### 7. Timestamps, audit v3 and versioning

`domain/time.rs` defines `pub type Timestamp = chrono::DateTime<chrono::Utc>`
and `now()`. All public and machine-facing timestamps are RFC 3339 UTC strings
with JSON Schema `format: date-time`. Internal state persistence may keep Unix
seconds at the storage boundary; public DTOs use `Timestamp`.

`SyncStatus` migrates `verified_at`, `observed_at`, `HostStateEntry.since` and
`SyncHostStatus.health_at` to `Timestamp`. `AuditEntry` (v3, ADR-051) has
fields `at: Timestamp`, `host`, `operation` (`deploy | rollback | sync |
provider | reconcile`), `outcome`, `revision: Option<String>`, `duration_ms:
Option<u64>`, `detail: Option<String>`, `actor: Option<Actor>` and
`run_id: Option<RunId>`. The audit store format is version 3; version 2 files
remain readable with the new fields defaulting to null, and v1 files are not
migrated. `nod audit --json` returns entries in the `audit_list` envelope.

Public schema version is 1. A breaking change bumps it; the control protocol
version is negotiated separately in the handshake (ADR-048), and the MCP
protocol version is negotiated by `rmcp` (ADR-049). There is no backward
compatibility layer, dual code path or deprecation period.

## Consequences

- Every machine-facing operation is described once and implemented once;
  CLI and MCP cannot drift in input shape, scope rules or annotations.
- JSON consumers get one envelope, one error taxonomy and stable exit codes;
  logs can never corrupt machine output.
- Schemas are reviewable artifacts checked against the Rust DTOs in CI; a DTO
  change without a schema snapshot update fails the test.
- Public timestamps are unambiguous RFC 3339 UTC strings.
- Removing per-command `--json` flags and the v1 audit format is a breaking
  release, accepted because no compatibility contract is owed.
- `rate_limited` is classified as an operation failure (exit 1); retry
  decisions use the `retryable` field, not the exit code alone.

## Rejected alternatives

- **Per-command hand-written JSON** — duplicates shape definitions, drifts
  from the use cases, and cannot drive MCP or schema tests.
- **A separate MCP tool list** — two catalogs guarantee annotation and scope
  drift; the catalog is the only list.
- **Free-form error strings and ad hoc exit codes** — agents cannot branch
  reliably; the typed mapping is the contract.
- **Mixed stdout for logs and results** — one stray log line corrupts a JSON
  stream; logs are stderr-only.
- **Keeping per-command `--json` flags** — global flags make the envelope and
  exit-code rules uniform and testable across every command.
- **Unix seconds in public DTOs** — ambiguous without units and inconsistent
  with JSON Schema `date-time`; RFC 3339 strings are self-describing.
- **Backward compatibility for audit v1 or old JSON flags** — the cost of a
  second format outweighs a one-time migration for the only consumer (the
  operator).

## Implementation

Phase A of the control-plane work delivered the initial contract. Subsequent
phases added governance/approvals (ADR-051), daemon ownership (ADR-052),
observability/metrics (ADR-053), rollout gates (ADR-054), provider settings
and HTTP provider (ADR-055), performance instrumentation (ADR-056) and VM
verification (ADR-057). See
[machine-interface.spec.md](../spec/machine-interface.spec.md).
