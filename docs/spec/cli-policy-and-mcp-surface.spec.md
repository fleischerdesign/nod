# nod — CLI Policy Coverage and MCP Adapter Surface Specification

> Gherkin feature specification for ADR-062
> (`../adr/062-cli-policy-coverage-and-mcp-surface.md`), refining ADR-047/049/
> 051: exhaustive CLI classification, CLI-only capability metadata, mutating
> CLI audit and the catalog-driven MCP server. Scenarios are observable
> against the CLI binary, catalog, MCP server over stdio and governance
> helpers; no real Nix/network is required.

---

## Feature: Exhaustive CLI policy classification

```gherkin
@cli @policy @adr-062
Feature: Every CLI leaf is classified for policy before dispatch

  Scenario: CLI-only metadata is registered in one table
    Given the catalog module
    Then `cli_operations()` lists metadata for every CLI-only leaf
    And each row carries operation id, capability id, enforcement mechanism,
      title, description, group, effect and approval metadata
    And lookups by operation id and by capability derive from that table

  Scenario Outline: commands already enforced deeper are passed through
    Given the CLI command `<args>`
    When it is classified
    Then it is `AlreadyEnforced` by `<mechanism>`

    Examples:
      | args                | mechanism          |
      | switch              | catalog_operation  |
      | test                | catalog_operation  |
      | boot                | catalog_operation  |
      | status              | catalog_operation  |
      | plan                | catalog_operation  |
      | diff                | catalog_operation  |
      | drift               | catalog_operation  |
      | rollback            | catalog_operation  |
      | sync --dry-run      | catalog_operation  |
      | sync                | catalog_operation  |
      | sync status         | catalog_operation  |
      | sync pull-status    | catalog_operation  |
      | store pull          | catalog_operation  |
      | store serve         | catalog_operation  |
      | cache serve         | catalog_operation  |
      | cache status        | catalog_operation  |
      | cache push          | catalog_operation  |
      | cache verify        | catalog_operation  |
      | cache scrub         | catalog_operation  |
      | cache repair        | catalog_operation  |
      | cache gc            | catalog_operation  |
      | cache pin           | catalog_operation  |
      | cache unpin         | catalog_operation  |
      | cache export        | catalog_operation  |
      | cache delete        | catalog_operation  |
      | cache rebuild-index | catalog_operation  |
      | cache peers         | catalog_operation  |
      | cache fetch         | catalog_operation  |
      | cache prefetch      | catalog_operation  |
      | cache keys          | catalog_operation  |
      | cache keys rotate   | catalog_operation  |
      | cache keys retire   | catalog_operation  |
      | cache keys revoke   | catalog_operation  |
      | build --plan        | catalog_operation  |
      | build --status      | catalog_operation  |
      | build --cancel --campaign c1 | catalog_operation  |
      | reconcile           | catalog_operation  |
      | reconcile --apply   | catalog_operation  |
      | sync rollback       | catalog_operation  |
      | integration rollback <name> | catalog_operation |
      | integration status  | catalog_operation  |
      | coordinator status  | catalog_operation  |
      | audit               | catalog_operation  |
      | daemon status       | catalog_operation  |
      | daemon status --all | catalog_operation  |
      | approve             | daemon_control     |
      | approvals           | daemon_control     |
      | agent add ci        | daemon_control     |
      | agent list          | daemon_control     |
      | agent revoke ci     | daemon_control     |
      | agent rotate ci     | daemon_control     |
      | audit --verify      | daemon_control     |
      | mcp                 | mcp_tool_policy    |
      | daemon              | daemon_runtime     |

  Scenario Outline: CLI-only commands evaluate a cli_* capability
    Given the CLI command `<args>`
    When it is classified and authorized
    Then it uses capability `<capability>` with effect `<effect>`
    And policy evaluation uses an empty host list

    Examples:
      | args                          | capability    | effect         |
      | build                         | cli_build     | state_changing |
      | build --distributed           | cli_build     | state_changing |
      | check                         | cli_check     | read_only      |
      | exec -- true                  | cli_exec      | destructive    |
      | dashboard                     | cli_dashboard | read_only      |
      | inputs                        | cli_inputs    | read_only      |
      | metadata                      | cli_metadata  | read_only      |
      | update                        | cli_update    | state_changing |
      | generations                   | cli_generations| read_only     |
      | gc                            | cli_gc        | destructive    |
      | gc --dry-run                  | cli_gc        | read_only      |
      | copy                          | cli_copy      | state_changing |
      | eval .                        | cli_eval      | read_only      |
      | info                          | cli_info      | read_only      |
      | reboot                        | cli_reboot    | destructive    |
      | secrets check                 | cli_secret    | read_only      |
      | secrets rekey                 | cli_secret    | state_changing |
      | secrets rekey --dry-run       | cli_secret    | read_only      |
      | provider list                 | cli_provider  | read_only      |
      | provider inspect /bin/true    | cli_provider  | read_only      |
      | provider schema /bin/true     | cli_provider  | read_only      |
      | provider test /bin/true       | cli_provider  | read_only      |
      | provider test --write         | cli_provider  | state_changing |
      | integration adopt             | cli_integration | read_only    |
      | integration adopt --apply     | cli_integration | state_changing |
      | config                        | cli_config    | read_only      |
      | store optimize                | cli_store     | state_changing |
      | store push                    | cli_store     | state_changing |
      | graph                         | cli_graph     | read_only      |
      | export json                   | cli_export    | read_only      |
      | init                          | cli_init      | state_changing |
      | iso                           | cli_iso       | state_changing |
      | watch                         | cli_watch     | read_only      |

  Scenario: unknown or denied CLI-only command is refused
    Given a policy denying `cli_build`
    When `nod build` runs
    Then it fails with `policy.denied` (exit 3) before dispatch
    And a policy allowing `cli_*` allows all CLI-only leaves
    And an actor without the matching agent pattern is denied when the rule
      only matches `agent:ci`

  Scenario: require_approval on CLI-only capability is refused
    Given a policy rule requiring approval for `cli_build`
    When `nod build` runs
    Then it fails with `policy.approval_required` because CLI utilities have
      no approval-id input

  Scenario: command operation ids derive from the same classification
    For every CLI command sample
    When its envelope operation id is requested
    Then the id is non-empty and equals the CLI metadata operation id or the
      already-enforced catalog/control operation

  Scenario: mutating CLI-only commands are audited
    Given the daemon audit store is bound
    When a mutating CLI-only command completes or fails
    Then an audit entry with operation `cli`, the acting actor, outcome and
      detail naming the capability id and effect class is recorded
    And read-only CLI-only commands are not audited
    And with a mandatory system policy, audit failure fails the command
```

---

## Feature: MCP tool catalog surface

```gherkin
@mcp @catalog @adr-062 @adr-049
Feature: MCP tools, schemas and annotations derive from the catalog

  Scenario: tool list exposes all mcp-exposed catalog operations
    When the MCP client calls `tools/list`
    Then there are 59 tools in deterministic catalog order
    And every catalog operation except `capabilities_list` is present
    And `capabilities_list` and unknown names are invalid-params errors

  Scenario: read-only mode filters to read-only tools
    Given `nod mcp --read-only`
    When the client lists tools
    Then 30 read-only tools remain
    And mutating tools (`build_cancel` included) are absent
    When the client calls a mutating tool
    Then the result has `isError: true` and an error envelope with kind
      `refused`, code `mcp.read_only`, retryable false and exit-code mapping 3
    And no operation runs

  Scenario: schemas and annotations match the catalog
    Given the tool `deploy_apply`
    Then its input schema equals the catalog input schema
    And its outputSchema equals the envelope schema with root `type: object`
    And annotations derive: readOnlyHint for read_only, destructiveHint for
      destructive, idempotentHint for pure/idempotent, openWorldHint from
      open_world
    And `audit_list`, `approval_request` and `coordinator_*` have
      openWorldHint false

  Scenario: no shell or non-catalog tools are exposed
    Then no tool is named `capabilities_list`, `exec`, `ssh`, `repl`,
      `dashboard`, `bootstrap`, `iso`, `init`, `gc`, `update`, `secrets rekey`,
      `approve`, `approvals` or `agent`

  Scenario: resources are guide and capabilities
    Then `nod://guide` returns the embedded Markdown agent guide
    And `nod://capabilities` returns the catalog descriptor JSON
    And no resource subscriptions or prompts are advertised
```

---

## Feature: MCP governance, tokens and progress

```gherkin
@mcp @governance @adr-062
Feature: Each tool call resolves policy and agent identity freshly

  Scenario: policy is resolved against the flake root and reloaded per call
    Given `nod mcp --flake PATH` from a different working directory
    Then `.nod.toml` policy is discovered from the flake root
    When the policy file changes
    Then the next tool call uses the new policy
    And an invalid policy fails the call closed before execution

  Scenario: caller-provided state directory is ignored
    Given an MCP tool input containing `state_dir`
    When the call executes
    Then the governance state directory is used

  Scenario: agent token is resolved through the daemon per call
    Given `NOD_AGENT_TOKEN` is set
    When a tool call runs
    Then the server calls `auth.resolve` on the local daemon and uses the
      returned actor for policy and audit
    And an invalid/revoked token returns an auth error envelope

  Scenario: progress notifications are forwarded only with a progress token
    Given a client supplies a progress token while calling a long-running tool
    When the operation emits events
    Then `notifications/progress` messages use that token with strictly
      increasing numeric progress and an operation/progress/finished or event
      kind message
    And the tool still returns the final synchronous envelope
    And a notification failure is logged at debug level and does not fail the
      tool
    Given no progress token is supplied
    Then no progress notification is emitted

  Scenario: MCP Tasks and streaming follow remain out of scope
    Then the server advertises no MCP Tasks
    And `daemon_events` is non-streaming and never follows in MCP
    And `nod daemon events --follow --json-stream` is CLI-only
```
