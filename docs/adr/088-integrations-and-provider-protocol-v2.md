# ADR-088: Integrations and Provider Protocol v2

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** maintainers
- **Refines:** ADR-030 (provider loading and protocol), ADR-031 (configuration model), ADR-032–040 (adoption, singletons, deletions, derivations, ownership and authority), ADR-055 (provider settings validation and HTTP provider)

## Context

nod used "provider" for two different things: the user's declared fleet instance
(an Authentik installation, a Cloudflare zone: adapter + settings + desired
state + policy + schedule + credentials) and the executable adapter that speaks
the JSON-Lines protocol (`nod-provider-authentik`). That conflation leaked into
configuration keys, CLI commands, MCP tools, audit text, state paths and error
messages, and it caused real bugs:

- ownership records, rollback plans and locks were named after the handshake
  provider name in some paths, and after the declaration name in others;
- a plan saved under `report.provider` could not be found by rollback, which
  loaded it under the declaration name;
- two declarations of the same adapter could not be reasoned about
  independently;
- a handshake could declare `capabilities` in a shape that did not carry any
  attribute schema, and the manifest/handshake capability check was explicitly
  disabled even for the authentic first-party providers;
- desired documents were not validated against provider schemas before an
  observation, so typos surfaced late or as provider-side failures;
- an apply could overwrite a resource that changed between plan and write;
- credentials had to be replicated into the daemon's own systemd environment
  because integration declarations could not name environment files;
- the NixOS module required manual `systemd.services.nod-daemon.path` wiring
  for provider packages and had an ambiguous `nod.node.providers.reconcile`
  switch next to the adapter plugin runner configuration.

## Decision

### 1. Two words, two concepts

- **Integration** — the user-facing declared instance, keyed by its name in the
  fleet declaration (for example `cloudflare-prod`, `authentik`). It owns
  provider adapter + settings + desired state + policy + schedule + credentials
  and the on-disk state keyed by that name.
- **Provider** — the executable adapter/plugin that speaks the JSON-Lines
  protocol with `Handshake` and `provider.json` (`Manifest`), for example
  `nod-provider-authentik`. Provider protocol types and binary names stay
  `Provider*` / `nod-provider-*`.
- **Resource** — `{kind, id, attributes}` as today.

Public declaration surface:

- `.nod.toml` and the `nod` flake output use `integrations` instead of
  `providers`. A legacy `[providers.<name>]` section or `providers` flake key is
  rejected with a configuration error naming `integrations`.
- The NixOS fleet module exposes `services.nod.integrations.<name>`.
  `provider` accepts a Nix package derivation (resolved with `lib.getExe`; nod
  provider packages set `meta.mainProgram`) or an executable path string. The
  module appends derivation providers to `systemd.services.nod-daemon.path`
  with `lib.mkAfter`, and checks `environmentFiles` and file-backed `desired`
  paths in the unit's `preStart`.
- `dependsOn` lists integration names. Unknown names and cycles are rejected at
  Nix evaluation and again when Rust loads declarations.
- Node configuration separates `[integrations] reconcile` (the daemon
  integration loop) from `[providers] config_dir/enabled` (node capability
  plugin adapter runners). `nod.node.integrations.reconcile` replaces the
  ambiguous `nod.node.providers.reconcile`; the old key is rejected.
- CLI: canonical user surface is
  `nod integration status|plan|apply|rollback|adopt|check`. Adapter-author
  commands remain `nod provider list|inspect|schema|test`.
- Catalog/MCP: `provider_status|provider_plan|provider_apply|provider_rollback`
  become `integration_status|integration_plan|integration_apply|integration_rollback`;
  `integration_check` is added. Adoption stays a CLI-only `cli_integration`
  policy capability alongside the renamed CLI operations.
- Declaration, state and use-case types use `Integration*`; provider protocol
  types (`Handshake`, `Manifest`, `ProviderError`, `ProviderFactoryPort`, …)
  remain `Provider*`.

### 2. Provider protocol v2

`PROTOCOL_VERSION = 2`. The v1 `capabilities: Vec<String>` field is replaced by
`kinds: Vec<KindDescriptor>` on both `Handshake` and `Manifest`:

```json
{"id": "dns.record", "description": "A DNS record in the zone", "attributes_schema": {"type": "object"}}
```

`description` defaults to the empty string and `attributes_schema` defaults to
`{}` (any attributes allowed). An empty `kinds` list is an open provider (the
generic HTTP provider); a non-empty list is enforced on observed resources,
proposed changes and declarations.

`nod provider test` enforces strict manifest/handshake equality: name,
protocol, kinds (id + description + canonical JSON Schema), operations,
required permissions and ownership. The v1 "capability equality is not
enforced" exception is removed; every shipped `provider.json` matches its
handshake, including the full Authentik permission set and all eight kinds.

All shipped providers implement protocol v2: Authentik (8 kinds),
Cloudflare (`dns.record`, `zone.settings`), example (`example.record`), and HTTP
(open, `kinds: []`). Their kind descriptors carry meaningful attribute schemas
and their `applied`/`adopted` entries carry `kind`.

### 3. Desired-state validation in the core

Before observe/plan, the core validates the desired document against the
handshake:

- duplicate `(kind, id)` within `resources` or `absent` is a configuration
  error;
- a resource present in both `resources` and `absent` is a configuration error;
- when `kinds` is non-empty, every kind in `resources`, `absent`, and each
  derivation's source and template must be declared;
- each resource's attributes are validated against its kind's
  `attributes_schema` using the shared JSON Schema machinery, with paths such
  as `desired.resources[0] (dns.record/A:www).attributes/ttl`;
- derived resources are validated again after `{member}` expansion, so a
  placeholder that expands to a wrong type is reported against the expansion
  path (`desired.derive[0] (\`rule\`, kind/id).attributes/...`).

`nod integration check [NAME]` performs the offline checks: load declarations
(and dependency/cross-integration validation), spawn each provider adapter for
its handshake only, validate settings, desired state and environment presence.
It never calls observe or writes through the provider. It is also catalog
operation `integration_check` (`open_world: false`, read-only).

### 4. Expected-state conflicts

`Change` gains `expected: Option<ObservedResource>` (serde default). Before
calling apply, the core annotates every approved Update/Delete with the
observed resource from its observation; Create has no expected state. Providers
must check the current state before mutating Update/Delete and return a
per-change failure with `error.kind = "conflict"` when the resource vanished or
its attributes changed:

- example and HTTP providers refetch the file/list state before each mutation;
- Cloudflare refetches the record list or zone settings before each mutation;
- Authentik checks against snapshots it fetches at the start of apply (its
  documented limitation: there is no atomic per-object conditional write, so a
  concurrent change between snapshot and write is not detected).

The check and the subsequent provider write are two API calls where the API
offers no conditional mutation; providers document that window honestly.
`ProviderError` documents `conflict` among its kinds, per-change conflicts stay
failures (never downgraded to conditions), and the core matches apply results
by `(kind, id)` rather than `id` alone.

### 5. Identity, state and ownership

Ownership records, rollback plans, locks and state files are keyed by the
integration name (declaration key), never by the handshake provider name.
`Ownership.provider` and `RollbackPlan.provider` are renamed `integration`
with `#[serde(alias = "provider")]` so existing files deserialize. Storage moves
to `<state_dir>/shared/integrations/`; loading falls back to the legacy
`<state_dir>/shared/providers/` directory when the new file is missing, and the
next save migrates the record and removes the legacy file. Locks consider a
live legacy lock and reclaim a stale one. The plan save/load/clear bug is fixed
and covered by a two-integration test sharing one adapter.

Declaration loading rejects duplicate ownership across integrations: if two
integrations declare the same `(kind, id)` in `resources` or `absent`, or a
statically named derivation template collides with another declaration, the
configuration error names both integrations. Existing within-integration
absent/derive collision checks remain.

### 6. Credential isolation and `env_files`

Integrations accept `env_files` (`environmentFiles` in the NixOS module,
projected as `env_files`). Files are parsed as `KEY=VALUE` lines with comments,
optional `export`, single/double quotes and escapes; parsing errors name the
line or key, never a value. The provider child environment is built only from
the allowlisted `env` names, taking values from `env_files` first (later files
override earlier) and then the core's inherited environment, plus the existing
explicit `PATH`; everything else is cleared. A declared name missing after both
sources is a configuration error naming the variable before the provider
starts. Values are never logged or included in errors. The daemon no longer
needs integration secrets in its own systemd `EnvironmentFile`; its unit only
receives the service environment, while integration files are read by the core
for the child.

### 7. Rollout/revision direction

`dependsOn` was declared and validated in Phase A; runtime coupling to
rollout/revision ordering, revision-pinned concurrent workers, verified
declaration history, convergent integration rollback, `nod sync rollback`
across hosts and integrations, and the single-writer placement are implemented
by Phase B and documented in
[ADR-089](089-integration-rollout-workers-and-revision-convergent-rollback.md).
This ADR's declaration and protocol surface remains the foundation for that
work.

## Consequences

- Declarations, CLI, MCP, state layout, logs and errors consistently separate
  integrations from provider adapters.
- Protocol v2 is a breaking major change: v1 adapters are rejected before use;
  manifests must match handshakes exactly; desired typos fail before observe;
  apply results are kind-aware; stale writes surface as per-change conflicts.
- State files from the previous layout remain readable and migrate on save;
  renamed `integration` fields accept old `provider` JSON.
- `integration_check` gives operators and agents an offline preflight without
  provider API access or writes.
- The integration loop and provider adapter plugin runners have separate node
  configuration keys; `providers.reconcile` is intentionally gone.

## Rejected alternatives

- **Keep "provider" for both concepts** — continued ambiguous CLI/config/state
  and caused the identity bugs fixed here.
- **Accept both `providers` and `integrations` keys** — two declarations of one
  fleet are two truths; the legacy key is rejected with a targeted error.
- **Make `kinds` schemas optional/loose** — a descriptor without a schema
  cannot validate desired state; `{}` is the explicit permissive default and
  open providers declare `kinds: []`.
- **Leave manifest equality lenient** — silent drift between shipped manifest
  and runtime contract hid the Authentik permission/kind mismatch.
- **Serialize conflict checks with a core-side lock** — providers own their
  APIs; the core annotates expected state, the provider checks before mutation
  and reports the limitation where no conditional API exists.
- **Keep state under `shared/providers/` and an alias file** — a new
  `shared/integrations/` directory with legacy read + save migration keeps the
  layout unambiguous without overwriting old files.

## Implementation

Protocol types and manifest agreement: `crates/nod-domain/src/provider.rs`;
desired validation: `crates/nod-application/src/desired_validation.rs`,
`provider_settings.rs`; reconcile conflicts and kind matching:
`use_cases/reconcile.rs`, `use_cases/adopt.rs`; provider implementations:
`providers/{authentik,cloudflare,example,http}`; declarations and config:
`crates/nod-infrastructure/src/config/{fleet,toml_config,integration_declarations}.rs`;
state: `storage/integration_{ownership,plan,state}.rs`, `state/integration_lock.rs`;
env parsing/child env: `crates/nod-domain/src/env_file.rs`,
`infrastructure/provider/process.rs`; CLI/catalog: `src/commands/integration_*`,
`application/operations/integration.rs`, `application/catalog.rs`; NixOS module:
`modules/nixos/{fleet,default}.nix`, `flake.nix`; tests:
`tests/{provider_contract,http_provider_contract,integration_contract,cli_contract,mcp_server}.rs`
and provider crate tests. See [integrations-and-provider-protocol.spec.md](../spec/integrations-and-provider-protocol.spec.md).
