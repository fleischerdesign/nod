# nod Agent Guide

`nod` is a Universal Nix Orchestration & Deployment Engine. It discovers hosts
from a Nix flake, plans and applies deployments, reconciles providers, and runs
a GitOps daemon. This guide is the operating contract for AI agents using the
CLI or the MCP server (`nod mcp`). It is self-contained; the machine contract
is schema version 1.

The core knows nothing about any agent vendor. The CLI, the MCP server, the
Unix-socket control server and the node protocol adapters are thin adapters
over the same typed operations. Node-to-node communication uses the nod node
protocol over Iroh (with an optional TLS gateway fallback); SSH is not a nod
transport and there is no inbound TCP listener by default.

## Discovery

- `nod capabilities` lists every machine-facing operation.
- `nod capabilities --json` returns the catalog in the standard envelope,
  including each operation's `id`, `title`, `description`, `group`, `effect`,
  `scope`, `idempotency`, `open_world`, `long_running`, `streaming_events` and
  `mcp_exposed` fields.
- `nod --help` and `nod <command> --help` show human CLI usage.
- JSON Schemas for operation inputs, outputs and envelopes are generated from
  the Rust DTOs (JSON Schema 2020-12) and committed under
  `docs/reference/schemas/`. Envelope output schemas keep a root
  `"type": "object"` alongside the success/error branches for legacy MCP
  `outputSchema` compatibility.

The v1 catalog contains 33 operations. Operation ids are stable names such as
`fleet_status`, `fleet_plan`, `deploy_apply`, `sync_status`, `daemon_status`,
`daemon_metrics`, `daemon_ownership`, `daemon_events`, `coordinator_status`,
`coordinator_nodes`, `coordinator_queue`, `coordinator_leases`, `store_pull`,
`store_serve` and `cache_serve`. They are also the MCP tool names.
`open_world` is true for operations that may interact with external entities —
node peers, Nix builds or the store, provider APIs or remote daemon endpoints —
and false only for purely local metadata, audit or catalog operations.

## Output contract

Every `--json` command writes exactly one envelope to stdout:

```json
{
  "schema_version": 1,
  "ok": true,
  "operation": "fleet_status",
  "data": { "hosts": [] }
}
```

```json
{
  "schema_version": 1,
  "ok": false,
  "operation": "deploy_apply",
  "error": {
    "kind": "busy",
    "code": "host.busy",
    "message": "deployment lock is held on web-01",
    "retryable": true,
    "hint": null,
    "details": { "host": "web-01" }
  }
}
```

`ErrorBody` has `kind`, `code`, `message`, `retryable`, optional `hint` and
optional `details`. `code` defaults to the kind string; specific codes include
`daemon.unavailable`, `daemon.starting`, `daemon.busy`, `daemon.paused`,
`daemon.draining`, `daemon.version_mismatch`, `daemon.protocol_error`,
`daemon.cursor_expired`, `daemon.subscription_lagged`, `control.unauthorized`,
`mcp.read_only`, `host.busy`, `scope.required`, `scope.unknown_host`,
`ownership.scope_mismatch`, `ownership.overlap`, `policy.denied`,
`policy.window_closed`, `policy.max_hosts`, `policy.approval_required`,
`policy.approval_invalid`, `plan.required`, `plan.mismatch` and
`plan.unsupported`. `daemon.subscription_lagged` is the error form of a lagged
follow-stream close, not a unary operation error. Invalid input failures use
kind `invalid_input` and its default code `invalid_input` (exit 2).

Error kinds are `invalid_input`, `config`, `evaluation`, `deployment`,
`health_check`, `auth`, `secret`, `refused`, `provider`, `rate_limited`,
`unavailable`, `busy`, `not_found`, `protocol` and `internal`.

Policy and plan refusals (`policy.*`, `plan.*`, `ownership.*`) have kind
`refused` and exit code 3. `policy.window_closed` is retryable and carries
`details.next_open` as an RFC 3339 timestamp; `policy.approval_invalid` carries
`details.reason` (`not_found`, `used`, `expired`, `capability_mismatch`,
`plan_mismatch`, `not_approver`, `self_approval` or `io`). Human output for a
closed window also includes `next_open`.

### Exit codes

| Code | Meaning | Kinds |
|---|---|---|
| 0 | Success | — |
| 1 | Operation failure | `evaluation`, `deployment`, `health_check`, `auth`, `secret`, `provider`, `rate_limited`, `internal` |
| 2 | Invalid input or configuration | `invalid_input`, `config`, `not_found` |
| 3 | Refused before acting | `refused` |
| 4 | Unavailable, busy or incompatible | `unavailable`, `busy`, `protocol` |

Retryability is carried in `error.retryable` (`rate_limited`, `unavailable`,
`busy`, `health_check` and `policy.window_closed` are retryable; `auth` is
not). Branch on `kind`, `code` and `retryable`, not on message text.

### Streams and flags

- stdout carries only the result. Logs always go to stderr.
- `--json` prints one envelope on stdout for success and failure; the exit
  code is still set. Without `--json`, human output goes to stdout and errors
  to stderr.
- `--json-stream` prints NDJSON for the eleven streaming operations
  (`fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`,
  `rollback_apply`, `sync_plan`, `sync_apply`, `provider_plan`,
  `provider_apply`, `store_pull`, `store_serve`) and for the CLI-only
  `nod daemon events --follow` mode;
  `daemon_events` itself has `streaming_events: false` and MCP never follows.
  Event lines are `{"type":"event","record":<EventRecord>}` and normally the
  final line is `{"type":"result", ...envelope fields...}`. With `nod daemon
  events --follow`, `--json` and `--tail`/`--limit` are rejected as
  `invalid_input`; a `shutdown` close exits 0 without a final result line,
  while a `lagged` close emits a final result error line
  (`daemon.subscription_lagged`, exit 4).
- `--log-format text|json` selects the stderr log format; `--color
  auto|always|never` selects the color policy; `-v`/`-q` control verbosity.
- `--policy PATH` (global, env `NOD_POLICY`) selects a governance policy file;
  it overrides `.nod.toml` `[defaults].policy`. `NOD_STATE_DIR` overrides the
  default governance state directory (`/var/lib/nod`).
- Broken pipes end the process cleanly.

All public timestamps are RFC 3339 UTC strings (JSON Schema `format:
date-time`). Audit entries (v4) have `at`, `host`, `operation` (open validated
operation ids such as `deploy`, `rollback`, `sync`, `provider`, `reconcile`,
`approval`, `store`, `cli` or a plugin id), `outcome`, and optional
`revision`, `duration_ms`, `detail`, `actor` (`uid`, `user`, `groups`) and
`run_id`. Daemon-signed entries also carry `version`, `seq`, `prev_hash`,
`hash`, `signature` and `key_id`. The audit log is the daemon-private signed
chain at `<state-dir>/private/audit.jsonl`; legacy per-user JSON history files
are not used.

## Scope rules

Most fleet operations take a target scope:

```json
{ "target": null, "tag": null, "role": null, "all": false }
```

`target` is a host name or glob; `tag` and `role` filter; selecting every host
requires `all: true`. Roles are open validated metadata labels (not a fixed
enum); `--role` matches any role in a host's role list, case-insensitively.
Capabilities, not roles, decide what a node may execute or authorize. Scope
kinds:

| Scope | Rule |
|---|---|
| `none` | No target selection; passing a scope is rejected |
| `optional` | Empty scope is allowed and means all (for `fleet_status`, `sync_status`) |
| `required` | An explicit selection is mandatory; the operation never guesses a fleet default |
| `single_host` | Exactly one host must be selected (`rollback_apply`) |

Validation is central and shared by CLI and MCP. Missing scope returns
`scope.required` (`invalid_input`, exit 2); an unknown host returns
`scope.unknown_host` (`not_found`, exit 2). Required-scope operations such as
`fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`, `sync_plan` and
`sync_apply` never default to all hosts.

## Governance policy and approvals

Every catalog operation is authorized against the loaded policy after resolving
hosts and before any build or mutation. With no policy file loaded, everything
is allowed. A policy is a TOML document with version 1, a `default` effect
(`allow`, `deny` or `require_approval`), `approvers` actor patterns and
ordered `rules`. Rules are first-match in file order; no match uses the
default. A rule matches actor patterns (`*`, `user:<name>`, `uid:<n>`,
`group:<name>`), capability globs and an optional scope (`hosts` globs,
`tags`, `roles`); every resolved host must match every specified scope
dimension, and a restricted scope never matches an empty host set.

Rule fields are `id`, `actors`, `capabilities`, optional `scope`, `effect`,
`require_plan`, `max_hosts`, `windows`, `canary_hold_secs` and
`require_canary_healthy`. Windows use `days` (`Mon`..`Sun`), `start`/`end`
(`HH:MM`, same-day, end after start) and an IANA `timezone`. A closed window
returns `policy.window_closed` with `next_open`; exceeding `max_hosts` returns
`policy.max_hosts`. Unknown fields and malformed rules/windows fail at load
time.

Policy path precedence: global `--policy`/`NOD_POLICY` > `.nod.toml`
`[defaults].policy` (relative to the config file) > none. The daemon accepts
`--policy` and the NixOS module exposes `policyFile`.

Destructive operations accept plan binding and approvals:

- `deploy_apply`, `sync_apply` and `provider_apply` take optional `plan_hash`
  and `approval_id`; `rollback_apply` takes only `approval_id`.
- `fleet_plan` returns `plan_hash`; `sync_plan` returns `plan_hash` on the
  report; `provider_plan` returns `plan_hash`. Digests are deterministic
  `sha256:<hex>` over canonical JSON. Plan verification runs before approval
  consumption and before any mutation.
- Missing required plan is `plan.required`; a mismatched plan is
  `plan.mismatch`; a rollback under `require_plan` is `plan.unsupported`.
- A policy `require_approval` without an approval id is
  `policy.approval_required`.

Approvals are created by the CLI-only operator commands:

```text
nod approve --capability <id> --plan-hash <hash> [--ttl 15m] [--state-dir PATH]
nod approvals [--state-dir PATH]
```

`--ttl` accepts `<n>s|m|h|d`. `approve` requires a policy and requires the
current process actor to match the policy's `approvers`. Plan binding comes
from the catalog descriptor: `deploy_apply`, `sync_apply` and `provider_apply`
require a plan hash; `rollback_apply` and `provider_rollback` forbid one;
open/plugin operation ids accept an optional plan hash. An approval is
single-use, bound to its capability and plan hash, expires, and is rejected if
the approver is the requester (self-approval). Approvals are daemon-mediated;
the daemon stores them in `<state-dir>/private/approvals.json` (mode 0600,
atomic replace). Without a mandatory system policy the embedded CLI may use the
same private-store layout locally; legacy shared-file approval files are
rejected. The default state directory is `NOD_STATE_DIR` or `/var/lib/nod`.

The daemon evaluates policy for unattended sweeps and provider runs with its
service actor and an empty host list (host-scoped rules do not match). A deny,
closed window, approval requirement or plan requirement does not start the
activity; the runtime emits `cycle_deferred { reason, until }` and reschedules
to `next_open` or the normal interval. Approval/plan requirements in daemon
rules are deferrals because an unattended run cannot satisfy them.

## Safe workflow

1. **Observe**: `fleet_status`, `sync_status`, `provider_status`,
   `daemon_status`, `daemon_metrics`, `daemon_ownership`.
2. **Plan, diff or drift** (read-only, no activation):
   `fleet_plan`, `fleet_diff`, `fleet_drift`, `sync_plan` (`nod sync --once
   --dry-run` / `--plan`), `provider_plan` (`nod reconcile <provider>`).
3. **Apply** only after the preview matches intent:
   `deploy_apply` (`nod switch|test|boot`), `rollback_apply` (`nod rollback`),
   `sync_apply` (`nod sync --once`), `provider_apply` (`nod reconcile
   <provider> --apply`).

Effects are explicit: `read_only`, `state_changing` or `destructive`;
idempotency is `pure`, `idempotent` or `non_idempotent`. `rollback_apply`
streams `deployment_started` with action `rollback`, which is internal and
event-only; CLI `--action` accepts only `switch`, `test` or `boot`. Plan and
apply are separate operations; do not treat a plan as a deployment. A
concurrent deployment on the same host fails fast with `host.busy` (retryable,
exit 4) because activations are serialized by the target-side lock
`/run/nod/deploy.lock`. Health verification during a deployment reports
`Unverified` rather than a false verdict.

Canary rollouts (`--strategy canary`) support `--canary-hold-secs SECS` and
`--require-canary-healthy` on `switch`, `test`, `boot`, `sync` and `daemon`
(module options `canaryHoldSecs`, `requireCanaryHealthy`). Policy canary
constraints combine as a minimum hold (`max`) and an additive health
requirement (`||`). After a successful first canary wave, the gate sleeps the
hold when non-zero, re-observes health, emits one `gate_evaluated { gate:
"canary", passed, detail }` and, when the health requirement is on, accepts
only `Healthy`. A failed gate aborts promotion, sets `aborted: true` and
`abort_reason: "canary gate failed: ..."`, and leaves the canary deployed (no
automatic rollback). `deploy_apply` returns a deployment error with the output
in details; sync marks the cycle failed and reports remaining changed hosts as
`Skipped` with detail `not promoted: ...`. `abort_reason` is `null` in JSON
when absent.

`sync_status` accepts `{ "offline": true }` to skip the remote head check;
`remote_revision` and `behind` are then `null`.

## Providers and settings

Provider settings are validated by the core against the handshake
`settings_schema` (JSON Schema 2020-12) before observe/plan/apply; a
missing/null/empty schema allows any settings. Failures are provider errors
with a path such as `settings/baseUrl`. `nod provider schema <command>` prints
the schema and `nod provider test` validates settings, manifest agreement and
protocol conformance. Manifest agreement checks name, protocol, operations,
required permissions and ownership; capability equality between manifest and
handshake is not enforced (the authentik manifest mismatch is observed but not
enforced by that check; runtime capability checks use the handshake).

The generic HTTP provider is packaged as `nod-provider-http`
(`providers/http/`, manifest name `http`, capabilities `[]`, ownership
`marker`). Its settings require `baseUrl` and a `resources` map (each kind
configures list/create/update/delete methods and paths, plus optional
`idField`, `listField`, `ownedField`, `ownedValue` and `includeIdInBody`),
with optional `tokenEnv` and literal `headers`. Unconfigured `ownedField`
means every observed resource is `owned: false`; `ownedField`/`ownedValue`
mark ownership. HTTP 401/403 maps to `auth`, 429 to `rate-limited` (numeric
`Retry-After` becomes `retry_after_secs`), 5xx/transport/invalid JSON to
`transient`, other non-2xx to `config`, and malformed response shape to
`protocol`. Apply reports per-change `error` objects with the retry hint and
deduplicated `auth`/`rate-limited` conditions; `Condition` has only `kind` and
`message`, while `ProviderError` carries `retry_after_secs`.

## Daemon observation and control

The daemon runs via `nod daemon [SYNC FLAGS] [--socket PATH] [--policy PATH]
[--event-notify COMMAND]` and exposes its state over a Unix socket (default
`/run/nod/daemon.sock`).

Startup order is fixed: validate options, acquire the sync lock, bind and
serve the control socket with lifecycle `starting`, run the ownership
preflight, run the local self-check, load providers, then set lifecycle
`running` and emit `daemon_started`. The ownership preflight discovers the
fleet and refuses startup with `ownership.scope_mismatch` when the self host's
declared daemon scope differs from the runtime scope, or `ownership.overlap`
(with sorted conflicting hosts in details) when the runtime scope may overlap
another enabled declared daemon. Discovery failure fails closed with a config
error. A refusal emits `daemon_stopped` (not `daemon_started`), flushes the
journal, removes the socket and releases the lock.

- **Status**: `nod daemon status [--host HOST | --all] [--socket PATH]` returns
  `{ "snapshot": RuntimeSnapshot }` with instance id, pid, version, lifecycle
  (`starting|running|draining`), `paused`, current `activity`, `schedule`,
  `providers`, `last_cycle`, `pending_trigger`, `last_gate`, `metrics`,
  `scope`, `repo`, `branch`, `flake_path` and `state_dir`.
- **Metrics**: `nod daemon metrics [--host HOST] [--socket PATH] [--format
  prometheus|json]` returns `{ "metrics": RuntimeMetrics }`. Metrics include
  cycle, host, provider, gate and event counters plus
  `last_cycle_duration_ms` and `uptime_secs`. Prometheus text uses
  `nod_<name>_total` counters and gauges `nod_last_cycle_duration_ms` and
  `nod_uptime_seconds`; `--format json` or global `--json` emits the envelope.
- **Ownership**: `nod daemon ownership [--flake PATH]` reports every declared
  daemon endpoint (host, enable, socket, scope, is_self) in sorted host order
  and pairwise conservative overlap conflicts among enabled declarations.
- **Events**: `nod daemon events [--host HOST] [--socket PATH] [--after CURSOR]
  [--tail N] [--limit N] [--follow]`. In the catalog/MCP input `target` is
  optional and defaults to the local daemon target. A cursor is the string
  `"<instance_id>:<seq>"`. `after` and `tail` are mutually exclusive; `tail`
  defaults to 100; `limit` defaults to 100 and caps at 1000. An expired or
  rotated cursor returns `daemon.cursor_expired` with available cursor bounds.
  Event kinds include `daemon_*`, `cycle_*`, `cycle_deferred`,
  `gate_head_changed`, `gate_evaluated`, `deployment_*`, `host_state_changed`,
  `provider_*`, `operation_started`, `operation_progress` and
  `operation_finished`. `--follow` is CLI-only and is not an MCP tool; the
  catalog operation `daemon_events` has `streaming_events: false` and MCP never
  follows. `--json` and `--tail`/`--limit` with `--follow` are rejected as
  `invalid_input`. With `--json-stream`, event lines are emitted; a `shutdown`
  close exits 0 without a final result line, while a `lagged` close emits a
  final result error line (`daemon.subscription_lagged`, unavailable,
  retryable, exit 4).
- **Control**: `nod daemon trigger|pause|resume|reload|drain [--host HOST]
  [--socket PATH]`. `trigger` returns `started` when idle or `queued` when an
  activity is running (one coalesced pending trigger); it fails with
  `daemon.paused`, `daemon.draining` or `daemon.starting` otherwise. Pause is
  runtime-only and not persisted; the active activity finishes and the gate
  keeps running. Resume reevaluates due work while respecting backoff. `reload`
  returns `{ "providers": N }` and fails with `daemon.busy` while an activity
  runs (SIGHUP defers a reload until idle). `drain` and SIGTERM/SIGINT finish
  the active activity, flush the journal, remove the socket, release the lock
  and exit 0; status and events remain served while draining.
- **Event notify**: `--event-notify COMMAND` (module option `eventNotify`)
  invokes `sh -c COMMAND` asynchronously for each `EventRecord` with one JSON
  line on stdin. Delivery uses a bounded 256-record queue, drops records with a
  warning when full, ignores hook output, logs failures, times out a hook after
  30 seconds, and drains for up to two seconds on shutdown.
- **Dashboard**: `nod dashboard` has Matrix, Details, Logs and Daemon panes
  (Tab cycles all four). The Daemon pane refreshes the local daemon socket
  about once per second with 500 ms timeouts, showing lifecycle, activity,
  schedule, metrics, providers, last cycle and up to six recent events, or
  `Daemon not running` with a diagnostic when unavailable.

Control subcommands accept `--flake PATH` (default `.`) to resolve host
inventory. `--socket` is optional on control subcommands: a named host falls
back to its configured `nod_config.daemon.socket`; local targets default to
`/run/nod/daemon.sock`. Remote daemon control is not tunnelled over SSH or the
local socket; use node capabilities through the node protocol instead. Local
or no host uses the socket directly. `--all` queries inventory hosts whose
host `nod_config` has `daemon.enable == true` on each configured
`daemon.socket` and reports per-host errors in the data (exit 0 if the query
ran); overlapping repo, branch and scope combinations produce warnings.
Unknown hosts are `scope.unknown_host` (`not_found`, exit 2); unreachable hosts
or a missing daemon are `unavailable` (exit 4).

`state.json` and the event journal (`events.jsonl`, rotated at 8 MiB with three
archives) live under `<state-dir>/shared`; daemon-private state lives under
`<state-dir>/private`. Both are internal, not a public contract. Legacy
pre-layout files at the state root are rejected. Deleting `state.json` costs
one drift check.

The NixOS module (`modules/nixos/default.nix`) exposes `options.nod.daemon`,
including `policyFile`, `eventNotify`, `canaryHoldSecs`,
`requireCanaryHealthy`, `targets`, `all`, `tag`, `role` and the existing
endpoint/sync/service options. The rendered `nod-daemon` service has a PATH
with bash, coreutils, gawk, git and nix.

## Coordinator observation

A coordinator worker persists its snapshot at
`<state-dir>/shared/coordinator-state.json` (shared, atomic replace). The
read-only catalog operations `coordinator_status`, `coordinator_nodes`,
`coordinator_queue` and `coordinator_leases` read that snapshot and are also
available as CLI commands:

```text
nod coordinator status [--state-dir PATH]
nod coordinator nodes [--tenant NAME] [--online true|false] [--state-dir PATH]
nod coordinator queue [--node-id HEX] [--state pending|acked|failed] [--state-dir PATH]
nod coordinator leases [--node-id HEX] [--state active|expired|revoked|conflict|stale_epoch|offline|failed] [--state-dir PATH]
```

Without `--state-dir`, the commands use `NOD_STATE_DIR` or the configured
state root. The coordinator worker library (node registry/presence, versioned
desired-state offline queue, authority leases, fleet capability routing and
audit collection) and the minimal Iroh/TLS test harness live in the
`nod-coordinator` crate; they are not a SaaS control-plane product.

Node config `[audit.forward]` enables signed audit forwarding to a configured
`[peers.<name>]` target over Iroh: `peer` (unset disables forwarding),
`interval_secs` (default 5), `max_records` (default 64, range 1..=1024),
`retry_backoff_secs` (default 5) and `max_backoff_secs` (default 300, at least
the initial backoff). The NixOS module exposes the same settings under
`options.nod.audit.forward`. Forwarding retries the same unacknowledged batch
with bounded backoff, buffers while the coordinator is offline and attempts
one final flush on daemon shutdown.

## MCP server

Start the stdio MCP server:

```text
nod mcp [--flake PATH] [--read-only]
```

It builds the application context from the effective flake, binds the local
daemon client (default socket) and speaks MCP over stdio.
Each client spawns a stateless per-agent process bound to one flake; stdout is
protocol only and logs go to stderr. Global governance flags such as
`--policy` apply before the `mcp` subcommand.

- **Tools**: all catalog operations except `capabilities_list` (32 tools; 18
  remain with `--read-only`), in deterministic order, with the operation id as
  the tool name. `capabilities_list` is not a tool: calling it returns an
  unknown-tool JSON-RPC invalid params error. Input and output schemas match
  the catalog; `outputSchema` is the envelope schema (root `type: object`).
  Annotations derive from the catalog: `readOnlyHint` for `read_only`,
  `destructiveHint` for `destructive`, `idempotentHint` for pure or idempotent,
  `openWorldHint` from `open_world` (true for host, build, provider and daemon
  tools; false for `audit_list`, `approval_request` and the `coordinator_*`
  tools among the exposed tools). Descriptions state scope requirements and
  side effects. Read-only tools include `daemon_metrics`, `daemon_ownership`
  and the `coordinator_*` tools.
- **Calls**: success returns `isError: false`, `structuredContent` set to the
  envelope object, and a text block with the pretty JSON envelope. Invalid
  input or an operation error returns `isError: true` with the error envelope
  (`invalid_input` for parse/validation failures). An unknown tool (including
  `capabilities_list`) is a JSON-RPC invalid-params protocol error. Scope
  validation is the same as the CLI.
- **Read-only mode**: `--read-only` removes mutating tools from `tools/list`
  and rejects calls to them with `isError: true` and an error envelope
  (`refused`, code `mcp.read_only`, retryable false, exit 3).
- **Resources**: `nod://guide` (this guide) and `nod://capabilities` (the
  catalog JSON). There are no resource subscriptions and no prompts in v1.
- **Long-running tools and progress**: tools execute synchronously and return
  the final envelope. If the client supplies a progress token, the server
  forwards emitted operation/deployment/cycle events as MCP
  `notifications/progress` messages with that token, a strictly increasing
  numeric progress value and a short message (`operation_started`,
  `operation_progress`, `operation_finished`, or the event kind). The final
  result is unchanged; a failed notification is logged at debug level and
  never fails the call. MCP Tasks are out of scope in v1; the asynchronous path
  is `daemon_trigger` followed by `daemon_events`. `daemon_events` has no
  follow mode in MCP; it is a non-streaming tool (`streaming_events: false`),
  and `nod daemon events --follow --json-stream` is CLI-only.

Minimal MCP client configuration:

```json
{
  "mcpServers": {
    "nod": {
      "command": "nod",
      "args": ["mcp", "--flake", "/path/to/flake", "--read-only"]
    }
  }
}
```

## Examples

Discover the contract:

```text
nod capabilities --json
```

Preview and apply a deployment:

```text
nod status --all --json
nod plan web-01 --json
nod diff web-01 --json
nod drift web-01 --json
nod switch web-01 --json
```

Use a governance policy, plan binding and an approval:

```text
nod --policy policy.toml plan web-01 --json
nod --policy policy.toml approve --capability deploy_apply --plan-hash sha256:... --ttl 15m
nod --policy policy.toml switch web-01 --plan-hash sha256:... --approval-id <id> --json
```

Observe and control a daemon:

```text
nod daemon status --json
nod daemon metrics --format prometheus
nod daemon ownership --json
nod daemon events --tail 50 --json
nod daemon events --after "<instance_id>:<seq>" --limit 100 --json
nod daemon trigger --json
nod daemon pause --json
nod daemon resume --json
nod daemon drain --json
```

Stream a deployment or provider plan:

```text
nod switch web-01 --json-stream
nod reconcile example --json-stream
```

## Intentionally not exposed

The following stay CLI-only and are never MCP tools or catalog operations:
`exec`, `dashboard`, `iso`, `init`, `gc`, `update`, `secrets rekey`,
`approve` and `approvals`. There is no generic shell, interactive PTY or
MCP-exposed command tool; the optional node `exec.command` capability is
argv-only, disabled by default and policy/approval gated. There is no inbound
TCP listener; node-to-node communication uses the nod node protocol over Iroh
(with an optional TLS gateway fallback). MCP exposes no tasks, prompts,
resource subscriptions or HTTP/SSE transport; progress notifications are
supported only when a client supplies a progress token. Secrets are never
included in outputs, logs or error envelopes.
