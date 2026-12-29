# nod — Signed Flake-Input Mirror and Private Registry Specification (Proposed)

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
> [ADR-066](../adr/066-artifacts-iroh-blobs-and-nix-store.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [single-batch flake evaluation](single-batch-flake-evaluation.spec.md),
> [parallel flake discovery](parallel-flake-discovery.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [artifacts and Nix store](artifacts-and-nix-store.spec.md),
> [node protocol identity/trust](node-protocol-identity-and-trust.spec.md),
> [Iroh transport](iroh-transport-and-network.spec.md),
> [distributed evaluation cache](distributed-eval-cache.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md),
> [trust domains and delegation](trust-domains-and-delegation.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [nix-update automation](nix-update-automation.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

Nix flakes pin inputs through `flake.lock`: each locked node records an input's
type, original reference, locked revision or hash and metadata. `nod` can
inspect inputs, metadata and run updates (ADR-014,
[flake-and-lockfile-management.spec.md](flake-and-lockfile-management.spec.md)).
What it cannot do is **serve and verify those pinned inputs across machines
without depending on the original upstream host**:

- Evaluation and builds on remote builders/nodes need the exact locked input
  source; when the upstream Git forge/tarball server is unreachable, its
  content changes, or a private repository is used, fetching fails or relies
  on ambient network access.
- Air-gapped and intermittently connected sites need lockfile-pinned source
  snapshots carried in a signed, auditable way rather than ad-hoc tarballs.
- There is no **private flake registry** mapping a scoped flake reference to a
  pinned revision/source bundle with policy/allowlist control over which
  inputs a fleet may fetch.
- Source snapshots are inputs to evaluation, SBOM/provenance and update
  automation, but there is no canonical content-addressed snapshot bundle that
  binds bytes to the lockfile revision/hash and publisher identity.

The proposed direction is a **signed flake-input mirror and private flake
registry**: lockfile-pinned input snapshots packaged as content-addressed
signed source bundles, deduplicated and served over existing transports
(node protocol/Iroh and optional read-only HTTP), with offline/air-gap import/
export, policy-gated input allowlists and provenance binding to lockfile
hashes/revisions. Source formats and transports are open descriptors; the core
contains no Git/GitHub-specific logic.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Flake/lockfile management** (ADR-014,
  [flake-and-lockfile-management.spec.md](flake-and-lockfile-management.spec.md))
  remains lockfile parsing, `inputs`/`metadata` inspection and operator-driven
  `nod update`. The mirror treats lockfile entries and digests as input and
  never rewrites lockfiles; registry resolution produces references/pins for
  normal flake/lock usage, not a second lockfile engine.
- **Generic opaque artifacts** (ADR-066,
  [artifacts-and-nix-store.spec.md](artifacts-and-nix-store.spec.md)) provide
  signed content-addressed blob/chunk transfer (`iroh-blobs`, BLAKE3 chunks,
  manifest bounds, trust and metadata rules) for opaque data. Source bundle
  blobs are data and may use that transport; they are not Nix store closures
  and never bypass Nix store verification when evaluated/materialized.
- **Store-path distribution** (ADR-084,
  [store-path-distribution.spec.md](store-path-distribution.spec.md)) remains
  the only verified transfer for store paths/closures, including source paths
  and derivations once materialized by Nix. A bundle may reference store paths,
  but they are verified through `store-path-v1`, not bundle signatures.
- **Evaluation and discovery** (ADR-011/024) remain the evaluator. The mirror
  supplies pinned source bytes for the evaluator's existing source snapshot/
  fetch boundary; it does not evaluate flakes. The evaluation cache consumes
  the same source-snapshot digest, not a mirror-specific hash.
- **Node protocol/Iroh/identity** (ADR-064/065) provide optional feature
  negotiation, signed requests, tenant/trust-domain binding, bounded canonical
  JSON and chunk transfer; no new listener, SSH or discovery mechanism.
- **Generic artifacts/cache transport** already provide content-addressed
  serving and peer serving patterns; optional mirror HTTP is an explicit
  opt-in read-only adapter like the cache HTTP frontend, not a new core
  transport.
- **Policy/approvals/audit and trust** (existing governance, approvals,
  signed audit, trust anchors/revocation) govern who may publish, mirror,
  serve and fetch which inputs; source bundle signatures and allowlists reuse
  existing identity/trust primitives.
- **Offline bundles and trust domains** (proposed) compose this direction for
  sneakernet/air-gap transfer and cross-organisation publishing/quota scoping;
  the mirror does not define its own air-gap transport or federation model.
- **Provenance/update automation** (proposed) bind source revisions/lockfile
  hashes to statements and reviewable update proposals; the mirror is the
  pinned-content source layer, not a provenance log or forge integration.

Existing limits preserved: no public discovery/DHT/mDNS, no SSH, no new
inbound transport listener (only explicit opt-in adapters such as a read-only
HTTP mirror if configured), no Git/GitHub/GitLab SDK or vendor logic in
`domain/`/`application/`, no multi-writer/consensus state, no claim of Nix
remote-store protocol support, and no secrets in bundles/logs/state.

## Goals and non-goals

### Goals

1. Define a canonical **lockfile input descriptor** that binds an input name/
   path, input type and original reference metadata, locked revision/hash and
   transitive lock graph to a content-addressed **source bundle**.
2. Package pinned source snapshots as **signed, content-addressed, deduplicated
   source bundles** whose digest and manifest bind every byte to the locked
   revision/hash; verify offline before use.
3. Serve bundles from a self-hosted **mirror** over the node protocol/Iroh
   (primary) and an optional opt-in read-only HTTP adapter, plus explicit
   sneakernet/offline export/import (composed with offline bundles).
4. Provide a **private flake registry** descriptor mapping scoped flake
   references (namespace/name/alias) to pinned source/bundle digests with
   policy-gated allowlists, revocation and trust/domain scoping—no public
   registry or vendor forge dependency.
5. Enforce **input allowlists and policy** before fetch/serve: allowed input
   types/sources/publishers/hashes, offline-only mode, deny-by-default remote
   fetch, approval-gated exceptions and signed audit.
6. Preserve **source format neutrality**: Git trees, tarballs, path inputs and
   future formats are open validated source-format adapters; core deals in
   content digests, manifests and lock bindings.
7. Define honest **sync, retention, verification and revocation** semantics:
   immutable bundles, bounded storage, GC/TTL, index rebuild, revocation
   precedence, no silent fallback to mutable upstream refs.

### Non-goals and limits

- Not a replacement for Nix flake fetching, Git hosting, lockfile generation
  or `nix flake update`; core does not reimplement Git protocol/cloning or
  forge APIs; those are adapter details.
- Not a public binary cache, Nix cache format or store protocol; source
  bundles are opaque data and store paths still use `store-path-v1`/Nix trust.
- Not a public flake registry or discovery service; registry descriptors are
  explicit configuration/trust, with no DHT/public lookup or mandatory hosted
  service.
- Not a mutable source archive or branch mirror: only lockfile-pinned revisions/
  hashes are accepted; moving branches/tags are resolved by adapters before
  pinning, and mutable/ambiguous inputs are refused for mirroring unless locked.
- No claim that lockfile hashes alone prove upstream authenticity/trust; they
  bind content to a lock, while publisher identity/provenance is policy/
  signature-dependent and upstream honesty is not guaranteed.
- No multi-writer registry coordination/consensus, no billing/tenant SaaS,
  no vendor-specific source logic in core, and no unbounded bundle/source
  sizes or retention.
- Cannot make unavailable upstream content appear; if no one has a bundle for
  the pinned revision, fetch fails typed (`input_mirror.unavailable`).

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`LockedFlakeInput`** — validated view of a lockfile input node:
  `input_path`/name chain, `input_type_id` (open validated type id, for
  example Git/tarball/path as data), original reference metadata (bounded,
  non-secret display/reference string), locked revision and/or content hash
  (validated digest/revision syntax per descriptor), declared `nar_hash` when
  present, last-modified metadata if present, transitive input links and the
  canonical lock-graph digest. No assumptions about GitHub/GitLab or host
  names in domain.
- **`SourceBundleManifest`** — canonical signed manifest: `bundle_version`,
  `bundle_digest` (content-addressed), `source_kind_id`/format descriptor id
  and version, canonical tree/archive root digest and blob/chunk index
  (BLAKE3 hashes/lengths/offsets with bounds), lock binding (`locked_revision`/
  `locked_hash`, `lock_graph_digest`, optional input-path context), optional
  source-metadata descriptor (bounded, no secrets), publisher identity/signer
  key id, signatures, created metadata. Bundles are immutable; manifests are
  validated structurally and byte-bounded.
- **`SourceBundle`** — manifest plus content-addressed blobs/chunks (or a
  reference to already-available content-addressed blobs); deduplication is by
  chunk/blob digest across bundles and inputs.
- **`FlakeRegistryDescriptor`** — open validated descriptor: registry id/
  version, scope/namespace (trust-domain/org/name mapping), entries mapping a
  validated flake reference (`namespace/name` or alias) to pinned lock/
  bundle digests + optional revision, publisher/trust requirements (trusted
  signers/publishers), allowlist/denylist rules, retention/TTL, limits. No
  vendor URL shape in core; source adapters translate.
- **`InputSourceDescriptor` / source-format adapter descriptor** — open
  validated descriptors for input/source kinds (how to canonicalize a source
  tree/archive and verify lock binding), e.g. built-in reftree/archive
  adapters in infrastructure, external future kinds by adapter registration.
- **`InputFetchPolicy`** — mode (`off|mirror-first|mirror-only|offline`),
  allowed registry ids/input types/publishers/hashes, whether direct upstream
  fetch is permitted, trust/revocation state, tenant/trust-domain binding,
  max bundle/entry sizes and timeouts, approval mode for exceptions.
- **`InputMirrorState`** — bounded index/record of cached bundles: bundle
  digest, lock binding, source metadata summary, pin/TTL, signatures/trust
  result, storage refs; rebuildable from objects.

Ports:

- `SourceInputAdapterPort` — resolve/fetch/materialize a pinned input via an
  open descriptor (git/tarball/path fixture adapters; production adapters
  non-core), canonicalize into a source snapshot/bundle, verify lock binding.
  Never used in domain.
- `SourceBundleStorePort` — content-addressed immutable blob/bundle storage
  with dedupe, atomic writes, bounds, GC/TTL and index rebuild; adapters:
  local shared/private state, optional existing cache/artifact storage.
- `SourceBundleTransportPort` — serve/fetch bundle references/blobs over
  node protocol feature and optional explicit HTTP read-only adapter, using
  existing Iroh/artifact chunk semantics; no new listener in core.
- `FlakeRegistryPort` — resolve a configured registry reference to a pinned
  bundle/lock entry and verify signature/trust/revocation/allowlist.
- `InputMirrorPolicyPort` / existing policy/approval/audit ports — evaluate
  allowlists/modes, approval-gated exceptions, audit publish/serve/fetch/
  revoke/deny.
- `OfflineBundlePort` — optional export/import handoff to the offline bundle
  direction (manifest entries are reconciled, not duplicated).

### Open descriptors and protocol contracts

- **Source kinds and transports are open descriptors.** Core validates ids,
  schema versions, bounded metadata and declared verification semantics; it
  never constructs Git URLs, shells out to a specific forge client or branches
  on `github`/`gitlab`. Source adapters are selected by configured descriptor
  and run in infrastructure/non-core packages. Unknown source kinds fail typed
  unless a configured adapter supports them; unsupported lock input types are
  refused rather than silently fetched.
- **Lock binding is strict.** A bundle is valid for an input only if its
  manifest binds the exact locked revision/hash and canonical lock-graph
  context, and the canonical source tree/archive content digest matches what
  the source-format adapter computes for the bundle bytes. Submodules/LFS/
  special files/case-sensitivity are declared by the source-format descriptor;
  unsupported shapes fail typed before being offered as a valid snapshot.
- **Node protocol extension**: optional feature (working name `input-mirror-v1`)
  negotiated alongside existing features. Messages: bounded bundle/manifest
  references, content-address availability/lookup, fetch/push streams, optional
  registry resolution request (or registry data is configured locally).
  Canonical JSON, size/rate bounds, tenant/trust-domain binding, signed
  requests where state changes, replay protection; existing chunk transfer
  carries blobs. Mixed peers omit the feature and fall back to direct source
  fetch/offline import per policy or fail typed in `mirror-only`.
- **Optional HTTP mirror adapter**: opt-in, read-only, explicitly configured
  listener/bind behavior consistent with the existing cache HTTP frontend
  precedent; serves canonical manifests/blobs with bounded paths/methods and
  no write endpoints; core has no HTTP server requirement. It remains a
  separate adapter, not a new core listener/transport.
- **Registry format**: registry documents are canonical validated data with
  versioned schema; entries reference digests and optional display metadata;
  conflicts/duplicate names fail validation. Registry publication/update is
  signed by a trusted publisher/authority and policy-gated; local file/config
  registries work self-hosted with no network. No public registry lookup is
  assumed.

### State, consistency and idempotency

- **Content-addressed immutable bundles/chunks**: write temp+fsync+rename,
  verify digest on read, deduplicate identical chunks/blobs across bundles,
  reject conflicting bytes for the same digest, rebuildable bounded indexes;
  corruption/quarantine is detected on read/scrub and never used.
- **Fetch/publish idempotency**: publishing/importing the same bundle digest is
  a no-op/replay; a different manifest claiming the same digest or lock
  binding fails typed; fetching is retryable with bounded retries/backoff and
  incomplete transfers leave staged temp data only. Re-fetching a bundle with
  identical content does not duplicate storage.
- **Sync/peering**: mirror nodes advertise/push/pull bundle availability by
  digest; sync is pull-on-demand or bounded eager replication per policy,
  never multi-writer mutable state. Cache-node/mirror serving is read-only for
  bundle content. No consensus/CRDT/global index claim; each node owns its
  store and policy.
- **Retention/GC**: explicit TTL/pin and max bytes/entries; pinned bundles
  used by active source/rollout/eval pins can be retained via existing pin/
  GC-root lifecycle, but the mirror never creates Nix GC roots by itself.
  Pruning is non-destructive, atomic per object, and rebuildable from peers/
  upstream if policy permits; eviction never removes store paths.
- **Revocation**: publisher/source-key revocation and input-type/registry
  denylist changes take precedence over cached trust decisions; revoked bundle
  ids/publishers are refused on fetch/use and removed/marked by policy (audit),
  rebuildable indexes are refreshed; offline sites apply revocation bundles
  monotonic by epoch and fail closed when policy requires freshness (see
  offline direction). Revocation cannot recall source bytes already extracted/
  materialized outside nod.
- **Conflict handling**: if a lockfile pin is changed or two registries map the
  same scoped name to different pins, policy/config validation or resolution
  fails typed; no automatic "latest" pick and no silent fallback to a moving
  upstream ref.

### Trust, security, policy, approvals and audit

- **Threat model**: malicious/compromised upstream or mirror serving different
  bytes for a pinned revision; lockfile tampering or ambiguous input
  resolution; bundle manifest signature forgery; replay of an older signed
  bundle against a newer lock; source-format canonicalization differences
  (Git tree vs tarball, symlinks, case, submodules); path traversal/zip bombs/
  oversized bundles; private source/metadata leakage through serving or logs;
  cross-tenant registry/allowlist bypass; compromised publisher key; poisoned
  mirror index; server-side request forgery via source adapters; denial via
  unbounded fetch/storage.
  Mitigations: strict digest/lock binding and canonical source computation,
  signed manifests bound to digests, trust/revocation policy, allowlists,
  bounded schema/decoders (no path traversal/extraction into host paths),
  temp staging + quarantine, tenant/domain scoping, rate/size limits, audit,
  and source adapters running outside domain with no implicit network/privilege.
- **Verification before use**: verify manifest/signatures, content digests,
  lock revision/hash binding, allowed input type/publisher/hash, revocation
  and policy, and canonicalization result before offering material to Nix
  evaluation/build. Mismatch quarantines bundle and fails typed; never falls
  back to weaker verification or unverified mutable refs.
- **Policy/allowlists**: default deny remote mirror fetch/serve unless
  configured; input allowlists can restrict types, sources/domains, publishers,
  registry scopes, hash formats and offline-only mode. `mirror-first` can try
  mirror then upstream if policy permits; `mirror-only`/`offline` refuse
  upstream fetch typed. Exceptions require explicit policy + existing
  approvals where configured; roles/labels are selectors, not grants.
- **Provenance binding**: bundle publisher/signatures and lock/revision binding
  can be referenced by supply-chain provenance and build/evaluation evidence;
  provenance remains the statement/verification layer. Bundles do not claim
  upstream authenticity beyond signatures and lock binding; transparency log
  use is optional via provenance direction, not part of mirror core.
- **Secrets/privacy**: source metadata may include private repository names/
  URLs; classify/redact display metadata; never store credentials/tokens/
  private keys in bundles/manifests/state/logs/audit. Authenticated upstream
  fetch credentials are adapter-private and never copied into bundles or
  reported. Source bundle content itself may be private; serving requires
  trusted publisher/participant policy and domain grants; no public sharing
  default.
- **Audit**: publish/import/serve/fetch/verify failure/revocation/allowlist
  denial/approval override/purge emit signed audit entries via existing audit,
  bounded digests and actor chains, no secrets/source URLs by default; routine
  hit metrics are metrics/events, not audit spam. Policy overrides use
  existing approvals bound to capability/scope/digest.

### CLI, catalog, MCP and schemas

- Working CLI/catalog operations: read-only `inputs mirror status`,
  `inputs mirror inspect`/verify bundle and registry resolution; mutating
  `inputs mirror add/import/export/publish/revoke/sync` and registry
  update operations, policy/approval/audit classified in
  `application/catalog.rs` (single source). CLI local export/import/verify works
  offline without daemon; remote serve/fetch follows daemon/protocol patterns.
- Standard envelope/exit-code contract, `--json` committed schema snapshots
  regenerated via `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
  MCP exposes catalog-derived read-only status/inspection and approval-gated
  lifecycle operations; no shell/exec/SSH/repl or arbitrary URL fetch tools.
- Existing `nod inputs`/`nod update`/flake commands keep semantics; mirror
  integration is opt-in config/policy/flags. Mirror fetch in evaluator uses
  the existing source-fetch adapter boundary; no new evaluator CLI flags
  hidden behind defaults.

### NixOS module and configuration

- Strict off-by-default `[inputs.mirror]` (working name) node config and
  matching `nod.node.inputs.mirror` module options configure enablement, local
  store path/limits/TTL, source-format adapter descriptors (paths/packages),
  optional read-only HTTP adapter settings, trusted publishers/registries,
  allowlists/mode, offline mode and limits. It references existing identity,
  `[store.trust]`, state layout and transport config rather than duplicating
  keys/trust.
- Registry descriptors/config and source adapter descriptors validate
  structurally at load/module evaluation; unknown fields, escaping paths,
  invalid digests/names, duplicate registry entries and contradictory modes
  fail typed. NixOS module options stay generic; no vendor forge options.
- Rollout compatibility: local export/import works without protocol change;
  shared serving requires negotiated feature/schema and trust config; old
  nodes/state fail typed without fallback or migration shims.

### Observability and errors

- Stable typed `input_mirror.*` errors (for example
  `input_mirror.unavailable`, `input_mirror.lock_mismatch`,
  `input_mirror.integrity_failed`, `input_mirror.signature_invalid`,
  `input_mirror.policy_denied`, `input_mirror.untrusted_publisher`,
  `input_mirror.revoked`, `input_mirror.unsupported`,
  `input_mirror.conflict`, `input_mirror.limit`,
  `input_mirror.version_mismatch`) mapped into existing `NodError`/protocol
  contracts with bounded, secret-free details.
- Events for bundle imported/published/served/fetched/verified/quarantined/
  revoked/denied; metrics for bundle/chunk counts and bytes, dedupe ratio,
  fetch latency/failures, evictions, policy denials with bounded labels
  (source kinds/publishers/registries, no high-cardinality URLs/entries).
- Progress/cancellation/backpressure reuse existing transfer semantics; partial
  fetches leave no visible manifest/bundle.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Lock binding, manifests, source-format contract and local verify

- Implement pure domain types/descriptors for locked inputs, source bundle
  manifests, registry descriptors, policy decisions and digest/lock-binding
  validation; in-memory/fake store and source adapter conformance fixtures
  (Git tree/tarball/path data fixtures without vendor SDKs).
- Proof: unit tests for lock graph/bundle digest binding, reordered/locked
  input determinism, source-kind validation, signature/tamper cases,
  path-traversal/oversized/unknown-field rejection, secret-like metadata
  rejection; property tests for canonical encoding and content digest
  invariance; fuzz harness for manifest decoding.
- Acceptance: identical source trees/lock bindings produce identical bundle
  digests across fixture formats; mismatched revision/hash/signature fails
  typed; unknown source kinds/fields fail closed; no Git/vendor logic in
  domain.

### Slice 2 — Local mirror store, export/import and source adapters

- Implement content-addressed store with dedupe/atomic writes/index rebuild/
  TTL, local export/import bundle directory, offline verification and fixture
  source adapters that canonicalize into bundles; optional explicit source
  fetch integration behind off-by-default config.
- Proof: infrastructure/application tests for store idempotency, conflict
  refusal, corrupt/partial recovery, disk preflight/limits, eviction/TTL,
  dedupe across inputs, export/import round-trip, lock mismatch refusal and
  no-secret-in-state/log checks; config/module evaluation tests.
- Acceptance: export/import reproduces verified bundle offline; tampered or
  wrong-lock bundles quarantined typed; existing `nod inputs`/flake behavior
  unchanged when mirror disabled; no Nix store side effects from bundle
  import.

### Slice 3 — Node-protocol mirroring, registry resolution and policy allowlists

- Add optional negotiated node-protocol feature (`input-mirror-v1`) for
  bundle lookup/fetch/push with bounds/rate limits/tenant binding, reuse
  generic artifact/chunk storage; implement registry descriptor resolution
  and policy allowlists/modes (mirror-first/mirror-only/offline); optional
  read-only HTTP adapter boundary (adapter conformance fixture, no core
  listener).
- Proof: protocol codec/negotiation/mixed-peer tests, in-process/Iroh
  transfer fixtures, authorization/tenant mismatch/revocation/denial tests,
  allowlist/mode matrix including no silent upstream fallback, limits/
  cancellation/timeout tests; registry conflict and signature tests.
- Acceptance: trusted mirror serves verified pinned input to a node and
  evaluator uses it without upstream access; mirror-only/offline refuses
  upstream; untrusted/config-denied fetch fails typed; no public discovery or
  new inbound listener in core.

### Slice 4 — Private registries, revocation, audit/approvals and proof

- Complete registry publication/update via signed descriptors, revocation/
  denylist propagation, approval-gated exceptions, audit/events/metrics, and
  offline bundle integration; add VM/failure-injection proof and update
  verification matrix/docs/limits.
- Proof: integration/VM test with two nodes mirroring a pinned flake input
  for a real Nix fixture (Lix 2.95.4), lock-mismatch/tamper/revocation denial,
  offline import without network, revocation-before-use, concurrent fetch/
  eviction, disk full, registry conflict; failure injection for peer offline/
  partial transfer.
- Acceptance: all documented limits verified and recorded; default off;
  schema snapshots/CLI/MCP/NixOS docs updated; no secret/source URL leakage in
  outputs; typed fail-closed behaviour throughout.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Which input types/source formats are first-class | Lockfile-pinned Git-tree and archive/tarball fixtures via open source-format adapters; path inputs only when content-addressed and policy-allowed; unknown kinds fail typed until an adapter is tested. |
| Bundle format and storage reuse | Canonical directory/manifest with BLAKE3 content-addressed blobs reusing generic artifact transport; no Nix binary-cache/store format; optional archive/compression adapter later, no claim of xz/bzip2 support. |
| Lock binding strength | Require exact locked revision/hash + canonical lock-graph digest + canonical tree digest; no mutable branch/tag or unpinned input mirroring; ambiguous/unsupported source shapes refused. |
| Trust in publisher vs mirror | Verify bundle publisher signatures/trust and allowlist; mirror operator identity is transport trust, not source authenticity; revocation always wins; no claim lock hashes prove upstream honesty. |
| Registry model | Self-hosted configured/signed registry descriptors scoped by trust domain/org; no public registry lookup, no DHT, no hosted service required; duplicate/conflicting scopes fail closed. |
| Serving transports | Node protocol/Iroh primary using existing chunk transport; optional opt-in read-only HTTP adapter only when configured; no new core inbound listener, no SSH. |
| Offline/air-gap packaging | Reuse offline bundle direction (signed manifest + referenced blobs, generic artifact/store-path for closures); export/import works via filesystem/removable media; no public network requirement. |
| Retention and eviction | Bounded TTL/size with dedupe, pin-aware retention tied to active pins/rollouts, rebuildable indexes, non-destructive GC; eviction never touches Nix store paths. |
| Policy and default sharing | Off by default; local export/import usable without shared serving; explicit allowlists/modes; cross-domain serving requires explicit grants; approval-gated exceptions. |
| Provenance and update integration | Bind bundles to lock/revision digests for provenance and update proposals; provenance/log remain separate layers; forge/update adapters stay non-core. |
