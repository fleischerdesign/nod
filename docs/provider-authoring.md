# Writing a provider

A provider is a **process**, not a library. It speaks JSON Lines over
stdin/stdout; `nod` owns the protocol and the policy, the provider owns the API.
Any language with a JSON parser can implement one.

This document is the contract a provider must keep. It is deliberately smaller
than the API it wraps.

## The conversation

```
core → {"protocol": 2}
prov ← {"provider": "example", "version": "0.1.0", "protocol": 2, "kinds": [...], ...}

core → {"op": "observe", "config": {...}}
prov ← {"resources": [...], "conditions": [...]}

core → {"op": "plan", "config": {...}, "desired": [...], "observed": [...]}
prov ← {"changes": [...], "conditions": [...]}

core → {"op": "apply", "config": {...}, "changes": [...]}
prov ← {"applied": [...], "conditions": [...]}

core → {"op": "adopt", "config": {...}, "resources": [...]}   # optional
prov ← {"adopted": [...], "conditions": [...]}
```

Rules:

- One JSON object per line. stdout is protocol, stderr is log. A banner on
  stdout is a protocol violation, not a warning.
- The core starts the process, sends one request, reads one response, and
  repeats. It never parses a provider's stderr.
- Unknown operations are a bug; the core only sends what the handshake
  declares.
- Optional operations beyond observe/plan/apply are advertised by name in
  `operations` and invoked generically: the core sends an object containing
  `op` (the operation name), `config`, and the operation's arguments merged
  as object fields (non-object arguments under `arguments`). The built-in
  `adopt` use case requires `adopt` to be advertised; the protocol port itself
  has no hardcoded operation registry.

## The handshake

The first exchange, before anything is observed:

```json
{
  "provider": "cloudflare",
  "version": "0.1.0",
  "protocol": 2,
  "kinds": [
    {
      "id": "dns.record",
      "description": "A DNS record in the zone",
      "attributes_schema": {"type": "object", "properties": {"type": {"type": "string"}}}
    },
    {
      "id": "zone.settings",
      "description": "Zone edge settings singleton",
      "attributes_schema": {"type": "object"}
    }
  ],
  "operations": ["adopt"],
  "ownership": "marker",
  "settings_schema": {
    "type": "object",
    "required": ["zone"],
    "properties": {
      "zone": {"type": "string"},
      "token_env": {"type": "string", "default": "CLOUDFLARE_API_TOKEN"}
    }
  }
}
```

- `protocol` is the major version. A provider that speaks another major is
  rejected before it starts.
- `kinds` lists the resource kinds the provider manages, each with an `id`,
  an optional `description` (default empty) and an optional
  `attributes_schema` JSON Schema (default `{}` = any attributes allowed). When
  the list is non-empty, any observed resource, proposed change or declared
  kind of another kind is a protocol violation; an empty list is an open
  provider (like the HTTP provider).
- `operations` lists optional operations beyond observe/plan/apply, for
  example `adopt`. It is additive; the core only invokes advertised operations
  through the generic operation exchange.
- `required_permissions` declares credential permissions in the provider's own
  vocabulary; `nod provider test` checks the manifest agrees.
- `ownership` is `marker`, `namespace` or `none`.
- `settings_schema` describes `config` as a JSON Schema 2020-12 object
  schema. The core validates the provided settings against it before
  observe/plan/apply using the `jsonschema` crate. A missing (`null`) or empty
  (`{}`) schema allows any settings; otherwise the schema must be an object
  (and `type`, when present, must be `"object"`). Validation failures are
  provider errors with the instance path prefixed by `settings`, for example
  `settings/baseUrl: ...`. The provider remains the authority on semantics
  beyond what the schema declares.

## The manifest

`provider.json` sits next to the executable. `nod provider list` reads it
without running the provider; `nod provider test` compares it with the
handshake.

```json
{
  "name": "cloudflare",
  "version": "0.1.0",
  "protocol": 2,
  "kinds": [
    {
      "id": "dns.record",
      "description": "A DNS record in the zone",
      "attributes_schema": {"type": "object", "properties": {"type": {"type": "string"}}}
    },
    {
      "id": "zone.settings",
      "description": "Zone edge settings singleton",
      "attributes_schema": {"type": "object"}
    }
  ],
  "operations": ["adopt"],
  "ownership": "marker",
  "description": "Cloudflare DNS records and edge settings",
  "sandbox": {
    "desired": [
      {
        "kind": "dns.record",
        "id": "TXT:_nod-conformance",
        "attributes": {"type": "TXT", "name": "_nod-conformance", "content": "ok"}
      }
    ]
  }
}
```

`nod provider test` enforces strict manifest/handshake equality: name,
protocol, kinds (id, description and canonical `attributes_schema`),
operations, required permissions and ownership mode must match exactly. There
is no capability-equality exception; every shipped `provider.json` matches its
handshake, including Authentik's eight kinds and full permission set. Runtime
kind enforcement uses the handshake. `nod provider list` must work without a
token or a network.

A manifest may also ship node-extension data that the core loads:

- `secret_backends`: a list of `SecretBackendDescriptor` objects (detection
  paths/globs, secret globs, check/rekey argv templates with `{file}`, env
  names, settings), merged into the open secrets backend registry.
- `capability_descriptors`: a list of `CapabilityDescriptor` objects declaring
  node capabilities the provider plugin supplies (id must not shadow a
  built-in or duplicate another descriptor). Configured provider runners may
  also carry `capability_descriptors` in node config.

## Resources

```json
{
  "kind": "dns.record",
  "id": "A:www.example.com",
  "attributes": {"type": "A", "name": "www.example.com", "content": "192.0.2.1", "ttl": 1, "proxied": false},
  "owned": true
}
```

- `id` is stable within the provider instance. For DNS records, `TYPE:name`.
- `attributes` is provider-specific. Only the keys a declaration controls are
  compared; bookkeeping fields (record ids, markers) are not desired state.
  When the handshake declares `kinds`, the core validates each desired
  resource's `attributes` against its kind's `attributes_schema` before
  observe/plan, with path errors such as
  `desired.resources[0] (dns.record/A:www).attributes/ttl`. Derived resources
  are validated again after `{member}` expansion. Duplicate `(kind, id)` keys
  within `resources`/`absent`, a key in both lists, and a kind absent from a
  non-empty handshake kind list are configuration errors.
- `owned` is the provider's answer to "did this fleet create this?". When in
  doubt, `false`: foreign is the safe default.

### What must not exist

A declaration may also say what must be gone:

```json
{
  "resources": [
    {"kind": "dns.record", "id": "A:www.example.com", "attributes": {}}
  ],
  "absent": [
    {"kind": "dns.record", "id": "A:old.example.com"}
  ]
}
```

The provider never sees `absent`. It plans from `resources` alone and proposes
a delete for an owned resource outside that list; the core reclassifies that
delete as **declared** and does not count it against `max_deletions`. A delete
the declaration did not name stays **implicit** and is what the cap guards
against. `protect` wins over both, and an `absent` entry naming a resource the
fleet does not own is a configuration error rather than a silent no-op.

## Ownership

| Mode | Meaning | Adoption |
|---|---|---|
| `marker` | every managed resource carries a marker: a comment, a label, a tag | possible |
| `namespace` | the whole namespace belongs to the fleet; an explicit opt-in | not needed |
| `none` | read-only; the provider may not propose a change | impossible |

With `marker`, a resource without the marker is foreign. `plan` may propose an
`update` with `owned=false` for a foreign resource so the core reports the
conflict. The core refuses every change with `owned=false` (create, update and
delete alike) and `nod provider test` rejects a destructive change on an
unowned resource. A provider must report ownership honestly; it must never
claim `owned=true` for a foreign resource. (The generic HTTP provider marks
observed resources from its configured `ownedField` and emits deletes with the
observed `owned` flag; an unconfigured `ownedField` therefore yields
`owned=false` and the core refuses those changes.)

Adoption is an optional operation. It stamps the marker on resources the core
deemed eligible (declared and matching); it changes nothing else. The provider
does not interpret comments, labels or names from other tools.

## Operations

### `observe`

Returns the **complete** world or an error. Pagination is the provider's
business; a provider that cannot enumerate everything reports an error rather
than a truncated list. A partial world read as complete is how a reconciler
plans deletions for resources it never saw.

### `plan`

Pure: no writes, no side effects. Compare `desired` with `observed` and emit:

```json
{"kind": "create", "owned": true, "destructive": false, "resource": {...}}
{"kind": "update", "owned": true, "destructive": false, "resource": {...}}
{"kind": "delete", "owned": true, "destructive": true, "resource": {...}}
```

`owned` and `destructive` are mandatory. A `delete` is always destructive.
Ownership must be reported honestly: the core refuses every change with
`owned=false`, and a destructive change on an unowned resource is rejected by
`nod provider test`.

Before calling `apply`, the core annotates every approved `update`/`delete`
change with `expected`, the `ObservedResource` it saw during observe (`create`
has `expected: null`). Providers must check the current state before mutating
an update/delete and return a per-change failure with `error.kind: "conflict"`
if the resource vanished or changed. Refetch immediately before the write where
the API allows it; where only an apply-start snapshot or non-atomic write is
available, document that limitation honestly.

### `apply`

Receives only the changes the core approved. Answer per change:

```json
{"applied": [
  {"kind": "dns.record", "id": "A:www.example.com", "ok": true},
  {"kind": "dns.record", "id": "TXT:old.example.com", "ok": false,
   "error": {"kind": "auth", "message": "token expired"}},
  {"kind": "dns.record", "id": "A:changed.example.com", "ok": false,
   "error": {"kind": "conflict", "message": "resource changed since observation"}}
], "conditions": []}
```

- Every entry carries `kind` and `id`; the core matches results by
  `(kind, id)`, never by id alone.
- `ok` is a statement, not a hope. A change that did not happen is `ok:false`.
- A missing result for an approved change is treated as a failure.
- Partial success is allowed; the core records the undo only for `ok` changes.
- A stale-resource refusal uses `error.kind: "conflict"` and counts as a failed
  change, not a condition.

### `adopt`

Optional. Stamps the provider's own marker on the resources the core lists.
Writes only the marker — not content, TTL, proxy state or tags. Per-resource
results use the same `{kind, id, ok, message?, error?}` shape.

## Errors

An operation may fail, and a failure is its own answer:

```json
{"error": {"kind": "rate-limited", "message": "slow down", "retry_after_secs": 30}}
```

| Kind | Meaning | Core reaction |
|---|---|---|
| `auth` | credentials rejected | operator action, no retry storm |
| `rate-limited` | slow down; optional `retry_after_secs` | backoff |
| `config` | settings are wrong | fail the run |
| `transient` | 5xx, transport, timeout | retry with backoff |
| `conflict` | per-change current state differs from `expected` | fail that change, do not write |
| `protocol` | the provider or the core broke the contract | fail loudly |

Never answer an error with an empty result: `resources: []` reads as an empty
world, and an unobserved world is not a healthy one.

A provider may also return `conditions` alongside resources, changes or
applied entries. A condition is `{ "kind": "...", "message": "..." }`; it has
no `retry_after_secs` field. The retry hint belongs on `ProviderError` (the
`error` object of a failed change or a top-level error), where the core maps
it to its rate-limit retry hint.

## Settings and secrets

The core validates `config` against the handshake `settings_schema` (JSON
Schema 2020-12) before observe/plan/apply; a missing/null/empty schema allows
any settings. Failures are reported as provider errors with a path such as
`settings/baseUrl`. A provider should still return a `config` error for a
missing or invalid key if the schema does not express it.

Secrets travel by **name**, never by value in argv or logs:

```json
{"zone": "example.com", "token_env": "CLOUDFLARE_API_TOKEN"}
```

The core builds the child environment only from the integration's allowlisted
`env` names. Values come from the integration's `env_files` (KEY=VALUE files
with comments/quotes) first, then from the core's inherited environment; every
other variable is cleared. A declared name missing from both is a config error
naming the variable before the provider starts. The daemon's own systemd
environment need not carry the secret. A provider never writes a token to
stdout, stderr, a plan or a resource.

## Generic HTTP provider

`providers/http/` is a manifest-driven REST CRUD provider written in Python 3
(standard library only, no nod imports). The flake package `nod-provider-http`
installs the executable and its `provider.json` (name `http`, version `0.1.0`,
protocol `2`, kinds `[]`, ownership `marker`, sandbox fixture
`http.item` `conformance`). Kinds `[]` is an open provider: any resource kind
is accepted. Update/delete apply changes refetch the list endpoint and report a
per-change `conflict` (instead of writing) when the item vanished or its
attributes differ from `expected`.

Settings require `baseUrl` and `resources`, with optional `tokenEnv` (bearer
token read from that environment variable) and `headers` (literal string
headers). Each `resources.<kind>` entry configures:

| Field | Meaning |
|---|---|
| `list`, `create`, `update`, `delete` | Each `{ "method", "path" }`; required |
| `idField` | Field carrying the resource id (default `id`) |
| `listField` | Optional dot path to the list array in the list response |
| `ownedField` | Optional dot path to the ownership marker |
| `ownedValue` | Marker value meaning owned (default `nod`) |
| `includeIdInBody` | Include the id field in create/update JSON (default `true`) |

`{id}` in a path is replaced with the URL-encoded resource id. A list response
is an array, or an object containing an array at `listField`. Observed
attributes are the item object without `idField` and without `ownedField` when
configured. Create/update bodies are the attributes, plus the id field when
`includeIdInBody` is true and the marker field when `ownedField` is configured.
An observed item is owned when its `ownedField` value equals `ownedValue`; when
`ownedField` is not configured every observed resource is `owned: false`.

`plan` emits creates (`owned: true`, not destructive), updates (observed
`owned`, not destructive) and deletes for observed resources outside the
desired list (`owned` as observed, `destructive: true`). A desired kind absent
from `settings.resources` is a `config` error. The core refuses every
`owned=false` change and `nod provider test` rejects destructive unowned
changes; `apply` also refuses an unowned change per entry with a `config`
error.

HTTP failures map as follows:

| HTTP result | Error kind | Notes |
|---|---|---|
| 401, 403 | `auth` | `apply` also records an `auth` condition |
| 429 | `rate-limited` | integer `Retry-After` becomes `retry_after_secs`; `apply` records a `rate-limited` condition |
| 5xx, transport error, invalid JSON response | `transient` | retryable failure |
| Other non-2xx status | `config` | configuration error |
| Malformed response shape | `protocol` | protocol error |

Top-level errors use `{"error": {"kind", "message", "retry_after_secs"?}}`;
`apply` reports per-change `{id, ok, message, error?}` entries and deduplicated
conditions by kind and message. The core computes rollback inverses from the
approved changes and the post-apply observation; the provider protocol has no
inverse field. The HTTP provider is covered by contract tests that run a local
Python stdlib HTTP server and copy the script with a `/bin/sh` wrapper because
`/usr/bin/env` is absent in the Nix build sandbox. See ADR-055 and
[provider-settings-http.spec.md](spec/provider-settings-http.spec.md).

## Limits

- One operation is bounded by the declared `timeout_secs` (default 60); the
  handshake has its own 5-second bound.
- One response frame may not exceed 16 MiB. A larger frame is rejected.
- The core clears the environment except an explicit allowlist; do not depend
  on ambient variables.

## Singletons

A kind may be a singleton, such as a zone's edge settings:

```json
{"kind": "zone.settings", "id": "zone.settings", "attributes": {
  "ssl": "strict", "always_use_https": "on", "min_tls_version": "1.3"
}, "owned": true}
```

Rules: one id, always observed, owned by construction (the declaration is the
only writer), only `update` is ever proposed, and absence from the declaration
means "do not change", never "reset to defaults". See ADR-033.

## Conformance

```
nod provider schema /path/to/provider
nod provider test /path/to/provider [--settings settings.json] [--env NAME]
nod provider test /path/to/provider --write
nod integration check [NAME]
```

The suite proves: the handshake, strict manifest agreement (name, protocol,
kinds including canonical attribute schemas, operations, required permissions
and ownership), JSON Schema validation of settings, a valid observe, a plan
that obeys ownership, a declared `adopt` that answers an empty request with
`kind` in every entry, that no declared secret env value appears in any
response, and — with `--write` — create, idempotency and cleanup in a
**sandbox**. After apply the fixture must be visible in the next observe: a
provider that reports `ok` without writing anything fails there, not only at
the next plan. `nod integration check` validates declarations, handshake,
settings, desired schemas and env presence offline without observing.

`--write` requires a `sandbox` fixture in the manifest: a namespace the test is
allowed to destroy. Cleanup deletes exactly the fixture ids, never the whole
namespace. Do not point it at a production zone; a provider that cannot offer a
disposable namespace should omit `sandbox` and leave `--write` unavailable.

The suite does not prove the API integration. That needs the provider's own
fake API or a real sandbox account; the error taxonomy (401/403 → `auth`,
429 → `rate-limited`, 5xx → `transient`) is part of that provider-owned proof.

## Packaging

A provider is a separate package, not a module of the core. The core must not
gain an HTTP client because one provider needs one.

- Nix users get a store path from the module; non-Nix users pass an absolute
  path. There is no PATH discovery and no auto-install.
- `provider.json` lives next to the binary.
- Pin the provider's dependencies; a provider that fetches its own code at
  runtime is a supply-chain hazard.

## Checklist

- [ ] Handshake matches `provider.json` strictly; both declare protocol 2 and the same `kinds` (id, description, canonical schema), operations, required permissions and ownership.
- [ ] Kind `attributes_schema` describes desired `attributes`; apply results and adopted entries carry `kind`.
- [ ] Update/delete checks current state against `change.expected` and returns `conflict` when stale.
- [ ] `settings_schema` describes `config`; invalid settings fail with a path.
- [ ] `observe` returns the complete world or an error.
- [ ] `plan` is pure and reports `owned` honestly; the core refuses unowned changes.
- [ ] Every change carries `owned` and `destructive`.
- [ ] `apply` reports `ok:false` for a change that did not happen.
- [ ] The same declaration produces an empty plan after apply (idempotent).
- [ ] 401/403 is `auth`, 429 is `rate-limited`, 5xx is `transient`.
- [ ] `adopt` writes only the marker.
- [ ] A singleton is update-only and absent means unchanged.
- [ ] The sandbox fixture is visible after apply.
- [ ] No secret in stdout, stderr, a plan or a resource; the suite scans
  responses for every declared `--env` value.
- [ ] `provider test --write` passes in a disposable sandbox.

## Reference implementations

- `providers/example` — a minimal Python provider with a JSON file as its world.
- `providers/http` — a manifest-driven generic REST CRUD provider packaged as
  `nod-provider-http`.
- `providers/cloudflare` — a real API adapter: marker ownership, `adopt`, and a
  `zone.settings` singleton.
- `providers/authentik` — an Authentik directory adapter with marker ownership,
  `adopt`, groups/users/applications/providers/outposts and scope mappings;
  its manifest matches its eight handshake kinds and full permission set.
