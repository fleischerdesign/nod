# ADR-049: MCP Adapter (`nod mcp`)

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. MCP now exposes 59 tools from the 60-operation catalog (30 read-only including `pull_status` and read-only build inspection) and resolves policy/agent tokens per call (ADR-058, 059, 062, 075–083).

- **Status:** Accepted
- **Date:** 2026-12-21
- **Deciders:** maintainers
- **Related:** ADR-047 (machine interface contract), ADR-048 (daemon runtime and control protocol), ADR-050 (fleet ownership and deployment locks), ADR-051 (governance policy), ADR-053 (observability and MCP progress), [mcp-server.spec.md](../spec/mcp-server.spec.md)

## Context

AI agents and MCP-capable clients need to observe and control a `nod` fleet
without shell access or vendor-specific glue. The operation catalog, typed
inputs and outputs, error envelopes, exit-code semantics and daemon client
port now exist in the application layer (ADR-047, ADR-048). An MCP server can
therefore be a thin adapter over the same operations rather than a second
implementation.

The adapter must preserve the least-authority principle: read-only by
default where possible, no generic shell/exec/ssh/repl/dashboard tools,
explicit scope for mutating operations, and plan separate from apply. It must
not corrupt its stdio protocol stream with logs or human output.

## Decision

### 1. Official Rust SDK and manual catalog-driven handler

`nod mcp` uses the official Rust SDK `rmcp` 3.x with the `server`,
`transport-io` and `schemars` features. `rmcp` negotiates MCP `2026-07-28` and
legacy `2025-11-25`. The server implements a manual `ServerHandler` driven by
the capability catalog in `application/catalog.rs`; no per-tool macro list is
maintained. This avoids tool/annotation drift between the CLI contract and
MCP.

Transport is stdio. stdout is protocol only; logs and diagnostics go to
stderr. `commands/mcp.rs` holds the adapter.

### 2. Entry point and context

```text
nod mcp [--flake PATH] [--read-only]
```

The command builds `AppContext` from the effective flake and binds the daemon
client: local default socket for the local host and SSH for remote hosts, as
defined by the `DaemonTarget`/daemon client port (ADR-048). `--read-only`
filters mutating tools from `list_tools` and rejects calls to them with a tool
execution error (`isError: true`) carrying the `mcp.read_only` envelope (kind
`refused`, retryable false, exit 3 if mapped to a CLI exit).

### 3. Tools

`list_tools` returns tools in deterministic order. Tool name is the capability
id; `title` and `description` come from the catalog; `inputSchema` is the
schema of the capability input; `outputSchema` is the schema of
`Envelope<Output>`, whose root carries `"type": "object"` for legacy MCP
`outputSchema` compatibility. Tool descriptions state scope requirements and
side effects.

MCP annotations derive mechanically from catalog fields:

| Annotation | Derivation |
|---|---|
| `readOnlyHint` | `effect == read_only` |
| `destructiveHint` | `effect == destructive` |
| `idempotentHint` | `idempotency != non_idempotent` |
| `openWorldHint` | `open_world` (true when the operation may interact with external entities such as SSH hosts, Nix builds/store, provider APIs or remote daemon endpoints; false only for purely local metadata, audit or catalog operations) |

All catalog entries are exposed except `capabilities_list` (currently 57
tools from the 60-operation catalog; originally 23 tools from 24 operations).
`capabilities_list` is not a tool; calling it returns an unknown-tool JSON-RPC
invalid params error. Among the exposed tools, `openWorldHint` is true except
for purely local operations such as `audit_list`, `approval_request`,
`coordinator_*`, `pull_status`, read-only `build_status`/`build_builders`/
`build_queue`/`build_leases` and local cache admin/verify/key/scrub tools
(`build_plan` and `build_cancel` are open-world). With `--read-only`, the
read-only tools remain (currently 29, including `daemon_metrics`,
`daemon_ownership`, `daemon_fleet_status`, `pull_status`, `build_plan`,
`build_status`, `build_builders`, `build_queue` and `build_leases`; originally
14). `build_cancel` is destructive and filtered out. `exec`, `ssh`, `repl`,
`dashboard` and other CLI-only commands are never tools; there is no
interactive or shell tool.

The server info carries short server instructions pointing at `nod://guide`
and `nod://capabilities` in addition to per-tool descriptions.

### 4. Tool calls and result mapping

`call_tool` maps every outcome to either a JSON-RPC protocol error or a tool
result with the machine envelope:

| Situation | Result |
|---|---|
| Unknown tool | JSON-RPC invalid params protocol error (including `capabilities_list`) |
| Input parse or validation failure (including unknown fields) | Tool execution error: `isError: true` with error envelope (`invalid_input`) |
| Mutating tool called in `--read-only` mode | Tool execution error: `isError: true` with error envelope (`refused`, code `mcp.read_only`, retryable false) |
| Operation error (including scope validation and daemon errors) | Tool execution error: `isError: true` with error envelope |
| Success | `isError: false`; `structuredContent` is the envelope object; `content` includes a text block with the pretty-printed JSON envelope |

`resultType` is handled by `rmcp`. The envelope is the same
`Envelope<Output>` as the CLI: success carries `schema_version`, `ok: true`,
`operation` and `data`; failure carries `schema_version`, `ok: false`,
`operation` and `error: ErrorBody`. Scope validation is the central
application check, not an MCP-specific rule.

### 5. Resources

Two resources are exposed:

- `nod://guide` — the Markdown agent guide from `docs/agent-guide.md`,
  compiled into the binary so the server is self-contained.
- `nod://capabilities` — the capability catalog as JSON.

There are no resource subscriptions in v1 and no prompts in v1.

### 6. Authority model

- Read-only by default where possible: `--read-only` is available for
  clients that only need observation; plan operations (`fleet_plan`,
  `sync_plan`, `integration_plan`) are separate from apply operations.
- Mutating agent operations require explicit scope; required-scope operations
  never guess a fleet default.
- Destructive tools (`deploy_apply`, `rollback_apply`, `sync_apply`,
  `integration_apply`, `daemon_trigger`) carry `destructiveHint` and describe
  their side effects.
- No generic shell/exec/ssh/repl/dashboard tool is exposed.
- No secrets appear in outputs, logs or envelopes.
- Daemon mutating calls (`trigger`, `pause`, `resume`, `reload`, `drain`)
  remain subject to the daemon's peer-credential authorization (ADR-048).

### 7. Long-running tools, progress and tasks

Long-running tools execute synchronously and return the final envelope. When
the client supplies a progress token, the server forwards emitted events as
MCP `notifications/progress` messages with that token, a strictly increasing
numeric progress value and a message summarizing the event; the final result
is unchanged and a failed notification is logged at debug level (ADR-053).
Without a progress token no progress notification is emitted. The MCP Tasks
extension is out of scope for v1: the asynchronous path is `daemon_trigger`
plus `daemon_events`, not a task protocol. `daemon_events` is a non-streaming
tool (`streaming_events: false`); MCP never follows the event stream, and `nod
daemon events --follow --json-stream` is CLI-only.

### 8. Testing strategy

Tests spawn the `nod mcp` binary and use the `rmcp` client or raw JSON-RPC to
verify:

- `initialize`, `tools/list` and `tools/call`;
- deterministic tool order, names, titles/descriptions and annotations;
- `inputSchema`/`outputSchema` conformance with the committed snapshots;
- success envelopes, operation-error envelopes and input-validation errors;
- unknown tool handling and JSON-RPC protocol errors;
- `--read-only` filtering and rejection of mutating calls with `mcp.read_only`;
- progress notifications when a progress token is supplied (and none without);
- resources `nod://guide` and `nod://capabilities`;
- daemon tools against an in-process daemon on a temporary socket;
- stdout purity (no log or human text on stdout);
- absence of shell/exec/ssh tools and absence of secrets in outputs.

Large outputs are bounded by the capability limits (for example
`daemon_events` limit 100 default, 1000 maximum).

## Consequences

- Agents get the same operations, scopes, schemas and error taxonomy as CLI
  users; there is no MCP-only logic path to test or secure separately.
- Adding a capability to the catalog exposes it to MCP automatically unless
  `mcp_exposed` is false.
- The binary grows by the `rmcp` dependency and the embedded guide; the guide
  is a compile-time asset and changes require a rebuild.
- Synchronous long-running tools can occupy one MCP request for the duration
  of a deploy or plan; the daemon path is the asynchronous alternative.
- stdio purity makes the server composable with any MCP client that spawns a
  subprocess.

## Rejected alternatives

- **Per-tool macros or a hand-written MCP tool list** — drifts from the
  catalog in schemas, descriptions and annotations.
- **A separate MCP implementation of deploy/daemon logic** — duplicates
  policy and bypasses the typed operations and scope validation.
- **Shell, exec or SSH tools** — turn an agent integration into unrestricted
  remote code execution; deliberately excluded.
- **HTTP/SSE transport in v1** — stdio is sufficient for local agent clients
  and avoids adding a network listener; no TCP listener is introduced.
- **MCP Tasks in v1** — the daemon trigger/events pair already provides the
  asynchronous control path without a second lifecycle protocol.
- **Logging to stdout or mixing text with structured content** — corrupts the
  protocol stream; logs stay on stderr and results use the envelope.

## Implementation

Phase C added `rmcp`, the catalog-driven `ServerHandler` in `commands/mcp.rs`,
resources, `--read-only`, the embedded agent guide, and the stdio contract
tests. ADR-053 later added progress forwarding and ADR-051/052 added
governance-bound tool contexts and the new daemon operations. See
[mcp-server.spec.md](../spec/mcp-server.spec.md).
