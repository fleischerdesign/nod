# nod Agent Guide

`nod` is a Universal Nix Orchestration & Deployment Engine. It discovers hosts
from a Nix flake, plans and applies deployments, reconciles providers, and runs
a GitOps daemon. This guide is the operating contract for AI agents using the
CLI or the MCP server (`nod mcp`). It is self-contained; the machine contract
is schema version 1.

The core knows nothing about any agent vendor. The CLI, the MCP server, the
Unix-socket control server and the SSH bridge are thin adapters over the same
typed operations. SSH is the only remote transport; there is no TCP listener.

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

Operation ids are stable names such as `fleet_status`, `fleet_plan`,
`deploy_apply`, `sync_status`, `daemon_status` and `daemon_events`. They are
also the MCP tool names. `open_world` is true for operations that may interact
with external entities — SSH hosts, Nix builds or the store, provider APIs or
remote daemon endpoints — and false only for purely local metadata, audit or
catalog operations.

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
`mcp.read_only`, `host.busy`, `scope.required` and `scope.unknown_host`.
`daemon.subscription_lagged` is the error form of a lagged follow-stream close,
not a unary operation error. Invalid input failures use kind `invalid_input`
and its default code `invalid_input` (exit 2).

Error kinds are `invalid_input`, `config`, `evaluation`, `deployment`,
`health_check`, `auth`, `secret`, `refused`, `provider`, `rate_limited`,
`unavailable`, `busy`, `not_found`, `protocol` and `internal`.

### Exit codes

| Code | Meaning | Kinds |
|---|---|---|
| 0 | Success | — |
| 1 | Operation failure | `evaluation`, `deployment`, `health_check`, `auth`, `secret`, `provider`, `rate_limited`, `internal` |
| 2 | Invalid input or configuration | `invalid_input`, `config`, `not_found` |
| 3 | Refused before acting | `refused` |
| 4 | Unavailable, busy or incompatible | `unavailable`, `busy`, `protocol` |

Retryability is carried in `error.retryable` (`rate_limited`, `unavailable`,
`busy` and `health_check` are retryable; `auth` is not). Branch on `kind`,
`code` and `retryable`, not on message text.

### Streams and flags

- stdout carries only the result. Logs always go to stderr.
- `--json` prints one envelope on stdout for success and failure; the exit
  code is still set. Without `--json`, human output goes to stdout and errors
  to stderr.
- `--json-stream` prints NDJSON only for streaming operations (`deploy_apply`,
  `rollback_apply`, `sync_plan`, `sync_apply`) and for the CLI-only `nod daemon
  events --follow` mode; `daemon_events` itself has `streaming_events: false`
  and MCP never follows. Event lines are `{"type":"event","record":<EventRecord>}`
  and normally the final line is `{"type":"result", ...envelope fields...}`.
  With `nod daemon events --follow`, `--json` and `--tail`/`--limit` are
  rejected as `invalid_input`; a `shutdown` close exits 0 without a final
  result line, while a `lagged` close emits a final result error line
  (`daemon.subscription_lagged`, exit 4).
- `--log-format text|json` selects the stderr log format; `--color
  auto|always|never` selects the color policy; `-v`/`-q` control verbosity.
- Broken pipes end the process cleanly.

All public timestamps are RFC 3339 UTC strings (JSON Schema `format:
date-time`). Audit entries (v2) have `at`, `host`, `operation`
(`deploy|rollback|sync|provider|reconcile`), `outcome`, and optional
`revision`, `duration_ms` and `detail`.

## Scope rules

Most fleet operations take a target scope:

```json
{ "target": null, "tag": null, "role": null, "all": false }
```

`target` is a host name or glob; `tag` and `role` filter; selecting every host
requires `all: true`. Scope kinds:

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

## Safe workflow

1. **Observe**: `fleet_status`, `sync_status`, `provider_status`,
   `daemon_status`.
2. **Plan, diff or drift** (read-only, no activation):
   `fleet_plan`, `fleet_diff`, `fleet_drift`, `sync_plan` (`nod sync --once
   --dry-run` / `--plan`), `provider_plan` (`nod reconcile <provider>`).
3. **Apply** only after the preview matches intent:
   `deploy_apply` (`nod switch|test|boot`), `rollback_apply` (`nod rollback`),
   `sync_apply` (`nod sync --once`), `provider_apply` (`nod reconcile
   <provider> --apply`).

Effects are explicit: `read_only`, `state_changing` or `destructive`;
idempotency is `pure`, `idempotent` or `non_idempotent`. `deploy_apply`,
`rollback_apply`, `sync_plan` and `sync_apply` stream events with
`--json-stream`. `rollback_apply` streams `deployment_started` with action
`rollback`, which is internal/event-only; CLI `--action` accepts only
`switch`, `test` or `boot`. Plan and apply are separate operations; do not
treat a plan as a deployment. A concurrent deployment on the same host fails
fast with `host.busy` (retryable, exit 4) because activations are serialized
by the target-side lock `/run/nod/deploy.lock`. Health verification during a
deployment reports `Unverified` rather than a false verdict.

`sync_status` accepts `{ "offline": true }` to skip the remote head check;
`remote_revision` and `behind` are then `null`.

## Daemon observation and control

The daemon runs via `nod daemon [SYNC FLAGS] [--socket PATH]` and exposes its
state over a Unix socket (default `/run/nod/daemon.sock`).

- **Status**: `nod daemon status [--host HOST | --all] [--socket PATH]` returns
  `{ "snapshot": RuntimeSnapshot }` with instance id, pid, version, lifecycle
  (`starting|running|draining`), `paused`, current `activity`, `schedule`,
  `providers`, `last_cycle`, `pending_trigger`, `last_gate`, `scope`, `repo`,
  `branch`, `flake_path` and `state_dir`.
- **Events**: `nod daemon events [--host HOST] [--socket PATH] [--after CURSOR]
  [--tail N] [--limit N] [--follow]`. In the catalog/MCP input `target` is
  optional and defaults to the local daemon target. A cursor is the string
  `"<instance_id>:<seq>"`. `after` and `tail` are mutually exclusive; `tail`
  defaults to 100; `limit` defaults to 100 and caps at 1000. An expired or
  rotated cursor returns `daemon.cursor_expired` with available cursor bounds.
  `--follow` is CLI-only and is not an MCP tool; the catalog operation
  `daemon_events` has `streaming_events: false` and MCP never follows. `--json`
  and `--tail`/`--limit` with `--follow` are rejected as `invalid_input`. With
  `--json-stream`, event lines are emitted; a `shutdown` close exits 0 without
  a final result line, while a `lagged` close emits a final result error line
  (`daemon.subscription_lagged`, unavailable, retryable, exit 4).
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

Control subcommands accept `--flake PATH` (default `.`) to resolve remote host
profiles. `--socket` is optional on control subcommands: a named host falls
back to its configured `nod_config.daemon.socket`; local targets default to
`/run/nod/daemon.sock`. `--host` resolves the host's SSH profile and runs the
hidden `nod daemon bridge --socket PATH` over SSH; `local` or no host uses the
socket directly. `--all` queries inventory hosts whose host `nod_config` has
`daemon.enable == true` on each configured `daemon.socket` and reports
per-host errors in the data (exit 0 if the query ran); overlapping repo,
branch and scope combinations produce warnings. Unknown hosts are
`scope.unknown_host` (`not_found`, exit 2); unreachable hosts or a missing
daemon are `unavailable` (exit 4).

`state.json` is internal reconciler memory, not a public contract. The public
observation contract is the snapshot and the event journal (`events.jsonl`,
rotated at 8 MiB with three archives). Deleting `state.json` costs one drift
check.

## MCP server

Start the stdio MCP server:

```text
nod mcp [--flake PATH] [--read-only]
```

It builds the application context from the effective flake, binds the daemon
client (local default socket plus SSH for hosts) and speaks MCP over stdio.
Each client spawns a stateless per-agent process bound to one flake; stdout is
protocol only and logs go to stderr.

- **Tools**: all catalog operations except `capabilities_list` (21 tools; 12
  remain with `--read-only`), in deterministic order, with the operation id as
  the tool name. `capabilities_list` is not a tool: calling it returns an
  unknown-tool JSON-RPC invalid params error. Input and output schemas match
  the catalog; `outputSchema` is the envelope schema (root `type: object`).
  Annotations derive from the catalog: `readOnlyHint` for `read_only`,
  `destructiveHint` for `destructive`, `idempotentHint` for pure or idempotent,
  `openWorldHint` from `open_world` (true for host, build, provider and daemon
  tools; false only for `audit_list` among the exposed tools). Descriptions
  state scope requirements and side effects.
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
- **Long-running tools**: execute synchronously and return the final
  envelope; progress notifications are not wired in v1. MCP Tasks are out of
  scope in v1; the asynchronous path is `daemon_trigger` followed by
  `daemon_events`. `daemon_events` has no follow mode in MCP; it is a
  non-streaming tool (`streaming_events: false`), and `nod daemon events
  --follow --json-stream` is CLI-only.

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

Observe and control a daemon:

```text
nod daemon status --json
nod daemon events --tail 50 --json
nod daemon events --after "<instance_id>:<seq>" --limit 100 --json
nod daemon trigger --json
nod daemon pause --json
nod daemon resume --json
nod daemon drain --json
```

Read a daemon's events over SSH:

```text
nod daemon events --host web-01 --follow --json-stream
```

Stream a deployment:

```text
nod switch web-01 --json-stream
```

## Intentionally not exposed

The following stay CLI-only and are never MCP tools or catalog operations:
`exec`, `ssh`, `repl`, `dashboard`, `bootstrap`, `iso`, `init`, `gc`,
`update` and `secrets rekey`. There is no generic shell, exec or interactive
tool. There is no TCP listener; remote control is SSH-only. MCP exposes no
tasks, prompts, resource subscriptions or progress notifications in v1, and
has no HTTP/SSE transport. Secrets are never included in outputs, logs or
error envelopes.
