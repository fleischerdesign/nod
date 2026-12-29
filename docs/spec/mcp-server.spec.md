# nod — MCP Server Specification

> Gherkin feature specification for ADR-049
> (`../adr/049-mcp-adapter.md`): `nod mcp` as a catalog-driven MCP stdio
> adapter. Scenarios are observable by spawning `nod mcp` and speaking MCP over
> stdio with the `rmcp` client or raw JSON-RPC; daemon scenarios use an
> in-process daemon on a temporary socket.

---

## Feature: Initialize and server information

```gherkin
@mcp @initialize @adr-049
Feature: The MCP server initializes over stdio and describes itself

  Scenario: the server negotiates a supported MCP protocol version
    When an MCP client sends `initialize`
    Then the server negotiates MCP `2026-07-28` or legacy `2025-11-25`
    And the session is established over stdio

  Scenario: the server info carries instructions
    When the client reads the initialize result
    Then the server info includes short instructions pointing at `nod://guide`
      and `nod://capabilities`

  Scenario: stdout carries only the protocol
    Given a client session over stdio
    When tools are listed and called while the server logs
    Then every line on stdout is a valid JSON-RPC/MCP message
    And logs are written to stderr
    And no human text or banner appears on stdout
```

---

## Feature: Tool listing, schemas and annotations

```gherkin
@mcp @tools @schema @adr-049
Feature: Tools are derived from the capability catalog

  Scenario: the server exposes all catalog tools except capabilities_list
    When the client calls `tools/list`
    Then there are 59 tools
    And no tool is named `capabilities_list`

  Scenario: tool order is deterministic
    When the client calls `tools/list` twice
    Then both responses list tools in the same order

  Scenario: a tool carries name, title, description and schemas
    Given the tool `deploy_apply`
    Then its name is `deploy_apply`
    And its title and description come from the catalog
    And its description states scope requirements and side effects
    And its `inputSchema` is the schema of the `deploy_apply` input
    And its `outputSchema` is the schema of `Envelope<DeployOutput>`
    And its `outputSchema` has a root `"type": "object"`

  Scenario Outline: annotations derive from catalog fields
    Given the tool `<tool>`
    Then `readOnlyHint` is `<read_only>`
    And `destructiveHint` is `<destructive>`
    And `idempotentHint` is `<idempotent>`
    And `openWorldHint` is `<open_world>`

    Examples:
      | tool                | read_only | destructive | idempotent | open_world |
      | fleet_status        | true      | false       | true       | true       |
      | fleet_plan          | true      | false       | true       | true       |
      | deploy_apply        | false     | true        | false      | true       |
      | rollback_apply      | false     | true        | false      | true       |
      | sync_apply          | false     | true        | true       | true       |
      | sync_rollback       | false     | true        | false      | true       |
      | daemon_fleet_status | true      | false       | true       | true       |
      | daemon_metrics      | true      | false       | true       | true       |
      | daemon_ownership    | true      | false       | true       | true       |
      | daemon_trigger      | false     | true        | false      | true       |
      | daemon_pause        | false     | false       | true       | true       |
      | daemon_events       | true      | false       | true       | true       |
      | integration_status     | true      | false       | true       | true       |
      | integration_plan       | true      | false       | true       | true       |
      | audit_list          | true      | false       | true       | false      |
      | coordinator_status  | true      | false       | true       | false      |
      | coordinator_nodes   | true      | false       | true       | false      |
      | coordinator_queue   | true      | false       | true       | false      |
      | coordinator_leases  | true      | false       | true       | false      |
      | store_serve         | false     | false       | true       | true       |
      | cache_serve         | false     | false       | true       | true       |
      | integration_rollback   | false     | true        | false      | true       |
      | integration_check      | false     | false       | false      | true       |
      | approval_request    | false     | false       | false      | false      |

  Scenario: no shell or interactive tools exist
    When the client calls `tools/list`
    Then no tool is named `exec`, `ssh`, `repl`, `dashboard`, `bootstrap`,
      `iso`, `init`, `gc`, `update`, `secrets rekey`, `approve`, `approvals`
      or `agent add|list|revoke|rotate`
```

---

## Feature: Tool calls and envelopes

```gherkin
@mcp @call @envelope @adr-049
Feature: Tool calls return the machine envelope as structured content

  Scenario: a successful call returns a success envelope
    Given the tool `fleet_status` succeeds with data `{ "hosts": [] }`
    When the client calls `fleet_status`
    Then the tool result has `isError` false
    And `structuredContent` is the envelope object
    And `structuredContent.ok` is true
    And `structuredContent.operation` is `fleet_status`
    And `structuredContent.data` is `{ "hosts": [] }`
    And `content` includes a text block with the pretty-printed JSON envelope

  Scenario: an operation failure returns an error envelope
    Given the tool `deploy_apply` fails with a deployment error
    When the client calls `deploy_apply` with a valid required scope
    Then the tool result has `isError` true
    And `structuredContent` is the error envelope
    And `structuredContent.ok` is false
    And `structuredContent.error.kind` is `deployment`

  Scenario: invalid input is an invalid_input error envelope
    Given the client calls `deploy_apply` with a missing required field
    When the call is executed
    Then the tool result has `isError` true
    And `structuredContent.error.kind` is `invalid_input`
    And `structuredContent.error.code` is `invalid_input`

  Scenario: unknown input fields are rejected
    Given the client calls `fleet_status` with an unknown field `bogus`
    Then the tool result has `isError` true
    And `structuredContent.error.kind` is `invalid_input`

  Scenario: an unknown tool is a protocol error
    When the client calls a tool named `not_a_tool`
    Then the server returns a JSON-RPC invalid params protocol error
    And it does not return a tool result envelope

  Scenario: capabilities_list is not callable as a tool
    When the client calls a tool named `capabilities_list`
    Then the server returns a JSON-RPC invalid params protocol error
    And it does not return a tool result envelope

  Scenario: scope validation applies to MCP calls
    Given the client calls `fleet_plan` with an empty scope
    Then the tool result has `isError` true
    And `structuredContent.error.code` is `scope.required`
    And `structuredContent.error.kind` is `invalid_input`

  Scenario: result type is handled by rmcp
    When the server returns a tool result
    Then `resultType` is set by the SDK
    And the structured and text content describe the same envelope

  Scenario: long-running tools return the final envelope synchronously
    Given the client calls `fleet_plan` for a fleet
    When the operation completes
    Then the tool result is the final envelope
    And no task lifecycle is required
```

---

## Feature: Read-only mode

```gherkin
@mcp @read-only @adr-049
Feature: --read-only restricts the server to observation tools

  Scenario: read-only mode filters mutating tools from the list
    Given `nod mcp --read-only`
    When the client calls `tools/list`
    Then only tools with effect `read_only` are listed
    And there are 30 tools
    And `deploy_apply`, `rollback_apply`, `sync_apply`, `sync_rollback`, `integration_apply`,
      `integration_rollback`, `approval_request`, `store_pull`, `store_serve`,
      `cache_serve`, `cache_push`, `cache_gc`, `cache_pin`, `cache_unpin`,
      `cache_export`, `cache_delete`, `cache_rebuild_index`, `cache_fetch`,
      `cache_prefetch`, `cache_key_rotate`, `cache_key_retire`,
      `cache_key_revoke`, `cache_repair`, `daemon_trigger`, `daemon_pause`,
      `daemon_resume`, `daemon_reload`, `daemon_drain` and `build_cancel` are
      absent
    And read-only build tools `build_plan`, `build_status`, `build_builders`,
      `build_queue` and `build_leases` remain
    And `fleet_status`, `fleet_plan`, `fleet_diff`, `fleet_drift`,
      `sync_status`, `pull_status`, `sync_plan`, `daemon_status`, `daemon_metrics`,
      `daemon_fleet_status`, `daemon_ownership`, `daemon_events`,
      `integration_status`, `integration_plan`, `audit_list`, `coordinator_status`,
      `coordinator_nodes`, `coordinator_queue`, `coordinator_leases`,
      `cache_status`, `cache_verify`, `cache_peers`, `cache_keys` and
      `cache_scrub` are present

  Scenario: read-only mode rejects a call to a filtered tool
    Given `nod mcp --read-only`
    When the client calls `daemon_trigger`
    Then the tool result has `isError` true
    And `structuredContent` is an error envelope with kind `refused` and code `mcp.read_only`
    And `structuredContent.error.retryable` is false
    And no trigger is sent to the daemon

  Scenario: read-only mode still allows read-only daemon calls
    Given `nod mcp --read-only` and a running daemon
    When the client calls `daemon_status`
    Then the tool result has `isError` false
    And `structuredContent.data.snapshot` is the runtime snapshot
```

---

## Feature: Resources

```gherkin
@mcp @resources @adr-049
Feature: The server exposes guide and capabilities resources

  Scenario: the agent guide resource returns the embedded markdown
    When the client reads resource `nod://guide`
    Then the content is the Markdown agent guide
    And the content is compiled into the binary
    And it describes discovery, scope, the safe workflow, daemon control,
      exit codes, envelopes and MCP setup

  Scenario: the capabilities resource returns the catalog JSON
    When the client reads resource `nod://capabilities`
    Then the content is JSON containing the capability catalog
    And it lists the 60 catalog operations in deterministic order

  Scenario: no resource subscriptions or prompts exist in v1
    When the client lists resource templates and prompts
    Then no resource subscriptions are advertised
    And no prompts are advertised
```

---

## Feature: Daemon tools against a socket

```gherkin
@mcp @daemon @adr-049
Feature: Daemon tools use the daemon client port

  Scenario: daemon_status reads the snapshot from the default local socket
    Given a daemon listening on the default local socket
    When the client calls `daemon_status` with `{}`
    Then the tool result has `isError` false
    And `structuredContent.data.snapshot` is the runtime snapshot

  Scenario: daemon_events reads a page
    Given a daemon with recorded events
    When the client calls `daemon_events` with `{ "tail": 10 }`
    Then the tool result has `isError` false
    And `structuredContent.data.records` has at most 10 records
    And the omitted target defaults to the local daemon
    And follow is not available as a tool

  Scenario: daemon_events is not a streaming MCP tool
    Given the catalog entry `daemon_events`
    Then its `streaming_events` is false
    And MCP never follows the event stream
    And `nod daemon events --follow --json-stream` is CLI-only

  Scenario: daemon trigger and pause control the daemon
    Given a running daemon on the socket
    When the client calls `daemon_trigger`
    Then the tool result has `isError` false
    And `structuredContent.data.outcome` is `started` or `queued`
    When the client calls `daemon_pause`
    Then `structuredContent.data.paused` is true

  Scenario: a missing daemon returns an unavailable envelope
    Given no daemon is listening on the target socket
    When the client calls `daemon_status`
    Then the tool result has `isError` true
    And `structuredContent.error.kind` is `unavailable`
    And `structuredContent.error.code` is `daemon.unavailable`

  Scenario: an unauthorized mutating call returns an auth envelope
    Given the daemon rejects the mutating peer credentials
    When the client calls `daemon_trigger`
    Then the tool result has `isError` true
    And `structuredContent.error.kind` is `auth`
    And `structuredContent.error.code` is `control.unauthorized`
```

---

## Feature: Stdout purity, limits and secrets

```gherkin
@mcp @purity @safety @adr-049
Feature: The server stays protocol-clean and bounded

  Scenario: logs never appear on stdout
    Given the server logs during startup and tool calls
    When the client captures stdout
    Then every stdout message is protocol data
    And all log output is on stderr

  Scenario: no secrets appear in results
    Given a provider operation fails with an authentication error
    When the client calls the tool
    Then the error envelope contains no secret values or credentials

  Scenario: large outputs are capped by operation limits
    Given a daemon journal with more than 1000 records
    When the client calls `daemon_events` without a limit
    Then at most 100 records are returned by default
    And a limit above 1000 is rejected or capped

  Scenario: progress notifications are forwarded when a progress token is supplied
    Given a long-running tool called with a progress token
    When operation/deployment/cycle events are emitted
    Then the server emits `notifications/progress` messages with that token
    And progress values strictly increase
    And messages summarize the operation events
    And the tool returns the final envelope synchronously

  Scenario: no progress notifications are emitted without a progress token
    Given a long-running tool called without a progress token
    Then the server emits no `notifications/progress`
    And the tool returns the final envelope synchronously

  Scenario: the MCP Tasks extension is out of scope
    When the client queries task support
    Then the server does not advertise MCP Tasks in v1
    And asynchronous control is available through `daemon_trigger` and
      `daemon_events`
```

---

## Feature: Per-call governance, policy reload and agent tokens

```gherkin
@mcp @governance @adr-049 @adr-058 @adr-059 @adr-062
Feature: Each tool call resolves policy and identity freshly through the same governance engine

  Scenario: policy is discovered from the flake root and reloaded per call
    Given `nod mcp --flake PATH` runs from another working directory
    Then `.nod.toml` policy discovery starts at the flake root
    And CLI/persistent `--policy`/`NOD_POLICY` still wins over `.nod.toml`
    When the policy file changes between tool calls
    Then the next call uses the reloaded policy
    And an invalid policy fails the call closed before the operation runs

  Scenario: caller-supplied state directories are ignored
    Given a tool input contains `state_dir`
    Then the governance/configured state directory and sync defaults are used

  Scenario: NOD_AGENT_TOKEN is resolved per tool call through the daemon
    Given `NOD_AGENT_TOKEN` is set
    When a tool call runs
    Then the server calls the local daemon `auth.resolve` method
    And binds the returned actor (including agent identity) to policy and audit
    And an invalid/revoked token yields an auth error envelope
    And an unavailable daemon fails closed with `auth.unavailable`

  Scenario: read-only and policy refusals never leak data or secrets
    Then any refusal returns the standard error envelope without secret values
```

---

## Feature: Contract test harness

```gherkin
@mcp @testing @adr-049
Feature: MCP contract tests exercise the real server binary

  Scenario: a client initializes, lists and calls tools
    Given the `nod mcp` binary is spawned
    When the test client initializes, lists tools and calls a read-only tool
    Then the calls succeed over stdio
    And the annotations and schemas match the catalog snapshots

  Scenario: daemon tools are tested against an in-process daemon
    Given an in-process daemon on a temporary socket
    When the test client calls daemon tools
    Then status, events, trigger, pause, resume, reload and drain are exercised
    And no real host or systemd is required

  Scenario: read-only filtering is verified by the test client
    Given `nod mcp --read-only` is spawned
    When the test client lists tools and attempts a mutating call
    Then the list contains only read-only tools
    And the mutating call returns `isError` true
```
