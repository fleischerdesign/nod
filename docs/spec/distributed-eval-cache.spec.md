# nod — Deterministic Shared Evaluation Cache Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-011](../adr/011-parallel-flake-discovery-and-timeout-resilience.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-024](../adr/024-single-batch-flake-evaluation.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-064](../adr/064-node-protocol-and-ed25519-identity.md),
> [ADR-065](../adr/065-iroh-transport-relays-and-tls-fallback.md),
> [ADR-071](../adr/071-evaluate-once-realize-once.md),
> [ADR-072](../adr/072-cache-engine-chunks-index-and-nix-http.md),
> [ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [single-batch flake evaluation](single-batch-flake-evaluation.spec.md),
> [parallel flake discovery](parallel-flake-discovery.spec.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [build adapter contract](build-system-adapter-contract.spec.md),
> [Nix evolution adoption](nix-evolution-adoption.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [cache engine/HTTP](cache-engine-and-http.spec.md),
> [cache peer serving/tiers](cache-peer-serving-and-tiers.spec.md),
> [flake input mirror and registry](flake-input-mirror-and-registry.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

`nod` evaluates flakes in batches and in parallel to discover fleet hosts,
metadata and closures (ADR-011/024, ADR-071). On large fleets, repeated
evaluation of the same pinned source is still expensive: every controller,
builder or client re-runs Nix evaluation for identical inputs, and CI/agent
workflows pay the evaluator warm-up and import-from-derivation checks again.
There is no shared, deterministic cache of **evaluation results**.

Existing caches do not fill that gap:

- the cache engine (ADR-072–074) serves Nix store paths and NAR chunks, not
  evaluation metadata (`FlakeMeta`, derivation graph descriptors, evaluation
  diagnostics);
- Nix's own evaluation cache is a local, implementation-specific optimisation
  whose format and invalidation rules are not a portable contract across Lix
  and CppNix;
- `store-path-v1` (ADR-084) transports and verifies store paths, but an
  evaluation result is data and does not by itself materialize a closure.

The proposed direction is a **deterministic shared evaluation cache**:
content-addressed evaluation entries keyed by the pinned flake source snapshot,
locked inputs, target system, evaluator flavour/version/feature profile and
evaluation settings, signed and verified as data, distributed over the node
protocol and optionally served by cache nodes, with bounded storage/eviction,
policy/audit and explicit correctness/latency limits. It extends the existing
single-batch/parallel evaluation and flake discovery paths; it does not add a
second evaluator, a Nix binary-cache format or a store import path.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Single-batch and parallel flake evaluation** (ADR-011/024,
  [single-batch-flake-evaluation.spec.md](single-batch-flake-evaluation.spec.md),
  [parallel-flake-discovery.spec.md](parallel-flake-discovery.spec.md)) remain
  the evaluator invocation and deterministic host ordering. The cache sits
  behind the existing evaluator port as an optional lookup/store step around
  the same batch/per-host evaluation calls; it does not change discovery
  semantics, strict/degraded modes or target selection.
- **Evaluate once, realize once** (ADR-071) and **flake/lockfile management**
  (ADR-014, [flake-and-lockfile-management.spec.md](flake-and-lockfile-management.spec.md))
  remain source pinning, lockfile parsing, evaluation and realization. The
  cache key binds to those existing source-snapshot/lock digests; it never
  evaluates or updates lockfiles.
- **Build adapter contract and Nix planner** (ADR-080,
  [build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md))
  already classify IFD, impure and content-addressed shapes and reject
  unsupported cases typed. Cache eligibility must call the same classification
  rules and cannot bypass the IFD-disabled/`eval-cache` check; no second purity
  heuristic is added in the cache.
- **Nix evolution adoption**
  ([nix-evolution-adoption.spec.md](nix-evolution-adoption.spec.md)) proposes
  the runtime Nix flavour/feature profile. The cache key includes that
  validated profile (flavour, grammar/evaluator version, feature flags), not a
  version-string guess, so evaluators with different capabilities do not share
  entries.
- **Cache engine and tiers** (ADR-072–074) remain the Nix binary cache, chunk
  store, peer tiers and trust keys. Evaluation entries are separate
  content-addressed data; optional cache-node serving reuses bounded
  storage/index/peer/eviction concepts and accounting, not the Nix HTTP
  binary-cache contract.
- **Store-path distribution** (ADR-084,
  [store-path-distribution.spec.md](store-path-distribution.spec.md)) remains
  the only verified path for materializing store paths, source/`.drv` paths
  and closures referenced by an evaluation. An evaluation entry is data and
  never imports executable code into the Nix store.
- **Node protocol/Iroh/identity** (ADR-064/065) carries an optional negotiated
  feature for evaluation-entry lookup/fetch/push with signed identities,
  tenant/trust-domain binding, canonical JSON and bounded messages; no SSH, no
  new inbound listener and no public discovery.
- **Provenance, audit and policy** (existing governance/approvals/audit and
  [supply-chain-provenance.spec.md](supply-chain-provenance.spec.md)) govern
  who may store, serve and trust cache entries; cache entries are evidence
  inputs, not provenance statements.
- **Flake-input mirror and offline operations** (proposed) provide pinned
  source bundles and offline bundle distribution; the cache consumes source
  snapshot digests and can be populated/exported offline, but does not replace
  the mirror.

Existing limits preserved: no Nix remote-store wire protocol in core, no public
discovery/DHT, no multi-writer store coordination/consensus, no vendor-specific
evaluator, no cross-flavour compatibility claim without live tests, strict
schemas with typed refusal, and no secrets in entries/logs/audit.

## Goals and non-goals

### Goals

1. Define a **canonical, deterministic evaluation cache key** covering the
   flake source snapshot digest, locked-input graph/inputs, flake attribute or
   query, target system, evaluator flavour/version/feature profile, and every
   evaluation setting/feature flag that can affect results.
2. Store evaluation results as **immutable content-addressed data** entries
   (normalized fleet metadata, evaluated host descriptors, derivation/eval
   graph descriptors and diagnostics) with canonical encoding and signatures;
   no executable code is implicitly imported into the Nix store.
3. Provide **signed, verified lookup/store/serve** semantics: consumers verify
   content digest, signature, key binding, trust policy, revocation and
   freshness before using an entry, and recompute the key locally.
4. Enforce **purity/IFD/impure-eval rules identical to the build planner**:
   only pure, correctly pinned evaluations are cacheable; IFD, impure requests
   and unsupported/ambiguous shapes fail or bypass the cache exactly as the
   planner requires, never silently reuse stale data.
5. Distribute entries over the **node protocol** (optional negotiated feature)
   and optionally via cache nodes/peers using bounded stores and eviction; a
   local cache works self-hosted with no remote service.
6. Provide **policy, approvals and audit** for cache lookup, population,
   serving and purge, including tenant/trust-domain scoping and opt-in
   observe/enforce modes, with typed failures and no denial downgrade.
7. Be honest about **correctness and latency limits**: cache hits depend on
   exact key equality; no cross-version reuse is assumed; unavailable or
   unverifiable entries fall back to local evaluation or fail typed per policy;
   no performance baseline is claimed until measured.

### Non-goals and limits

- Not a general Nix evaluation-cache file format, Nix daemon wire protocol or
  replacement for Nix's `eval-cache`; no claim of reading/writing Nix's private
  cache format or of compatibility between Lix and CppNix results without
  matching keys and live tests.
- Not a build cache or binary cache; existing cache engine/store-path
  distribution remain authoritative for store paths, derivations and chunks.
- Does not cache impure evaluation, IFD builds, environment-dependent results
  or anything the build planner classifies as not distributable; no mechanism
  lets a cache hit bypass purity/IFD classification.
- No executable code, `.drv` or NAR blob is imported from an evaluation entry
  into `/nix/store`; referenced store paths must still be materialized and
  verified via normal `store-path-v1`/Nix mechanisms.
- No cross-organisation sharing by default, no public registry/DHT, no
  consensus or multi-writer mutable cache index, no vendor SaaS cache.
- No guarantee that an evaluator is bug-free, deterministic in every edge case
  or free of ambient state; cache keys are a contract on declared inputs, and
  unmodelled inputs (for example impurity not detectable statically, as the
  build contract records) are an explicit limit.
- No latency SLO promised in planning; bounded timeouts/limits only until
  benchmarks exist in the verification matrix.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G12 (verification before effect) and G13 (compatibility honesty) are
central.

### Domain model and ports

Pure domain types (working names; final names in the ADR):

- **`EvaluationKey`** — canonical versioned struct:
  - `key_version`, canonicalization version;
  - `source_snapshot_digest`: content digest of the pinned flake source tree
    (existing source snapshot/source pin digest; not a mutable branch/ref);
  - `lock_digest` / locked-input graph: canonical digest of the lockfile
    inputs and their locked revisions/hashes (including transitive inputs and
    path input digests);
  - `query`: validated attribute set/selector (for example
    `nixosConfigurations` or a specific host/attribute) and output selection;
  - `system`/`platform`: target system string(s);
  - `evaluator_profile`: validated open profile from the Nix evolution
    adapter (flavour id, version, grammar/feature flags, adapter probe
    version);
  - `eval_settings`: sorted bounded map of declared evaluator settings/feature
    flags that affect evaluation (for example `allow-import-from-derivation`,
    `allow-unsafe-native-code-during-evaluation`, pure-eval mode, relevant
    experimental features); deterministic encoding, no ambient environment
    or `NIX_PATH` unless explicitly pinned in the key;
  - `result_schema_version` and optional adapter/planner descriptor id/version
    when the serialized shape depends on an adapter.
- **`EvaluationEntry`** — immutable content-addressed record with
  `entry_version`, `evaluation_key_digest`, canonical `key` (or digest plus
  lookup binding), result payload descriptor (open validated `result_kind`,
  bounded canonical data), diagnostics/classification (pure, unsupported
  shapes, warnings), producer descriptor (node id/optional signer key id,
  adapter/profile version), creation metadata, `content_digest` (BLAKE3 of
  canonical bytes excluding signature), signature(s). Entries never contain
  credentials, environment values, secret-like keys or arbitrary executable
  blobs.
- **`EvaluationCachePolicy`** — enablement/mode (`off|local|shared|require` per
  operation), trusted cache nodes/signers and allowed evaluator profiles,
  tenant/trust-domain/material-class scope, max age/freshness policy,
  allowed result kinds, eviction/TTL/size budgets, whether misses fall back to
  local evaluation, and serve/store permissions. Default is local cache
  off/observe for shared features.
- **`EvaluationCacheDecision`** — `hit`/`miss`/`bypass`/`denied`/`incompatible`
  with typed reason codes and bounded references; a decision never changes a
  result to something the evaluator would not produce.
- **`EvaluationCacheUsage`** — bounded telemetry record for hits/misses/
  stores/evictions/bytes/latency by cache source (no keys as high-cardinality
  labels; digests can appear in audit/detail, not metrics labels).
- Open descriptors for result kinds/encoders, evaluator profile adapters,
  cache signer/trust descriptors and optional storage/serving adapters.

Ports (implemented by adapters; domain pure):

- `EvaluationCachePort` — `lookup(key)` (returns verified candidate ref or
  typed miss/incompatible), `store(key, entry)`, `get_entry(digest)`,
  `status()`, `purge/evict` per policy; adapters: in-memory test adapter, local
  filesystem content-addressed store, shared/peer serving adapter.
- `EvaluationCacheTransportPort` — fetch/push entry references/messages over
  the node protocol feature; existing store/cache adapters may implement it.
- `EvaluatorProfilePort` — resolve/validate local evaluator flavour/feature
  profile (reusing the Nix evolution probe) and whether a profile is
  cache-compatible.
- `EvaluationPurityPort` — ask the existing build planner/evaluator
  classification whether the result is pure/cacheable and whether IFD/impure
  rules permit caching; domain orchestrates, never reimplements Nix semantics.
- Existing `PolicyPort`, `ApprovalPort`, `AuditPort`, `ClockPort`,
  `StateLayoutPort` and identity/trust ports for authorization, freshness and
  persistence.

Adapters: local filesystem entry store under shared/private state per existing
layout; node-protocol server/client feature; optional cache-node serving as a
validated descriptor/adapter over existing cache node storage/accounting
(without claiming Nix binary-cache format); evaluator adapter hook in the Nix
CLI adapter; fake/in-memory adapters for unit/property tests.

### Open descriptors and protocol contracts

- **No evaluator or format hardcoding.** Evaluator profiles and result kinds
  are open validated descriptors resolved by adapters. Unknown profile ids/
  result kinds fail typed (`eval_cache.unsupported`) rather than being
  guessed; future evaluators can provide a profile adapter without domain
  changes. Core knows only canonical key/entry envelopes and policy.
- **Result payloads are versioned canonical data.** All result kinds have an
  explicit schema/version and canonical encoding rules; unknown fields are
  rejected; collections/text/bytes are bounded. Payload decoders are pure
  adapters in infrastructure; domain validates structural descriptors and
  classifies sensitivity (public/internal/private) per policy so private
  metadata is not served cross-domain.
- **Node protocol extension**: optional feature (working name
  `eval-cache-v1`) negotiated alongside existing features; messages carry
  bounded entry references/requests and canonical signed entries. Mixed peers
  omit the feature and shared-cache operations are refused/fall back per
  policy with typed errors; no implicit downgrade. Messages use canonical
  JSON, tenant/trust-domain binding, nonce/expiry where state changes, and
  existing handshake identity. Entry bytes travel as bounded messages or
  existing generic artifact transfer for larger data; no new listener or data
  plane protocol is introduced.
- **Source/key binding**: keys reference content digests of source snapshots
  and locked inputs, never mutable branch names alone. Optional descriptors
  may record display names/revisions as metadata, but lookup equality uses
  digests. A mutable ref or unresolved input makes the evaluation ineligible
  for shared caching.
- **Signatures**: entries are signed by the producing node identity or a
  configured cache signer descriptor (separable key allowed via descriptor);
  signature covers canonical entry bytes excluding signatures; verification
  binds signer to trusted cache policy and node/domain identity. Cache entries
  are not transparency-log statements; provenance remains separate.

### State, consistency and idempotency

- **Content-addressed immutable storage**: entries are keyed by content digest
  (and indexed by `evaluation_key_digest` with bounded index entries), written
  temp+fsync+rename, verified on read, and reject conflicting bytes for the
  same digest/key typed. Indexes are rebuildable from objects; corruption is
  quarantined/evicted, never served.
- **Idempotency**: storing the same canonical entry is a no-op/replay; a
  different entry for the same key digest fails typed (`eval_cache.conflict`)
  unless it is explicitly an incompatible/unknown-profile entry (which must
  not share the key). Producers include adapter/profile/version in the key so
  divergent results cannot claim the same key by accident.
- **Bounded stores and eviction**: configurable per-entry byte cap, total
  store bytes/entry count, TTL/max-age, per-peer fetch caps and rate limits.
  Eviction is LRU/TTL based, non-destructive, and never affects Nix store
  paths/GC pins; eviction is safe because entries are rebuildable. Disk/memory
  preflight before store/fetch; failed/incomplete writes never become visible.
- **Freshness and fallback**: entries carry creation metadata and optional
  expiry; consumers apply policy freshness and trust/revocation checks. A miss
  or unavailable cache falls back to local evaluation when policy allows
  (normal correct path); if policy is `require` and no valid entry exists,
  fail typed (`eval_cache.unavailable`/`required_miss`). An invalid/untrusted
  entry is never used and is quarantined/ignored typed, not silently accepted.
- **No mutable cross-node state**: each node owns its local cache; shared
  serving is read-only fetch/push of immutable entries. No CRDT, consensus,
  cross-node index, global eviction authority or multi-writer coordination is
  claimed. Concurrent fetch/store uses existing locks and atomic rename.
- **Offline/export**: entries are content-addressed and small enough for
  offline bundle export/import per policy; imported entries still verify
  signatures/trust/freshness and key match. Offline import cannot upgrade
  trust or bypass policy.

### Trust, security, policy, approvals and audit

- **Threat model**: poisoned/forged cache entry; compromised or malicious cache
  node; replay of an old entry for a changed source/input; evaluator
  fingerprint spoofing; wrong key due to unmodelled setting/ambient state;
  cache-entry payload containing executable blobs or secret-like data; path/
  source privacy leakage through metadata; serving cross-tenant entries;
  resource exhaustion (large entries/high miss rates); tampered index.
  Mitigations: canonical content addressing, signature/knowledge of trusted
  signers, local key recomputation, exact evaluator profile and settings in
  the key, purity/IFD classification reuse, data-only bounded schemas with
  secret-like key rejection, tenant/trust scoping, size/rate limits and audit.
- **Verification before use**: consumer validates envelope/schema/digest,
  signature and trusted signer, revocation/trust state, tenant/trust-domain
  binding, freshness, evaluator profile compatibility and local key equality
  before deserializing into domain results. Any mismatch is a typed refusal or
  cache bypass to fresh local evaluation—never a downgrade of purity/IFD
  checks or an implicit store import.
- **No executable import**: results contain data descriptors referencing
  derivations/store paths, but using them never writes executable content into
  the store. Any path needed by a build/activation is materialized through
  `store-path-v1` (or stock Nix with configured trust), verified per existing
  rules. The cache does not add a signature trust class to Nix store paths or
  cache trust keys.
- **Policy and sharing**: lookup/store/serve/purge are separately policy
  controlled; default off for remote serve/store and local-use local cache.
  Cross-tenant/domain serving requires explicit policy/grant (see trust
  domains direction), with classification labels on entries; public visibility
  is opt-in only. Evaluator/result kinds can be restricted to allowed
  profiles/adapters. Policy is evaluated before network fetch and before
  serving.
- **Audit**: store/serve/purge/deny/policy overrides and eligible admin
  operations emit signed audit entries through existing audit with actor chain/
  correlation and bounded digests/ids; hits/misses are metrics/events, not
  audit spam (sampleable/bounded). No keys/source URLs/secrets in audit;
  private source display names omitted by default.
- **Approvals**: population/serving of restricted/private entries or policy
  overrides use existing single-use approvals where policy requires, bound to
  capability/scope and audited; no implicit break-glass. Purge/eviction TTL
  from policy needs no approval; administrative purge is policy/approval
  gated.
- **Secrets**: evaluation settings/results must not include secret values or
  credentials; fields reject secret-like keys and bound strings. If an
  evaluation requires a secret/impure input it is not cacheable (fail typed/
  bypass) and secrets stay with attested secret paths. Logs/errors/metrics
  carry ids/digests only.

### CLI, catalog, MCP and schemas

- Catalog operations (working names) stay minimal and reuse existing patterns:
  read-only `eval_cache_status`, `eval_cache_inspect` (`show`/explain lookup);
  optional `eval_cache_populate`/`eval_cache_serve` capability-gated and
  policy/approval/audit classified in `application/catalog.rs` (single source);
  `purge`/admin operations explicitly destructive/approval-gated where policy
  requires. CLI commands can work local-only without a daemon for local cache
  inspect/verify; shared fetch/serve follows daemon/protocol conventions.
- Machine outputs use the standard envelope/exit-code contract; `--json`
  schemas are committed snapshots regenerated with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. New catalog entries
  carry read-only/destructive/open-world annotations for MCP; no shell/exec/
  SSH/repl tools and no raw cache-file tools.
- Existing evaluation commands accept opt-in config/policy for cache use;
  no hidden default behaviour change. Miss/hit/fallback decisions appear in
  verbose/JSON evidence as bounded fields where useful, with schema versions
  bumped when public DTOs change and plan hashes updated where an evaluation
  input is bound (for example optional cache policy/evidence references; cache
  hits themselves must not enter deterministic plan hashes because they are
  live state).

### NixOS module and configuration

- A strict, off-by-default `[eval_cache]` node config section and matching
  `nod.node.eval_cache` module options configure enablement, local store path/
  limits/TTL, allowed evaluator profiles/result kinds, trusted signers/peers,
  policy mode (`local|shared|require`), serve permission, freshness and
  retention. It references existing `[store.trust]`, identity, state layout and
  network/transport settings rather than duplicating keys or trust.
- Unknown fields, relative/escaping durable paths, unbounded values, invalid
  descriptors and contradictory settings (for example shared serving without
  identity/trust or requiring cache with no allowed source) fail config/module
  evaluation typed. NixOS options stay generic; no vendor evaluator options.
- Rollout compatibility: local cache can be enabled without protocol change;
  shared serving requires peers advertising the negotiated feature and
  matching policy/schema. Old nodes/state fail typed, with no silent fallback
  or migration shim.

### Observability and errors

- Stable typed `eval_cache.*` errors (for example
  `eval_cache.unavailable`, `eval_cache.miss_required`, `eval_cache.invalid`,
  `eval_cache.signature_invalid`, `eval_cache.trust_denied`,
  `eval_cache.policy_denied`, `eval_cache.unsupported`,
  `eval_cache.impure_not_cacheable`, `eval_cache.conflict`,
  `eval_cache.limit`, `eval_cache.version_mismatch`) mapped into existing
  `NodError`/protocol error semantics with bounded, secret-free details.
- Events for lookup hit/miss/bypass/denial, store/evict/purge, verification
  failure and fallback; metrics for hits/misses by source/profile (bounded
  labels), entry count/bytes, eviction count, verification failures, lookup/
  fetch latency histograms and refused serving. No source paths/keys as
  high-cardinality metric labels; digests only in bounded audit/detail.
- Long fetches/stores honor existing cancellation/progress/backpressure;
  failures leave no partial entry and never corrupt the local index.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Key, entry model, canonical verification and local cache

- Implement pure domain types: canonical `EvaluationKey`, `EvaluationEntry`,
  policy/decision types, result-kind descriptors and validation, plus an
  in-memory/fake store adapter and evaluator-profile fixtures.
- Proof: unit tests for deterministic key encoding/equality (reordered maps,
  different source/lock/system/profile/settings change keys), entry canonical
  digest/signature, unbounded/secret-like field rejection, unknown descriptor
  refusal, conflict detection; property tests for canonical round-trip and
  signature tamper detection; fuzz harness for entry/result decoding bounds.
- Acceptance: identical inputs produce identical key/entry bytes across runs;
  any tampered field/signature/key fails typed; impure/IFD-classified results
  are rejected as not cacheable before storage; no I/O in domain.

### Slice 2 — Local filesystem cache and evaluator integration

- Implement local content-addressed store with atomic writes, bounded TTL/
  eviction, index rebuild, corruption quarantine, state layout integration and
  evaluator-port hook behind off-by-default config; reuse planner purity/IFD
  classification and Nix evolution profile probe boundaries.
- Proof: infrastructure/application tests for hit/miss/fallback, restart
  persistence, concurrent store/fetch, corrupt/partial entry recovery, disk
  preflight/limit refusal, eviction/TTL, purge and no change with cache off;
  unit tests for IFD/impure bypass (cached entry cannot bypass planner check);
  config/module evaluation tests for strict options; schema snapshot tests if
  CLI DTOs change.
- Acceptance: repeated evaluation of the same pinned pure flake hits locally
  and returns identical results; changing any key component misses; cache off
  preserves existing behaviour; corrupt/unknown entries never alter
  evaluation results.

### Slice 3 — Node-protocol sharing and cache-node serving

- Add optional negotiated node-protocol feature (`eval-cache-v1`) for
  lookup/fetch/push of signed entries with bounds/rate limits/tenant binding;
  implement optional cache-node serving adapter over existing cache node
  storage/accounting and peer/trust integration; implement policy checks for
  serving and freshness and fallback semantics.
- Proof: protocol codec/negotiation tests (mixed peer refusal/fallback),
  in-process transport tests for fetch/push, authorization/tenant mismatch,
  replay/tampered/rejected signatures, rate/bytes limits and cancellation;
  optional Iroh integration fixture; serving policy tests including private
  classification default-deny; failure injection for peer offline/timeout/
  partial transfer.
- Acceptance: trusted peer entry fetch verifies and accelerates evaluation
  only with exact key/profile match; untrusted/mismatched entries are ignored/
  denied typed without result change; mixed peers still evaluate locally where
  policy allows; no new listener/transport.

### Slice 4 — Policy modes, offline bundles, observability and proof

- Enable explicit `require`/observe/shared modes with audit/approvals,
  classification-aware cross-domain scoping, bounded metrics/events/errors;
  add offline export/import via offline-bundle direction; add VM/property
  proof and verification-matrix entries; document limits and operator guide.
- Proof: policy allow/deny/observe tests, approval/audit assertions, offline
  import verify/reject tests, cache-node eviction/quota tests, end-to-end VM
  check (two nodes: pure flake evaluation on node A, cache serve to node B,
  miss/deny/tamper fail paths, no network beyond loopback/local relay),
  failure-injection matrix (revocation mid-flight, stale profile, source
  digest mismatch, full disk); performance baseline recorded only after
  measurement (honest no-SLO note until then).
- Acceptance: all documented limits match tests/verification matrix; default
  remains off; no executable store import via cache; schema snapshots/CLI/MCP
  docs/NixOS module reflect the shipped slice; unsupported cases fail closed
  typed.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Key granularity and what settings are included | Include all declared pure-eval-affecting settings explicitly and the source/lock/system/evaluator profile; exclude ambient environment unless explicitly pinned; unknown/unmodelled inputs make results uncacheable rather than best-effort. |
| Evaluator compatibility across Lix/CppNix versions | Treat the validated evaluator profile as part of the key; no cross-version/flavour reuse without live-tested equivalence descriptors; version probe via Nix evolution adapter, not string guessing. |
| Cache entry trust model | Sign with node identity or configured cache signer; verify signature/content/key/tenant/freshness before use; default trust only configured local node and explicitly trusted peers; revocation always wins. |
| Executable/code boundary | Cache results are canonical data only; never import `.drv`/store paths/NARs/executables; materialization always goes through `store-path-v1`/Nix trust. |
| Impure/IFD behavior | Never cache impure/IFD results; reuse planner classification and fail typed/bypass; cached hits cannot bypass IFD-disabled checks; document undetectable-impurity limit. |
| Store/serving integration | Local content-addressed store plus optional node-protocol fetch/push; cache-node serving reuses accounting/eviction but not the Nix HTTP binary-cache wire format; no new listener. |
| Eviction, TTL and retention | Bounded per-entry/total bytes/TTL, LRU/TTL eviction, rebuildable indexes, non-destructive cleanup; no pinning of store paths via cache entries. |
| Default policy and sharing | Off by default; `local` opt-in for single-node; shared serving opt-in with explicit trust/grants; `require` only explicit policy with fail-closed typed errors; cross-tenant default deny and classification labels. |
| Correctness/latency claims | No latency SLO before benchmarks; measure lookup/store/fetch and record in verification matrix; unavailable cache falls back to local evaluation unless policy requires it. |
| Offline use | Import/export entries as content-addressed data through offline bundles; imported entries still verify signatures/trust/freshness; offline cannot upgrade trust or cache impure results. |
| Metadata privacy | Store digests and result-kind descriptors; omit source URLs/private display names unless policy marks them shareable; reject secret-like keys in entry metadata/diagnostics. |
