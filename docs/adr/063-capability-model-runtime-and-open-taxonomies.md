# ADR-063: Capability Model, Unified Node Runtime and Open Taxonomies

> **Accepted amendment (ADR-095 revision 2, 2026-12-31; accepted for intent
> schema v1 and loader v1 by the CFG-3 contract, 2027-01-01):** section 4
> ("One current configuration and state schema; no compatibility layer")
> applies to nod runtime/daemon state, `.nod.toml`, `NodeConfig` and
> approvals/audit layouts. Repository-canonical configuration artifacts
> introduced by the configuration layer — intent files, the vendored Nix
> loader and its anchor — are intentionally schema-versioned **in the user's
> Git repository** and migrate forward through reviewable commits
> (`schema_version`, migration tooling, proof and normal Git history). This is
> an explicit narrow exception to section 4: those artifacts are user-owned
> repository data whose history must stay readable, not nod runtime state.
> Intent schema v1 (`schema_version: 1`) and loader v1 (`nod/loader.nix`,
> `loaderVersion: "1"`) are the first schema-versioned repository-canonical
> artifacts; CFG-4 fields arrive through schema v2 with a reviewable
> migration. **CFG-4b (2027-01-01):** intent schema v1/v2 and loader v1/v2
> coexist in the same repository family: v1 documents and loader v1 stay
> byte-identical and readable; v2 is a superset accepted by loader v2, and a
> repository upgrades through `nod config init --upgrade` (a reviewable commit
> proven by equal drvPaths), never by rewriting v1 files. Service/nod state
> still follows the one-current-schema rule; no compatibility shim is implied
> for node state or config files. See
> [ADR-095 revision 2](095-intent-compiled-configuration-overlays.md) D7 and
> [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md)
> §18 and §20.

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-006 (unified target selection), ADR-018 (pluggable secrets), ADR-019 (store optimization), ADR-020 (topology export), ADR-021 (day-0 scaffolding), ADR-030 (provider protocol)
- **Related:** ADR-064 (node protocol and identity), ADR-065 (Iroh transport), ADR-067 (SSH-free execution), [capability-model-and-open-taxonomies.spec.md](../spec/capability-model-and-open-taxonomies.spec.md)


> **Amended 2026-12-27 (ADR-084):** `store.pull`/`store.serve` are core
> store-path distribution capabilities with descriptor version `2` (nix,
> network and Iroh requirements; no artifacts/cache feature gate).
> `store.push` and cache/artifact capabilities retain their feature
> requirements. Core artifact kind remains `generic`; open kind ids are carried
> opaquely and no closure artifact kind exists in core.

## Context

The pre-Iroh tree mixed several mutually exclusive target modalities
(`TargetKind`, fixed host `HostRole`, SSH profiles), vendor lists for secret
backends (`sops`/`agenix`/`custom`/`none`), closed topology/inventory format
enums and scaffold templates, hardcoded artifact transport/kind strings, a
fixed provider `adopt` operation, and fixed capability ids duplicated across
configuration/engine/config tables. Host "role" was both a closed enum and a
pretend capability; a node's abilities were implied by mode rather than
declared. The Iroh migration needed one ability model (capabilities) and one
runtime where every managed node runs the same binary, with user-extensible
dimensions expressed as open validated labels/descriptors and extension points
resolved by adapters.

## Decision

### 1. Capabilities are the ability and authorization model

- `NodeCapabilityId` is a validated namespaced identifier
  (`^[a-z0-9][a-z0-9_-]*(\.[a-z0-9][a-z0-9_-]*)+$`, max 128 chars), e.g.
  `exec.eval`, `exec.build`, `exec.activate`, `exec.rollback`, `exec.health`,
  `exec.probe`, `exec.status`, `exec.generations`, `exec.store`, `exec.events`,
  `exec.logs`, `exec.command`, `store.pull`, `store.push`, `store.serve`,
  `git.sync`, `source.import`, `provider.run`, `coordinate.plan`,
  `coordinate.apply`, `coordinate.sync`, `coordinate.provider`, `peer.connect`,
  `transport.tls`, `transport.iroh`, `sign.audit`, `approvals.mediate`,
  `desired.gitops`, `cache.serve`, plus the I10 cache capabilities
  (`cache.status`, `cache.push`, `cache.verify`, `cache.gc`, `cache.pin`,
  `cache.unpin`, `cache.export`, `cache.delete`, `cache.rebuild`,
  `cache.fetch`, `cache.peers`, `cache.peer`, `cache.prefetch`, `cache.keys`,
  `cache.scrub`, `cache.repair`; ADR-072–074) and plugin/provider capabilities
  such as `provider.run.cloudflare`.
- `CapabilityDescriptor` carries id, version, protocol features, description,
  open requirements (`nix`, `systemd`, `root`, `network`, `architectures`,
  `provider_binary`, `provider_plugin_version`, open `transports` and
  `features` lists), limits (`max_concurrency`, `max_blob_bytes`,
  `operation_timeout_secs`, `idle_timeout_secs`), streams/events names,
  optional schema references, stability (`stable`/`experimental`/`deprecated`)
  and opaque metadata. Descriptors validate structurally.
- `NodeCapabilitySet` is the single registry: built-in descriptors plus plugin
  descriptors from `NodeConfig.capabilities.descriptors`, enabled provider
  configs (`capability_descriptors`) and provider manifests
  (`provider.json`, including `providers.config_dir`). Plugin descriptors may
  not shadow a built-in or duplicate an id. Unknown configured ids are never
  silently authorized or routed.
- Effective capability set = configured `capabilities.enabled` ∩ runtime
  preconditions detected locally (`CapabilityEnvironment`) ∩ local policy
  allowance (`policy_allowed`). No implicit all-capable default; empty enabled
  list advertises no capabilities. `exec.command` exists only when
  `[exec.command] enabled = true`; `store.pull`/`store.serve` require nix,
  network and Iroh transport readiness (not artifacts/cache); `store.push` and
  artifact/cache operations keep their feature preconditions; `transport.iroh`/
  `transport.tls` require configured transport readiness.
- `NodeDescriptor` is the secret-free advertisement: node id, tenant/trust
  domain, labels, tags, open roles, agent version, protocol versions,
  effective capabilities (version/features/limits/preconditions/stability),
  limits and transport readiness descriptors (Iroh ticket/relay mode/connected
  relays, TLS endpoint).
- Roles, labels, tags are open metadata/selectors, never grants. Role labels are
  trimmed, non-empty, <=128 chars, control-character-free, deduplicated and
  matched case-insensitively where filtering; capabilities alone decide what a
  node may execute.

### 2. One node runtime, one binary

Every managed machine runs the same `nod` binary/node runtime. "Agent",
"coordinator", "GitOps runner", "cache node" and provider runner are
configuration presets over capabilities, not binaries or exclusive modes. The
engine stays the single fleet-semantics implementation; capability execution is
routed to the local or remote node port (ADR-067). Local CLI/MCP, the local
Unix-socket API, the node protocol and the coordinator worker share the same
domain/application services and catalog. GitOps 2.0 (ADR-075) makes the node
runtime the default of `nod daemon` and GitOps/provider/pull workers optional
configurations; a scope or enabled pull requires the `desired.gitops`
capability explicitly in manual node config (the module appends it when
`node.gitops` is set).

### 3. Open taxonomies and extensible extension points

The following dimensions are open validated ids or data descriptors, resolved
through adapters/registries or generic protocol fields:

- **Secret backends**: `SecretBackendId` (validated non-empty trimmed id, max
  128) with `SecretBackendDescriptor { detection_paths, secret_globs,
  check_command, rekey_command, env, settings }`. Built-in `sops` and `agenix`
  descriptors are ordinary descriptors in infrastructure; users add/override
  descriptors via `.nod.toml [secrets.backends.<id>]` and provider manifests
  (`secret_backends`). The domain knows no vendor list; `none` is the sentinel
  when no descriptor matches. Commands are argv templates where `{file}` is
  substituted; inherited env is named, never valued in config reports.
- **Topology/inventory formats**: open `FormatId`; built-in renderers for
  `mermaid`, `dot`, `json`, `ansible`, `prometheus` live in an infrastructure
  `TopologyRendererRegistry` that can register more ids; unknown formats are a
  typed config error. The domain carries only `FleetTopology` data.
- **Init templates**: `nod init --template <id|path>` accepts built-ins
  `minimal`, `fleet`, `server`, a template directory path, or a template under
  `$NOD_TEMPLATE_DIR` / `$XDG_CONFIG_HOME/nod/templates` (or
  `~/.config/nod/templates`). Scaffolded output matches the current schema
  (`.nod.toml` `[defaults]`/`[fleet]`, flake `config.nod.roles` lists, no
  `[nod]`/`role = "server"` legacy forms, no SSH).
- **Artifact kinds and transports**: `ArtifactKind` is an open validated id
  (core default/understood kind is `generic`; other ids are carried opaquely
  and validated by consumers); Nix closures use core store-path distribution
  (ADR-084), not artifact kinds. `ArtifactSource { transport, address }` uses
  an open transport id resolved through registered source adapters (`iroh`,
  `http`, plugins).
- **Provider optional operations**: provider handshake/manifest `operations`
  is a list of advertised optional operation names; the core invokes them
  through the generic `invoke_operation(operation, config, arguments)` JSON
  Lines exchange (arguments merged into the request object alongside `op` and
  `config`). `adopt` is a use case that checks the advertised `operations`
  list and calls the generic port; it is not a hardcoded protocol branch.
- **Provider config**: `ProviderNodeConfig` carries `capabilities` and
  `capability_descriptors`, allowing a provider plugin to advertise new node
  capabilities; `NodeConfig` no longer gates capabilities with a fixed
  builtin-only enumeration.
- **Audit operation/category**: `AuditOperation` is an open validated string
  with typed core constructors (ADR-061); consumers must accept arbitrary
  validated plugin ids.
- **Capability requirements**: expressed as open requirement fields and labels
  (`transports`, `features`, `architectures`, provider binary/version) rather
  than closed enums; plugin adapters can require new feature labels.

Closed enums remain only where the values are protocol/state-machine/error
semantics (for example `DeploymentAction`, `RolloutStrategy`, `HealthVerdict`,
`PolicyDecision`, `PolicyEffect`, `ErrorKind`, `IrohRelayMode`,
`AuthorityKind`, provider `ProviderOrder`/`OwnershipMode`, protocol message
enums) or NixOS module options for those core semantics. Roles are no longer a
NixOS `lib.types.enum` or singular `options.nod.role`; `roles` is an open list
validated at runtime.

### 4. One current configuration and state schema; no compatibility layer

- `.nod.toml` is the only project config filename; `nod.toml` and legacy
  sections/aliases are not discovered. `NodConfig` is camelCase Nix JSON with
  `deny_unknown_fields`; `TomlConfigStore` parses snake_case `.nod.toml` with
  its own strict structs and no snake_case aliases on `NodConfig`.
- `NodeConfig` is strict TOML with `deny_unknown_fields` at every level; old
  SSH fields/helpers (`SshProfile`, `ssh_args`, `TargetKind`, fixed
  `HostRole`, `--user/--port/--identity-file`, daemon SSH bridge) are removed
  and rejected if present.
- One current on-disk state layout and one approvals/audit format; legacy
  layouts/migrations/backups are rejected rather than read (ADR-060). The
  scaffold output and config schema snapshots are kept in sync by tests.

## Consequences

- Any node can expose exactly the capabilities it is configured and locally
  able to execute; roles/labels/tags are free for operators and never silently
  authorize an operation.
- Plugins/providers can add capabilities, secret backends and formats without
  editing domain logic; core stays vendor- and SaaS-agnostic.
- Strict schemas and rejection of legacy fields/layouts make configuration
  mistakes loud instead of silently ignored; there are no compatibility shims
  to maintain.
- Adding a capability requires a descriptor and an executor, not a new binary
  or mode; the effective set is deterministic and sortable for tests/schemas.
- Open ids need validation and clear error paths; tests cover arbitrary values
  and unknown-field rejection.

## Rejected alternatives

- **Keep fixed host roles/modes as capability proxies** — mixes metadata with
  authority and prevents operator-defined presets; capabilities plus open role
  labels separate selection from execution.
- **Closed vendor enums for secrets/formats/templates/transports** — every new
  tool would require a core change and release; descriptors plus adapter
  registries keep core generic.
- **Separate binaries per role** — fragments UX, protocol and upgrade paths;
  one binary with capability presets is the product invariant.
- **Backward-compatible aliases and legacy migrations** — preserve ambiguous
  semantics and unverified layouts; the project chose one current schema and
  explicit out-of-band migration.
- **Hardcode optional provider operations in the protocol** — new provider
  actions would require protocol releases; generic operation invocation keeps
  providers extensible.

## Implementation

`domain/capability.rs`, `domain/host.rs`, `domain/secret.rs`,
`domain/topology.rs`, `domain/artifact.rs`, `domain/audit.rs`,
`domain/config.rs`, `domain/node_config.rs`,
`infrastructure/capabilities.rs` (preconditions, plugin registry loading),
`infrastructure/secret/pluggable_secret_store.rs`,
`infrastructure/topology_render.rs`, `nod-node/src/local/scaffold_flake.rs`,
`domain/provision.rs`, `infrastructure/config/toml_config.rs`,
`infrastructure/config/node_config.rs` and schema snapshots under
`docs/reference/schemas/`. See
[capability-model-and-open-taxonomies.spec.md](../spec/capability-model-and-open-taxonomies.spec.md).
