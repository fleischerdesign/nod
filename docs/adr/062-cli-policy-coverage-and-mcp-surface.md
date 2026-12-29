# ADR-062: Exhaustive CLI Policy Classification and Catalog-Driven MCP Surface

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface contract), ADR-049 (MCP adapter), ADR-051 (governance policy)
- **Related:** ADR-058 (agent credentials), ADR-059 (policy composition), [cli-policy-and-mcp-surface.spec.md](../spec/cli-policy-and-mcp-surface.spec.md), [mcp-server.spec.md](../spec/mcp-server.spec.md)

> Historical count note: this ADR recorded 33 operations, 32 MCP tools and 18 read-only tools at its decision time; later I10 cache, GitOps 2.0 and Distributed Build additions (including `pull_status` and the six `build_*` operations) bring the current catalog to 59 operations, 58 MCP tools, 30 read-only tools and 17 streaming operations. `sync --node-config` defaults/overrides, `sync pull-status`, `nod build --plan/--status/--cancel` (building on catalog `build_plan`/`build_status`/`build_cancel`) and `nod daemon` runtime-only/worker options are classified through the same exhaustive mapping.
>
> Historical I10 note: all current `nod cache` CLI leaves delegate to catalog operations (`cache_*`) as already-enforced commands; the `cli_cache` policy capability and `cache push --dry-run` leaf from the original decision are no longer present. `cache_keys` and its rotate/retire/revoke actions map to `cache_keys`/`cache_key_rotate`/`cache_key_retire`/`cache_key_revoke`.

## Context

ADR-051 authorized catalog operations, but many CLI leaves are not catalog
operations (for example `nod build`, `nod init`, `nod gc`, `nod provider
test`, `nod secrets rekey`, `nod graph`, `nod export`, `nod reboot`, `nod
agent add`). Before H5 those leaves either had no policy check or carried ad
hoc checks, and a new CLI command could be added without any classification.
The CLI command→operation-id mapping was also derived from a second,
hand-maintained table, and the MCP adapter had counts/annotations that drifted
from the catalog when operations were added. H5 made the CLI classification
exhaustive and derivative from one metadata registry, and tightened the MCP
server around the same catalog and governance.

## Decision

### 1. One CLI/operation metadata registry

`application/catalog.rs` keeps the core v1 catalog (`CapabilityId`, 33
operations) and adds `CliOperationSpec` entries for CLI-only leaves
(`approve`, `approvals`, `agent_add|list|revoke|rotate`, `mcp`,
`audit_verify`, `daemon` run, `build`, `check`, `exec`, `dashboard`, `inputs`,
`metadata`, `update`, `generations`, `gc`, `copy`, `eval`, `info`, `reboot`,
`secrets_check`, `secrets_rekey`, `provider_list|inspect|schema|test|adopt`,
`config`, `store_optimize`, `cache_push`, `graph`, `export`, `init`, `iso`,
`watch`). Each row carries operation id, policy capability id, enforcement
mechanism, title, description, group, effect class and approval metadata.
Lookups by operation id and by policy capability derive from this single
table; `main` no longer maps commands to operation ids with a duplicate match.

### 2. Exhaustive classification

`commands::cli_policy::classify_command` is an exhaustive match over
`Commands` (and subcommand enums). A new command cannot be added without
compiling a classification. Every leaf is either:

- `AlreadyEnforced { capability, mechanism }` when a deeper layer already
  authorizes the work: a core catalog operation (deploy/rollback/status/plan/
  diff/drift/sync/provider/daemon/audit-listen/coordinator/store/cache serve
  operations), a daemon control method (`approve`, `approvals`, `agent *`,
  `mcp`, `audit --verify`, daemon run), or a daemon-runtime capability; or
- `Cli(CliCapabilitySpec)` with a CLI-only policy capability (`cli_build`,
  `cli_check`, `cli_exec`, `cli_dashboard`, `cli_inputs`, `cli_metadata`,
  `cli_update`, `cli_generations`, `cli_gc`, `cli_copy`, `cli_eval`,
  `cli_info`, `cli_reboot`, `cli_secret`, `cli_provider`, `cli_config`,
  `cli_store`, `cli_cache`, `cli_graph`, `cli_export`, `cli_init`,
  `cli_iso`, `cli_watch`). The effect class can be narrowed for preview modes:
  `gc --dry-run`, `secrets rekey --dry-run`, `cache push --dry-run` are
  read-only; `provider test --write` and `integration adopt --apply` are
  state-changing.

Before dispatch, every CLI command is classified; a CLI-only command is
evaluated with the same `evaluate_policy` engine as catalog operations using
its `cli_*` capability id and an empty host list (host scope and `max_hosts`
do not apply to a local utility). An approval requirement on a CLI-only
capability is refused with `policy.approval_required` because CLI utilities
do not take approval ids. Already-enforced commands are not evaluated a
second time at the CLI boundary; their catalog/control layer remains the single
check (the CLI-only `exec` leaf is classified as `cli_exec`; the per-target
`exec.command` capability is additionally policy/approval gated on the node,
ADR-067).

Mutating CLI-only commands (`StateChanging` or `Destructive`) record an audit
entry through the daemon audit store when it is bound and active (operation
`cli`, detail names the capability and effect, actor is the current/agent
actor). With a mandatory system policy an audit failure fails the command;
without one it is logged as a warning. Read-only CLI-only commands are not
audited.

### 3. MCP adapter surface

`nod mcp` remains a thin adapter over the catalog:

- `tools/list` exposes all catalog entries with `mcp_exposed = true`: 32
  tools (all 33 operations except `capabilities_list`). With `--read-only`,
  only read-only operations remain: 18 tools. Ordering is deterministic catalog
  order.
- Tool name is the operation id; title/description come from the spec; input
  schema and the envelope `outputSchema` (root `"type": "object"` alongside
  success/error branches) are generated from the same DTOs as the CLI and
  snapshots. Annotations derive from catalog fields: `readOnlyHint` for
  `read_only`, `destructiveHint` for `destructive`, `idempotentHint` for pure
  or idempotent, `openWorldHint` from `open_world`.
- `capabilities_list` and unknown names are JSON-RPC invalid-params errors,
  not tool results. Mutating calls under `--read-only` return an error
  envelope (`refused`, code `mcp.read_only`) before any operation runs.
- Resources are `nod://guide` (embedded `docs/agent-guide.md`) and
  `nod://capabilities` (catalog JSON). No prompts, resource subscriptions,
  HTTP/SSE transport or MCP Tasks; no shell/exec/ssh/repl/dashboard/init/iso/
  gc tools. Progress tokens forward operation/deployment/cycle events as
  `notifications/progress` with strictly increasing numeric progress; the
  final result remains the synchronous envelope.
- Governance is resolved inside each tool call: the flake root is resolved
  first so `.nod.toml` policy discovery is anchored to the flake (not the
  caller's cwd), the process policy is reloaded atomically per call
  (ADR-059), and `NOD_AGENT_TOKEN` is resolved through the local daemon's
  `auth.resolve` per call (ADR-058). State directory comes from governance;
  caller-supplied `state_dir` fields in inputs are ignored.

## Consequences

- Every CLI leaf is covered by policy classification, including commands that
  are not catalog operations; a future command fails to compile until it is
  classified.
- CLI-only capabilities are discoverable and documented alongside catalog
  operations; mutating local utilities leave an audit trail when the daemon is
  reachable.
- MCP tool counts, schemas and annotations cannot drift from the catalog
  because they are derived from it; read-only mode remains a reliable least-
  authority default.
- Agent authentication and policy changes take effect per MCP call without
  restarting the server, and invalid policy fails closed before the operation.
- There are two policy layers for `nod exec` (the CLI leaf `cli_exec` and the
  node capability `exec.command`); both are intentional and documented.

## Rejected alternatives

- **Classify commands by name at the command layer or with a wildcard** — a
  new command would silently escape policy; an exhaustive match makes the gap
  a compile error.
- **Authorize CLI utilities with a synthetic catalog operation** — they are
  not fleet operations and have no scope; dedicated `cli_*` capability ids
  keep the catalog focused on machine-facing operations.
- **Expose CLI utilities as MCP tools** — shell-like or host-administration
  utilities would broaden an agent's reach; they stay CLI-only.
- **Keep tool metadata in a second hand-maintained list** — counts and
  annotations drifted from the catalog repeatedly; derivation from one source
  removes the drift.
- **Load policy or token once at MCP startup** — long-lived servers would not
  notice rotation or tightened policy; per-call reload/resolve is fail-closed.

## Implementation

`application/catalog.rs` (core catalog, `cli_ops`, `CLI_OPERATIONS`),
`commands/cli_policy.rs` (classification, authorization, CLI audit),
`src/main.rs` (classification before dispatch, audit after run),
`commands/mcp.rs` (catalog-derived tools, per-call governance/token
resolution) and `tests/mcp_server.rs`/`tests/cli_contract.rs` coverage. See
[cli-policy-and-mcp-surface.spec.md](../spec/cli-policy-and-mcp-surface.spec.md)
and [mcp-server.spec.md](../spec/mcp-server.spec.md).
