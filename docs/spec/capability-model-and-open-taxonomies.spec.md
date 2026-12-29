# nod — Capability Model, Node Runtime and Open Taxonomies Specification

> Gherkin feature specification for ADR-063
> (`../adr/063-capability-model-runtime-and-open-taxonomies.md`): capability
> identifiers/descriptors/registry, effective capability set, node runtime,
> open roles/labels, secret backends, formats, templates, artifact kinds/
> transports, provider operations, audit operations and current config/state
> schemas. Scenarios are observable against the domain/infrastructure types
> and config/schema tests; no real network is required.

---

## Feature: Capability identifiers and descriptors

```gherkin
@capability @model @adr-063
Feature: Capabilities are validated, described and registered

  Scenario Outline: valid capability ids are namespaced lowercase segments
    Then id `<id>` is valid
    Examples:
      | id                      |
      | exec.eval               |
      | exec.build              |
      | store.pull              |
      | transport.iroh          |
      | provider.run.cloudflare |
      | exec-2.build_v1         |

  Scenario Outline: invalid capability ids are rejected
    Then id `<id>` is rejected
    Examples:
      | id         |
      | `exec`     |
      | `.exec`    |
      | `exec.`    |
      | `Exec.Build` |
      | `exec build` |
      | `exec/b`   |

  Scenario: descriptors validate and declare requirements and limits
    Given a `CapabilityDescriptor` with id, version, description
    Then non-empty version/description are required
    And limits must be non-zero when present
    And requirements include nix, systemd, root, network, architectures,
      provider_binary/provider_plugin_version, open transports and features
    And arbitrary plugin metadata strings are accepted

  Scenario: built-in registry lists all core capabilities
    Then `NodeCapabilitySet::builtin()` contains the built-in capability ids
      for exec, store, git/source, provider, coordinate, peer/transport,
      audit/approval/desired, build (`build.execute`, no artifacts feature
      precondition; builders use core store serving) and cache
      (cache.serve/status/push/verify/gc/pin/unpin/export/delete/rebuild/
      fetch/peers/peer/prefetch/keys/scrub/repair)
    And `store.pull`/`store.serve` have descriptor version 2 with nix/network/
      Iroh requirements and no artifacts/cache feature gate
    And `validate()` succeeds

  Scenario: plugin descriptors extend the registry without shadowing built-ins
    Given node config capabilities.descriptors contains `plugin.echo`
    And a provider manifest contains `provider.run.custom`
    When the capability registry is loaded
    Then both descriptors are registered
    And registering a descriptor that shadows a built-in or duplicates an id
      is rejected
    And unknown configured ids are ignored for effective capabilities but
      reported by `unknown_configured`
```

---

## Feature: Effective capability set

```gherkin
@capability @runtime @adr-063
Feature: Effective capabilities are configured ∩ runtime preconditions ∩ local policy

  Scenario: configured, available and policy-allowed capabilities are effective
    Given configured `exec.build`, `exec.eval`, `transport.iroh`
    And the runtime environment has nix/network/systemd/root/arch/transports
    When the effective set is computed
    Then the result is sorted and deduplicated
    And each effective capability carries version, features, limits,
      satisfied precondition labels and stability

  Scenario: missing preconditions remove capabilities
    Given configured `exec.activate`, `exec.eval`, `exec.status`
    And the environment has nix/systemd/root missing
    Then only `exec.status` remains effective
    And unmet preconditions report the missing labels

  Scenario: local policy can restrict capability existence
    Given a `policy_allowed` set containing only `exec.status`
    Then configured `exec.eval` is not effective

  Scenario: provider and transport preconditions
    Given a plugin capability requires provider binary `cloudflare` version
      `0.1.0` on arch `x86_64`
    Then it is effective only when the binary/version/arch match
    And a transport-requiring capability is effective only when that transport
      is in the runtime environment

  Scenario: no implicit all-capable default
    Given default node config
    Then the effective capability list is empty
    And `exec.command` requires `[exec.command] enabled = true` and features
    And `build.execute` has no artifacts feature precondition; builders need
      their adapter registry/config and core store serving
    And `store.pull`/`store.serve` require nix, network and Iroh transport
      readiness (not artifacts/cache); enabling `store.pull`, builder roles,
      `build.execute` nodes and GitOps pull targets additionally requires node
      identity plus enabled Iroh (validated and module-asserted);
      `store.push` and cache/artifact capabilities keep their feature
      preconditions
    And transport capabilities require the corresponding enabled transport
```

---

## Feature: Node descriptor and runtime identity

```gherkin
@node @descriptor @adr-063
Feature: One node runtime advertises a secret-free descriptor

  Scenario: descriptor carries node metadata and effective capabilities
    Given a node config, identity and runtime environment
    When the descriptor is built
    Then it has node id, tenant, trust domain, labels, tags, open roles,
      agent version, protocol versions, effective capabilities, limits and
      transport readiness descriptors
    And it contains no key material, tokens or secrets

  Scenario: transport readiness is advertised
    Given `transport.iroh` is enabled and bound
    Then the descriptor's iroh transport entry is ready with a `nod-iroh:v1:`
      ticket, relay mode, configured relays and connected relays
    Given `transport.tls_fallback` is enabled
    Then the descriptor's tls_fallback entry is ready with its endpoint
    Given transports are disabled
    Then no transport descriptors are advertised
```

---

## Feature: Open roles, labels and tags

```gherkin
@roles @labels @adr-063
Feature: Roles, labels and tags are open metadata, never capabilities

  Scenario: arbitrary role labels are accepted
    Given a host with roles `k3s-control-plane`, `gpu-builder`, `cache`
    Then role validation succeeds
    And `--role` matches any role case-insensitively
    And capabilities remain the only ability/authorization model

  Scenario: role label validation
    Then empty, untrimmed, over-128-character or control-character role
      labels are rejected
    And exact duplicates are deduplicated preserving order
    And NixOS `nod.roles` is an open list of role strings (no singular enum)

  Scenario: node config roles/tags/labels are validated
    Given `[roles]`, `[tags]` and `[labels]` in node config
    Then labels need non-empty keys, tags/roles follow token/role validation
    And invalid labels/tags/roles fail node config validation
```

---

## Feature: Open secret backends

```gherkin
@secrets @open @adr-063
Feature: Secret backends are data descriptors resolved from config, providers and built-ins

  Scenario: built-in descriptors are plain data
    Then built-in descriptors exist for `sops` and `agenix`
    And each declares detection paths, secret globs, check/rekey argv
      templates, env names and settings
    And the domain type has no closed vendor enum

  Scenario: backend precedence and override
    Given built-in descriptors, `.nod.toml [secrets.backends.<id>]` descriptors,
      provider manifest `secret_backends` and explicit overrides
    When descriptors are resolved
    Then later descriptors with the same id replace earlier ones
    And an unknown backend id from config is loaded as a descriptor

  Scenario: detection and glob discovery
    Given files matching a descriptor's detection path
    Then the first descriptor whose path/glob matches is detected
    And matching secret files are found by its secret_globs
    And no matching descriptor yields the `none` sentinel

  Scenario: check and rekey execute descriptor templates
    Given a detected descriptor
    When secrets are checked
    Then the check_command is run with `{file}` replaced for each secret file
    And named env variables are inherited, never secret values in config output
    And a failing command produces an invalid report with its error
    When rekey runs
    Then `{file}` is substituted in rekey_command per file
    And dry_run lists files without modifying them
    And backup defaults on (creating `.bak`) unless `--no-backup`
    And a missing rekey command reports an error
```

---

## Feature: Open formats, templates, artifact kinds/transports, provider operations and audit operations

```gherkin
@open @taxonomies @adr-063
Feature: User-extensible dimensions are open validated ids or generic data

  Scenario: topology/inventory formats resolve through a renderer registry
    Then built-in renderers include `mermaid`, `dot`, `json`, `ansible`,
      `prometheus`
    And `FormatId` accepts arbitrary trimmed ids up to 64 chars
    And an unknown format is a config error naming registered formats
    And registering a new format id is supported and rejects duplicates

  Scenario: init templates are open
    Given `nod init --template <selector>`
    Then built-ins `minimal`, `fleet` and `server` are generated locally
    And a directory path containing `flake.nix` is copied recursively
    And a named template under `$NOD_TEMPLATE_DIR` or
      `$XDG_CONFIG_HOME/nod/templates` / `$HOME/.config/nod/templates` is
      copied
    And the generated flake/.nod.toml validates against current schema
      (no `[nod]`, no `role = "server"`, no SSH)
    And a non-empty target directory is refused

  Scenario: artifact kinds and transports are open ids
    Then the core artifact default/understood kind is `generic`; no closure
      artifact kind exists in core (Nix closures use store-path distribution)
    And any validated kind id 1..=64 chars is carried through opaquely
    And `ArtifactSource {transport, address}` accepts an open transport id
    And an unregistered transport fails at pull as `artifact.unavailable`
    And `http(s)://` addresses resolve to `http` and other addresses default
      to `iroh`

  Scenario: provider optional operations are invoked generically
    Given a provider handshake/manifest declares `operations`
    When the core invokes an optional operation
    Then it sends `{op: <operation>, config, ...arguments}` over JSON Lines
    And the handler/port does not hardcode an operation-specific protocol
    And the adopt use case requires the provider to advertise `adopt`

  Scenario: audit operations are open validated ids
    Then core constructors produce known labels
    And arbitrary plugin operation ids pass validation when non-empty,
      trimmed, <=128 chars and free of whitespace/control characters
```

---

## Feature: One current configuration and state schema

```gherkin
@config @schema @adr-063
Feature: Strict current schemas reject legacy names and fields

  Scenario: .nod.toml is the only discovered project config filename
    Given a directory with configuration
    When the config store searches bottom-up
    Then only `.nod.toml` is recognized
    And a legacy `nod.toml` is ignored/not discovered

  Scenario: NodConfig has no snake_case aliases
    Given JSON for `NodConfig`
    Then camelCase Nix fields deserialize
    And snake_case/legacy fields (`ssh`, fixed `role`, `depends_on` at Nix
      level, unknown fields) are rejected

  Scenario: TomlConfigStore parses its own strict snake_case sections
    Then `[defaults]` has optional flake and policy
    And `[fleet]` has build/rollout/health_checks/hooks
    And `[hosts.<name>]` has peer_endpoint, node_id, expected_capabilities,
      roles, tags, build/rollout/health_checks/hooks
    And `[integrations.<name>]` has command/settings/desired/apply/interval/
      timeout/order/env/policy
    And `[secrets.backends.<id>]` has detection_paths/secret_globs/
      check_command/rekey_command/env/settings
    And unknown sections/keys (including `[nod]`, SSH fields) fail parsing

  Scenario: NodeConfig is strict at every level
    Given node TOML
    Then unknown fields at any level, relative durable paths, invalid
      ids/urls/limits are rejected
    And all documented sections parse and round-trip
    And the generated NixOS node module schema matches the Rust schema
```
