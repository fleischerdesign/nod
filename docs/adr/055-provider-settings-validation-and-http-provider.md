# ADR-055: Provider Settings Validation and Generic HTTP Provider

> **Amended by ADR-088 (2026-12-29):** protocol v2 replaces `capabilities`
> with `kinds` descriptors and **removes the manifest capability-equality
> exception**: name, protocol, kinds (id, description, canonical schema),
> operations, required permissions and ownership must match strictly. The
> generic HTTP provider is protocol 2 with `kinds: []` (open). The core also
> validates desired documents/derived resources against kind attribute schemas,
> annotates expected state and providers report per-change `conflict` errors
> (HTTP refetches before each mutation), and integrations support `env_files`
> allowlisted child environments. Historical v1 wording below is superseded.

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-030 (provider loading and protocol)
- **Related:** ADR-047 (machine interface contract), [provider-settings-http.spec.md](../spec/provider-settings-http.spec.md)

## Context

ADR-030 made `settings_schema` part of the provider handshake, but the core
only checked its rough shape and that required keys were present. A provider
could declare a JSON Schema with types, enums, bounds or nested properties and
the core would still hand invalid settings to it, pushing validation into every
provider. The ecosystem also needed a demonstration that a provider can be
written with no core imports and no Rust dependency: a manifest-driven generic
REST provider.

## Decision

### 1. Core JSON Schema validation

`application/provider_settings.rs` validates provider settings against the
handshake's `settings_schema` using the `jsonschema` crate (`0.67`,
`default-features = false`). A missing (`null`) or empty (`{}`) schema allows
any settings, preserving compatibility with providers that do not describe
their settings. Otherwise:

- the schema must be a JSON object; if it has a `type`, the type must be
  `"object"`; `required` must be an array of strings;
- the schema is compiled as JSON Schema 2020-12; a schema that cannot be
  compiled is a provider error;
- every validation error is reported as `NodError::Provider` with the instance
  path prefixed with `settings`, for example `settings/baseUrl: ...` or
  `settings: ...` when the error is at the root.

Validation runs in the application layer before observe/plan/apply in the
reconcile use case and in `nod provider test`; `nod provider schema` prints the
handshake schema. The domain keeps settings as an opaque JSON value.

### 2. Generic HTTP provider

`providers/http/` contains `nod-provider-http.py` (Python 3 standard library
only, no nod imports) and `provider.json`. The provider is manifest-driven:

- Manifest: name `http`, version `0.1.0`, protocol `1`, capabilities `[]`
  (any resource kind), ownership `marker`, a description and a sandbox fixture
  for `http.item` `conformance`.
- Flake package `nod-provider-http` installs a shell wrapper that executes the
  Python script and installs `provider.json` next to it; the `providers` flake
  check verifies the package and manifest.
- Settings schema requires `baseUrl` and `resources`, with optional `tokenEnv`
  (name of an environment variable holding a bearer token), `headers` (map of
  literal string headers) and per-kind `resources` entries:
  - `list`, `create`, `update`, `delete`: each requires `method` and `path`;
  - `idField` (default `id`), `listField` (optional dot path to an array),
    `ownedField` (optional dot path to the ownership marker), `ownedValue`
    (default `nod`), `includeIdInBody` (default `true`).
- Path templates substitute `{id}` with the URL-encoded resource id. List
  responses are either an array or an object containing an array at
  `listField`. Attributes are the item object without `idField` and without
  `ownedField` when configured. Create/update bodies are the attributes plus
  the id field when `includeIdInBody` is true and the marker field when
  `ownedField` is configured.
- Ownership: an observed item is owned when its `ownedField` value equals
  `ownedValue`. When `ownedField` is not configured, every observed resource
  is reported `owned: false`. `plan` creates with `owned: true`; updates and
  deletes carry the observed `owned` flag; deletes are `destructive: true`,
  creates and updates are not. A desired kind not configured in
  `settings.resources` is a `config` error. The core refuses every change to an
  unowned resource, and `nod provider test` rejects a destructive change on an
  unowned resource; `apply` also refuses an unowned change per entry with a
  `config` error.

### 3. HTTP error and condition mapping

| HTTP result | Provider error kind | Core / provider behavior |
|---|---|---|
| 401, 403 | `auth` | auth failure; `apply` also records an `auth` condition |
| 429 | `rate-limited` | `Retry-After` integer seconds becomes `retry_after_secs`; `apply` records a `rate-limited` condition |
| 5xx, transport error, invalid JSON response | `transient` | retryable provider failure |
| Other non-2xx status | `config` | configuration error |
| Malformed response shape | `protocol` | protocol error |

A top-level `{"error": {"kind", "message", "retry_after_secs"?}}` is returned
for observe/plan failures and for apply failures that are not per-change; the
core maps `rate-limited` with `retry_after_secs` to `NodError::RateLimited`.
`apply` reports per-change results as
`{id, ok, message, error: {kind, message, retry_after_secs?}}` and collects
`auth`/`rate-limited` conditions, deduplicated by kind and message. The
`Condition` wire type carries only `kind` and `message`; it has no
`retry_after_secs` field. The retry hint is carried on `ProviderError` (and
therefore on the failed change's `error` object and on top-level errors), not
on a `Condition`.

The core computes rollback inverses from the approved changes and the
post-apply observation; the provider protocol has no inverse field. Contract
tests exercise create, update, delete and rollback of each through the same
supervisor and reconcile use case as production.

### 4. Conformance and manifest agreement

`nod provider test` keeps the existing checks and now validates settings
against the handshake schema before observe/plan/apply. Manifest agreement
checks name, protocol, declared operations, required permissions and ownership
mode against the handshake. Capability equality between `provider.json` and the
handshake is **not** enforced: the observed `providers/authentik` manifest
lists only `authentik.group` and `authentik.user` while its handshake lists
eight kinds. Runtime capability enforcement still uses the handshake
(`check_capabilities` rejects observed resources or proposed changes outside a
non-empty handshake capability list), and the manifest mismatch is left as an
observed, unenforced discrepancy rather than silently normalized.

The HTTP provider contract tests run a Python stdlib HTTP server in a temporary
directory and copy the provider script with a `/bin/sh` wrapper because
`/usr/bin/env` is not present in the Nix build sandbox. They cover CRUD with
ownership and rollback, custom ids/array lists/`includeIdInBody`, auth headers
and `tokenEnv`, 401/429 mapping during observe and apply, invalid settings
rejection and `nod provider test --write` conformance.

## Consequences

- Providers get real JSON Schema validation from the core with a stable path
  in the error message; malformed settings fail before any API call.
- A provider can be written in any language with a JSON parser and HTTP
  client; the HTTP provider demonstrates the protocol without adding an HTTP
  client to the core.
- Manifest capability drift remains observable (and documented) rather than
  enforced; providers that rely on handshake capabilities still behave
  correctly at runtime.
- Settings schema validation is compiled into the core with
  `jsonschema` default features disabled, keeping the dependency surface small.

## Rejected alternatives

- **A provider SDK crate** — locks providers to Rust and duplicates the
  protocol; the generic HTTP provider is the SDK demonstration instead.
- **Letting each provider validate only its own settings** — pushes the same
  path/error handling into every provider and delays failure until after the
  provider starts.
- **Requiring manifest/handshake capability equality** — would break the
  observed authentik manifest without adding runtime safety; handshake
  capabilities already enforce the runtime contract.
- **A bespoke HTTP abstraction in the core** — the core must not gain an HTTP
  client because one provider needs one; the provider owns HTTP.
- **Carrying `retry_after_secs` on conditions** — conditions describe a state,
  not a per-change error; retry hints stay on `ProviderError`.

## Implementation

Delivered by the provider ecosystem phase: `application/provider_settings.rs`,
`providers/http/nod-provider-http.py`, `providers/http/provider.json`, the
`nod-provider-http` package and `providers` check in `flake.nix`, settings
validation wiring in `application/use_cases/reconcile.rs` and
`commands/provider.rs`, `tests/http_provider_contract.rs`, and
`Cargo.toml` (`jsonschema 0.67` with `default-features = false`). See
[provider-settings-http.spec.md](../spec/provider-settings-http.spec.md).
