# nod — Integrations and Provider Protocol v2 Specification

> Gherkin feature specification for ADR-088
> (`../adr/088-integrations-and-provider-protocol-v2.md`): integration and
> provider naming, declaration/config validation, protocol v2 kinds and
> manifest equality, desired-state validation, expected-state conflicts,
> identity/state migration, credential isolation and the offline check command.
> Scenarios are observable with fake providers, the shipped Python providers and
> the `nod` binary; no external network is required.

---

## Feature: Integration declarations and configuration

```gherkin
@integration @config @adr-088
Feature: Declared integrations are named and validated consistently

  Scenario: declarations use the integrations key
    Given a `.nod.toml` file with `[integrations.cloudflare-prod]`
    And a flake `nod` output with `integrations = { ... }`
    When declarations are loaded
    Then each entry is an integration named by its declaration key
    And the provider adapter executable is its `command`/`provider`

  Scenario Outline: the retired providers key is rejected clearly
    Given a declaration file using `[providers.<name>]`
    Or a flake output using a top-level `providers` key
    When it is loaded
    Then a configuration error names `integrations` as the new key
    And it names `providers` as the retired key

  Scenario: duplicate ownership across integrations is rejected
    Given integration `one` declares `example.record/same` in resources
    And integration `two` declares `example.record/same` in absent
    When declarations are loaded
    Then a configuration error names both `one` and `two`
    And it names `example.record:same`
    And a statically named derive template colliding with another integration is rejected the same way
    And a `{member}` derive template is only checked after expansion

  Scenario: dependsOn validates names, cycles and phase rules
    Given integration `a` dependsOn `missing`
    When declarations are loaded in Rust
    Then a configuration error names the unknown integration
    Given `a` dependsOn `b` and `b` dependsOn `a`
    Then the error reports a dependency cycle
    And the NixOS fleet module rejects unknown names and cycles at Nix eval
    Given an independent integration declares dependsOn or is depended on
    Then a configuration error names the independent integration
    Given a before-hosts integration dependsOn an after-hosts integration
    Then a configuration error rejects the backward phase edge
    And same-phase dependencies and after-hosts depending on before-hosts are accepted

  Scenario: NixOS module wiring
    Given `services.nod.integrations.example.provider` is a provider package
    When the module is evaluated
    Then `services.nod.fleet.integrations.example.command` is the package executable
    And the provider package is appended to `nod-daemon`'s PATH via mkAfter
    And `environmentFiles` projects to `env_files`
    And `dependsOn` projects to `depends_on`
    And `failurePolicy` projects to `failure_policy`
    And `runsOn` projects to `runs_on`
    And missing environmentFiles and file-backed desired paths fail the unit preStart check

  Scenario: node-config integration loop is separate from adapter runners
    Given a node config with `[integrations] reconcile = true`
    Then the daemon integration loop is enabled
    And `[integrations] max_parallel` defaults to 2 and validates 1..=16
    And `[providers]` still describes provider adapter plugin runners
    And `[providers] reconcile = true` is rejected as unknown
```

---

## Feature: CLI, catalog and MCP surface

```gherkin
@integration @cli @mcp @adr-088
Feature: The integration CLI and machine surface use integration names

  Scenario: canonical integration CLI exists
    When `nod integration status|plan|apply|rollback|adopt|check` runs
    Then it operates on declared integrations
    And `nod provider list|inspect|schema|test` remains for adapter authors
    And `nod reconcile` and `nod provider status|adopt` no longer exist

  Scenario: catalog operations are integration-named
    Given `nod --json capabilities`
    Then the catalog contains `integration_status`, `integration_plan`, `integration_apply`, `integration_rollback` and `integration_check`
    And it does not contain `provider_status`, `provider_plan`, `provider_apply` or `provider_rollback`
    And MCP exposes the integration operations with matching schemas
    And adoption is CLI-only `cli_integration` (`integration_adopt`)

  Scenario: check is offline
    Given a declared integration with a provider that writes a marker on observe
    When `nod integration check demo` runs
    Then it opens the provider handshake and validates settings, desired state and env presence
    And observe is never called and no API write happens
    And invalid desired attributes fail with a config error before observe
    And a missing env variable fails with a config error naming the variable
```

---

## Feature: Provider protocol v2 kinds and manifest agreement

```gherkin
@protocol @provider @adr-088
Feature: Protocol v2 replaces capabilities with kind descriptors

  Scenario: handshake and manifest declare kinds
    Given a handshake with protocol 2
    Then `kinds` is a list of `{id, description?, attributes_schema?}`
    And description defaults to empty and attributes_schema defaults to `{}`
    And `capabilities` is not part of the v2 handshake or manifest

  Scenario: open and enforced providers
    Given a handshake whose kinds list is empty
    Then observed resources, changes and desired kinds are not restricted to a kind list
    Given a handshake whose kinds list is non-empty
    Then observing or proposing an undeclared kind is a protocol violation
    And a declaration using an undeclared kind is a config error

  Scenario: manifest equality is strict
    Given a provider.json next to the executable
    When `nod provider test` runs
    Then name, protocol, kinds (id, description, canonical attributes_schema), operations, required_permissions and ownership must match the handshake
    And a differing kind description or schema fails the test
    And there is no capability-equality exception

  Scenario: applied entries carry kind
    Given an apply response
    Then every applied/adopted entry carries `kind` and `id`
    And core result matching uses `(kind, id)` and ignores an entry with another kind
```

---

## Feature: Desired-state schema validation

```gherkin
@desired @schema @adr-088
Feature: Desired documents are validated before observe and plan

  Scenario: duplicate and contradictory keys
    Given desired resources contain the same (kind, id) twice
    Or absent contains the same (kind, id) twice
    Or a (kind, id) appears in both resources and absent
    Then validation fails with a configuration error

  Scenario: kind declaration is checked
    Given a non-empty handshake kinds list
    When resources, absent, derive source or derive template uses an undeclared kind
    Then validation fails before observe with a configuration error naming the kind

  Scenario: attributes are validated with paths
    Given kind `dns.record` declares an attributes_schema requiring string `content`
    When desired.resources[0] has integer content
    Then validation fails with a path containing `desired.resources[0] (dns.record/a).attributes/content`
    And lifecycle about absent entries uses the same path prefix under `desired.absent`

  Scenario: derived resources are validated after expansion
    Given a derive template whose attributes use `{member}`
    When the template expands to a resource whose attributes violate the kind schema
    Then validation fails with a path naming the rule and expanded kind/id attributes
    And a placeholder in a string field that expands to a valid value passes
```

---

## Feature: Expected-state conflicts

```gherkin
@conflict @apply @adr-088
Feature: Stale writes are refused per change

  Scenario: core annotates expected state
    Given the core observed resource `dns.record/a` with content old
    When an update or delete change is approved
    Then the Change sent to apply has expected = the observed resource
    And a create change has expected = null

  Scenario: provider returns a per-change conflict
    Given the resource changed since observation
    When a provider applies an update or delete
    Then it reports ok=false with error.kind conflict for that change
    And it does not mutate the resource
    And the core reports the change as failed rather than applied or condition-only
    And a conflict on one change does not count as success or enter the inverse plan

  Scenario: shipped providers refuse stale mutations
    Given the example provider's JSON file or the HTTP provider's list endpoint changed
    When apply receives an update with stale expected state
    Then the provider reports conflict and leaves the world unchanged
    And Cloudflare refetches records/settings before each mutation
    And Authentik checks the apply-start snapshot and documents the non-atomic limitation
```

---

## Feature: Identity, state and migration

```gherkin
@state @identity @adr-088
Feature: State is keyed by integration name

  Scenario: two integrations sharing an adapter are independent
    Given integrations `alpha` and `beta` declare the same provider adapter
    When both apply and `alpha` rolls back
    Then state files exist under `<state>/shared/integrations/alpha.*` and `beta.*`
    And no state file is named after the adapter handshake name
    And ownership and rollback plan records contain `integration` = declaration name
    And alpha's rollback affects only alpha's world

  Scenario: legacy state is read and migrated
    Given `<state>/shared/providers/cloudflare.ownership.json` contains a `provider` field
    When the record is loaded
    Then it deserializes with `integration` = cloudflare
    And the next save writes `<state>/shared/integrations/cloudflare.ownership.json`
    And removes the legacy file
    And the same fallback/migration applies to rollback plans
    And a live legacy lock blocks while a stale one is reclaimed
```

---

## Feature: Credential isolation with env_files

```gherkin
@env @secrets @adr-088
Feature: Provider child environments use allowlisted env_files values

  Scenario: parsing env files
    Given an env file with comments, `export KEY=value`, single/double quotes, escapes and blank lines
    Then values are parsed robustly
    And later duplicate keys override earlier ones
    And malformed lines fail naming the line or key without echoing values

  Scenario: isolation and inheritance
    Given an integration lists `env = ["TOKEN"]` and `env_files = ["secrets.env"]`
    And secrets.env defines TOKEN and OTHER
    When the provider starts
    Then the child environment contains TOKEN from secrets.env
    And it does not contain OTHER
    And a name absent from env_files may come from the core environment
    And a declared name missing from both fails as a config error naming the variable before spawn
    And no error or log contains the secret value

  Scenario: CLI commands honor env_files
    Given an integration with env_files
    When integration plan, apply, rollback, adopt or check runs
    Then the provider child receives only its allowlisted values
    And the daemon's systemd EnvironmentFile is not required for those secrets
```

---

## Feature: Integration rollout coupling, revision pinning and workers (Phase B1)

```gherkin
@integration @gitops @workers
Feature: Integrations follow verified revisions and run concurrently

  Scenario: declaration placement and rollout policy
    Given integrations with failure_policy abort/continue and runs_on host names
    Then daemon scheduling and sync rollout graphs include only matching hosts
    And explicit one-shot CLI integration commands ignore runs_on
    And declaration digests change with declared fields but exclude env values and env-file contents
    And independent integrations are not rollout graph nodes

  Scenario: revision pinning
    Given a GitOps daemon with a persisted last_verified_rev
    When the checkout is not at that revision at startup
    Then no integration snapshot is scheduled until a verified rollout
    When a sweep reports verified=true for a new revision and the checkout matches
    Then the declaration snapshot is reloaded from flake_path and swapped atomically
    When the checkout does not match the verified revision
    Then the snapshot is not swapped and the load retries safely
    And sync rollout before/after nodes always load declarations from the pinned source snapshot path

  Scenario: rollout ordering and failure policies
    Given before-hosts integration nodes with dependencies
    When sync applies a rollout
    Then before-hosts nodes run in topological order before any host activation
    And an abort failure skips host activation and fails the rollout
    And a continue failure is recorded visibly while hosts deploy
    When hosts succeed
    Then after-hosts nodes run in topological order
    And apply=false nodes with planned changes fail with explicit detail
    And dry-run previews mark nodes skipped without provider calls

  Scenario: concurrent workers and lifecycle
    Given [integrations] max_parallel = 2 and multiple declarations
    When the daemon runs due integrations
    Then at most two runs are active at once
    And sweep, gate and reload can run concurrently with integration runs
    And reload swaps the snapshot without cancelling in-flight runs
    And pause stops new starts while in-flight runs finish
    And drain/shutdown aborts runs within the bounded shutdown window and releases locks

  Scenario: rollout state schema 3
    Given a persisted rollout state schema 2 with no integrations
    When it is loaded and saved
    Then it loads with empty integration nodes and persists as schema 3
    And a changed integration node or digest changes the plan hash and refuses stale resume
```

---

## Feature: Verification mapping

```gherkin
@verification @adr-088
Feature: The change is covered by automated checks

  Scenario: core and provider tests
    Then `crates/nod-domain` tests cover the env parser, protocol v2 types, manifest agreement and state aliases
    And `crates/nod-application` tests cover desired validation, expected annotation, kind/id matching and conflicts
    And `crates/nod-infrastructure` tests cover config rejection, dependency validation, env isolation, legacy state read/migration
    And `tests/provider_contract.rs`, `http_provider_contract.rs`, `integration_contract.rs`, `cli_contract.rs`, `mcp_server.rs`, `streaming_cli.rs` cover the public surface
    And provider crate tests cover Authentik and Cloudflare kind/manifest agreement
    And schema snapshots are regenerated for the renamed and added operations
```
