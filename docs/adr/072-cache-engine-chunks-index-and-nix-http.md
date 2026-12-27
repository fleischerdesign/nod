# ADR-072: Cache Engine, Content-Addressed Chunks, Embedded Index and Nix HTTP Frontend

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-019 (store optimization and binary cache push — historical interface), ADR-066 (artifacts, `iroh-blobs` and Nix store transfer), ADR-063 (capability model and open taxonomies)
- **Related:** ADR-065 (Iroh transport), ADR-067 (SSH-free execution), ADR-070 (verification and performance), ADR-073 (cache tiers and peer serving), ADR-074 (cache trust, build-through and hardening), [cache-engine-and-http.spec.md](../spec/cache-engine-and-http.spec.md), [operations guide](../operations/cache.md)


> **Amended 2026-12-27 (ADR-084):** cache manifests are now the shared
> `StorePathManifest` (namespace stays in index/storage/authorization scope,
> not the signed manifest), the metadata index schema version is 2
> (old index/manifest objects are rejected and must be purged/rebuild),
> cache Tier 0/staging/GC/chunking/NAR/trust verification compose shared
> `nod-domain::store_path` and `nod-infrastructure::store_path` primitives,
> and cache peer transport uses `store-path-v1` cache scope (the previous
> cache-specific peer feature/messages are removed). Cache-only storage,
> HTTP/S3, tiers, build-through, key lifecycle, scrub/repair and namespaces
> remain cache features.

## Context

nod had a generic content-addressed artifact data plane (ADR-066) that
initially also carried whole-closure Nix transfer (later replaced by core
store-path distribution, ADR-084), but no self-hosted Nix binary cache: stock Nix clients could not
substitute from or push to a nod node, there was no embedded chunk/manifest
index, no closure-aware cache GC or pins, and no namespace-scoped cache that a
later hosted service could reuse without forking engine logic. At the same time
the existing `iroh-blobs` data plane, node runtime, capability catalog, policy,
approvals, audit and verification matrix had to stay the only integration
surface: cache is a capability/role preset on the unified `nod` runtime, not a
separate daemon, binary or node mode, and core must stay vendor- and
SaaS-agnostic.

## Decision

### 1. Hexagonal cache engine inside the unified node runtime

- **Domain** (`nod-domain::cache`): pure cache value objects and validation —
  `CacheNamespace`, `ChunkEncoding`/`ChunkRecord`, `ChunkingSpec`,
  shared `StorePathManifest`/`NarChunk`/`StorePathProvenance` (re-exported;
  namespace is external), `NarInfo`/`NixCacheInfo` (`cache::nix`), `NarVariant`,
  `CachePin`/`CachePinKind`, `UploadTransaction`,
  `CacheGcPlan`, `CacheQuota`, `CacheTrustPolicy`, `CacheMetrics`,
  `CacheUsageEvent`, key lifecycle state, peer/availability/staging/build-through
  models and scrub/repair reports. No filesystem, index, HTTP, Nix or network
  I/O.
- **Application** (`nod-application::cache`, `cache_peer`): zero-I/O
  `CacheService` (upload transaction state machine, trust/signature
  orchestration, conflict guard, proof-of-possession, closure-aware GC, pins,
  verification, export/delete/rebuild, key lifecycle, scrub/repair) and
  `CachePeerService` (tier serving, staging cleanup, fetch, prefetch, rollout
  source selection, build-through). `CachePeerService` composes over
  `CacheService`; there is one manifest/chunk format, one trust model and one
  source-selection engine.
- **Ports** (`domain::ports::cache`, `cache_peer`): `CacheIndexPort`,
  `CacheStoragePort`, `CacheDataPort`, `CacheNixExportPort`,
  `CacheNixSignerPort`, `CacheKeyStatePort`, `CacheTrustSourcePort`,
  `CacheUsageSinkPort`, `CacheClockPort`, `CachePeerDiscoveryPort`,
  `CacheStagingPort`, `CachePeerCachePort`, `CachePeerClientPort`,
  `CachePeerServePort`, `CacheUpstreamHttpPort`, `CacheAvailabilityHintPort`
  and `CacheBuildExecutorPort`. Self-hosted deployments bind local adapters;
  a hosted service can bind shared object stores, KMS/HSM signers, signed
  trust/policy sources, metering sinks and a different clock without changing
  domain/application logic.
- **Infrastructure** (`nod-infrastructure::cache`): sharded local storage,
  optional S3-compatible object backend, embedded `redb` index, FastCDC v1
  chunker, zstd/none codecs, NAR validation/reconstruction, Nix CLI
  export/import + GC roots, Nix signer/key-state adapters, HTTP binary-cache
  server, shared `store-path-v1` Iroh client/server cache-scope wiring, shared
  staging, Tier 1b peer cache, upstream HTTP adapter and runtime assembly. `nod-node` starts the cache
  runtime when `[cache] enabled = true` (daemon or CLI cache commands).
- **SaaS-ready boundary:** every cache object and operation is namespace-scoped
  from day one (no single-tenant or local-only shortcuts); security material
  (keys, trust, quotas, policy) comes through config or injectable ports;
  data export, delete/tombstone and index rebuild exist in core; no billing,
  UI, tenant provisioning or platform identity lives in core.

### 2. Two-level content-addressed chunk model

- **Chunk identity** is the BLAKE3-256 hash of the **raw** chunk bytes. A
  stored encoding carries `codec` (`zstd` or `none`), optional zstd `level`
  (1..=22), `encoded_hash = BLAKE3(encoded bytes)`, `raw_len` and
  `encoded_len`; one content hash may have multiple encodings. Reads verify the
  encoded hash/length, decode, then verify the raw hash/length (`verify_chunk`).
- **Chunking** is deterministic shared FastCDC v1 with a fixed gear table,
  parameters validated as `min >= 64`, `avg` a power of two,
  `min <= avg <= max` and `max <= 1 MiB`. Defaults are `min=64 KiB`,
  `avg=256 KiB`, `max=1 MiB`; the
  canonical versioned identifier `fastcdc-v1:<min>/<avg>/<max>` is stored in
  every manifest. Changing parameters creates a new chunking identifier and
  does not invalidate old manifests; no background rechunk/repack job exists.
- **Encoding and reconstruction** validate the raw NAR bytes and syntax before
  ingest, recompute the Nix SHA-256 NAR hash/size (never trusting client
  values), and verify chunk sums/offsets against the manifest. Local store
  awareness and Tier 0 on-demand exports use the same deterministic chunker so
  chunk maps match uploads.

### 3. Canonical manifests, Nix narinfo and server variants

- `StorePathManifest` version 1 (shared with core store-path distribution;
  namespace is not a manifest field) is canonical JSON: full store path,
  `nar_hash`/`nar_size` (SHA-256 in Nix base32 narinfo form), versioned
  chunking id, contiguous ordered chunks (`content_hash`, `offset`, `raw_len`),
  sorted/unique references, deriver, optional `ca`, unique-key Nix `sigs`,
  bounded `provenance` (`StorePathProvenance`: builder node id, builder label,
  derivation, inputs_hash, built_at, source, <=16 non-secret metadata
  entries), `serving_node_id`, optional Ed25519 `signature` and `created_at`.
  The node signature covers canonical JSON without `signature`; the manifest
  content hash (`manifest_hash`) is the BLAKE3-256 hash of canonical bytes.
  Cache namespace remains the index/storage/authorization scope.
- `NarInfo` renders exactly Nix's fields: `StorePath`, `URL`,
  `Compression` (always explicit: `zstd` or `none`; omitted/bzip2/xz are
  rejected), `FileHash`/`FileSize` (SHA-256/size of the stored compressed
  variant), `NarHash`/`NarSize` (SHA-256/size of the raw NAR), `References`
  base names, `Deriver` (`unknown-deriver` when absent), one or more `Sig`
  lines and optional single `CA`. Parsing ignores unknown fields (Nix forward
  compatibility) and rejects duplicate single-valued fields. Nix fingerprints
  and Ed25519 signatures are libsodium/Nix compatible.
- `NixCacheInfo` serves `StoreDir: /nix/store`, `WantMassQuery: 1` and
  configurable `Priority` (default 30). A lazily generated seekable `NarVariant`
  is keyed by `(nar_hash, compression, level)`, records `file_hash`/`file_size`,
  a contiguous raw-to-stored chunk map and relative URL
  `nar/<nix-base32 file_hash><.nar|.nar.zst>`. Variant generation is
  single-flighted and cached with lower retention priority than base chunks;
  serving streams file/object ranges without full materialization.
- Limits bound NAR size (8 GiB), canonical manifest size (64 MiB), narinfo
  size (1 MiB), chunk count, chunk size and closure paths. Store paths and
  relative URLs are strictly validated; path traversal and malformed NARs are
  rejected.

### 4. Embedded ACID index and crash consistency

- Metadata lives in an embedded `redb` database (`metadata.redb`) with schema
  version 2; unknown/old versions (including v1) are rejected with
  `cache.index_version` and the index is rebuildable from stored
  manifest/chunk objects instead of migrated. Old v1 cache objects/manifests
  are rejected by the shared strict canonical parser and are not migrated. Tables store namespaces,
  active manifests/store-path mappings, chunk/encoding metadata, variants and
  URL mappings, upload transactions, pins, conflicts, tombstones and additive
  metrics; large chunk bytes are never stored in the index.
- Uploads follow a persisted transaction: create `Pending` reservation (TTL,
  quota hold, disk preflight) → verify/ingest chunks and manifest object →
  mark `Staged` → atomically commit manifest mapping, chunk metadata, conflict
  check and metrics in one redb transaction (`commit_upload`) → remove the
  transaction. Failed/expired uploads clean created encodings/manifest objects
  and reservations; startup/periodic cleanup removes expired transactions and
  stale temporary files.
- GC and delete commit metadata changes and tombstones **before** physical
  object deletion (`commit_gc`, `commit_delete`); a mid-operation deletion
  failure leaves committed metadata and is reported (`cache.gc_cleanup`) so
  repair/index rebuild can clean orphans. Storage writes use temporary files,
  `fsync` and atomic rename on local storage; object writes are content-addressed
  and idempotent on S3-compatible storage (ADR-074).

### 5. Local content-addressed storage and namespace scoping

- Default backend is local filesystem under `[cache].cache_dir` (default
  `<state.shared>/cache`), with shared-state permissions (`2770` directories,
  `0660` files), strict object-key validation (hashes/namespaces only, never
  client file names) and sharded paths:
  `chunks/<scope>/<2 hex>/<encoded_hash>.<codec-tag>`,
  `manifests/ns-<namespace>/<2 hex>/<manifest_hash>.json`, and
  `variants/ns-<namespace>/<nar-hash>/<codec-stem>.variant` plus `.variant.json`.
  Chunk scope is `ns-<namespace>` for the default `isolated` pool or `shared`
  for opt-in cross-namespace dedup; metadata is always namespace-isolated.
- Namespace identifiers are 1..=64 characters starting with a lowercase letter
  or digit and containing lowercase letters, digits, `.`, `_` or `-`. Per
  namespace quotas (bytes, manifests, distinct chunks, pins) are hard and
  fail-closed before writes; disk-space preflight runs before ingest/import;
  unknown namespaces return `cache.namespace`.
- Pins/leases carry namespace, store path, closure flag, owner, kind
  (`manual`, `generation`, `rollout`, `desired_state`; `pending_upload` is
  transaction-managed), creation/expiry and correlation id. Expiry is
  fail-closed (`now >= expires_at`). Closure-aware GC marks pinned paths and
  referenced closures, protects pending upload chunks, retains unpinned
  manifests within the configured grace period, sweeps manifests/chunks/variants
  with commit-before-delete and returns a dry-run plan with retained reasons and
  missing-reference diagnostics.
- Export writes a version 1 `CacheExportDocument` plus manifest/chunk/variant
  objects to a destination directory; delete records tombstones (per path or
  whole namespace) and physically removes unreferenced objects; rebuild scans
  stored manifest/chunk objects, verifies hashes/trust and repopulates the
  index (`reset` clears before repopulating). Tier 1b export/delete/rebuild
  hooks extend these operations to the optional peer cache (ADR-073).

### 6. Opt-in Nix HTTP binary-cache frontend

- `[cache.http]` is **off by default**; enabling `cache.enabled` and
  `cache.http.enabled` requires an explicit `listen = "IP:port"`. It is the only
  inbound TCP listener nod can open and is a stock-Nix compatibility surface,
  not a nod node transport. TLS termination and mTLS are not built in; a plain
  HTTP listener is expected behind a reverse proxy.
- The listener serves one configured namespace: `GET/HEAD /nix-cache-info`,
  `GET/HEAD /<32-char-hash>.narinfo` (optional `?compression=zstd|none`),
  `GET/HEAD /nar/<file>` (single-range `Range` → `206`/`416`,
  `Accept-Ranges`, strong ETag from `FileHash`, immutable `Cache-Control`) and
  the Nix write flow: `PUT /nar/<file>` streams a body to a bounded temporary
  staging file while hashing, then `PUT /<hash>.narinfo` verifies the store
  hash, staged file hash/size and narinfo, runs `CacheService` verification
  (NAR syntax/hash, trust/Nix signatures, closure completeness, conflict/PoP,
  server signing) and commits atomically. An idempotent retry of an existing
  identical path returns `200`.
- Authentication is scoped by namespace and read/write permission: a mode-0600
  JSON auth file with version 1 hashed credentials (`kind` `basic` or `bearer`,
  `secret_hash` `sha256:<hex>`, `namespaces`, `permissions` `read`/`write`)
  plus optional daemon-issued agent tokens as bearer tokens. `read_policy` is
  `public` or `authenticated` (default authenticated); writes are always
  authenticated. Basic auth supports stock `netrc`; bearer tokens support
  curl/CI. Unknown/admin paths return 404; errors are sanitized and never
  include secrets.
- Request body, global rate, in-flight concurrency and staging TTL are
  bounded; staging is in-memory mapped to temporary files, cleaned on TTL,
  shutdown and startup; rate limit returns `429`, overload `503`, NAR-not-staged
  and conflict `409`, trust/forbidden `403`, auth `401`, oversize `413`,
  quota `507`, invalid input `400`, unknown path/method `404`/`405`.

### 7. Operations, capabilities, configuration and governance

- Catalog operations (`nod-application::catalog` single source of truth, with
  schemas in `docs/reference/schemas/`): `cache_status`, `cache_push`,
  `cache_verify`, `cache_gc`, `cache_pin`, `cache_unpin`, `cache_export`,
  `cache_delete`, `cache_rebuild_index`, `cache_peers`, `cache_fetch`,
  `cache_prefetch`, `cache_keys`, `cache_key_rotate`, `cache_key_retire`,
  `cache_key_revoke`, `cache_scrub`, `cache_repair`, plus the artifact cache
  operation `cache_serve` from ADR-066 (clarified below). CLI leaves map to
  them: `nod cache status|push|verify|scrub|repair|gc|pin|unpin|export|delete|rebuild-index|peers|fetch|prefetch|keys|serve`.
  `nod store push` remains the separate ADR-019 host-closure push to an external
  Nix cache URI; `nod cache push` pushes into the local namespace cache.
- Capabilities: `cache.serve`, `cache.status`, `cache.push`, `cache.verify`,
  `cache.gc`, `cache.pin`, `cache.unpin`, `cache.export`, `cache.delete`,
  `cache.rebuild`, `cache.fetch`, `cache.peers`, `cache.peer`,
  `cache.prefetch`, `cache.keys`, `cache.scrub`, `cache.repair`, and
  `store.serve` for Tier 0 (ADR-073/ADR-084). The generic `cache_serve`
  operation and daemon Tier 2 cache serving both require `cache.serve`, but
  they remain distinct paths: `cache_serve` allowlists generic artifact-cache
  blobs from ADR-066, while Tier 2 serving answers `store-path-v1` cache
  scope manifest/chunk requests from the namespace cache.
- Strict `[cache]` configuration defaults safely: disabled cache, HTTP listener
  off, isolated chunk pool, zstd default, bounded limits/quotas, trust required.
  Sub-sections `[cache.chunking]`, `[cache.quota]`, `[cache.limits]`,
  `[cache.trust]`, `[cache.http]`, `[cache.stage]`, `[cache.fetch]`,
  `[cache.peer]`, `[cache.seeding]`, `[cache.prefetch]`, `[cache.signing]`
  (plus `signing_key_paths`), `[cache.build_through]`, `[cache.storage]`
  (`[cache.storage.s3]`), `[cache.scrub]`, `upstream_http_caches` and
  `[cache.peer].allow_store_paths` are strict and mirrored by the NixOS
  module; core `[store.serve]`/`[store.trust]` live in ADR-084. The generated
  schema is `docs/reference/schemas/node-config.schema.json`.
- Every catalog operation is policy-authorized. Mutating/destructive
  operations use the shared approval enforcement where policy requires it
  (dry-run GC/repair skip destructive enforcement); audit records use
  `AuditOperation::cache()`, emit typed cache events and exact usage/metering
  events with correlation ids (namespace, bytes, requests, dedup, GC,
  build-through). Secret material (signing keys, S3 credentials, auth hashes)
  never appears in config output, schemas, metrics, logs, events or audit.

### 8. Engine invariants (testable)

- **I1 Integrity:** no bytes are served or imported without verifying stored
  encoding hash, raw chunk hash, NAR hash/size and manifest canonical hash;
  reconstructed NAR bytes are identical to the exported NAR.
- **I2 Closure completeness:** by policy (`require_closure_complete`) a path
  is accepted only when its references are present in the namespace; import
  verifies the complete closure.
- **I3 Trust:** manifests/Nix signatures/trusted builders follow the namespace
  trust policy using shared verification (Nix signature/revocation verifier);
  unsigned content requires explicit `allow_unsigned`; key material stays
  private (ADR-074).
- **I4 Conflict safety:** a store path never silently changes NAR hash;
  conflicting uploads are rejected or quarantined (`reject`/`quarantine`), with
  explicit `allow_content_addressed` limited to CA paths, and are recorded.
- **I5 Pin/lease safety:** GC never deletes manifests/chunks reachable from an
  unexpired pin/lease or active upload transaction; deletion is
  commit-before-delete and crash-recoverable.
- **I6 Tenant isolation:** metadata is namespace-isolated; shared chunk pools
  are opt-in and access still requires an authorized manifest/grant; no
  cross-namespace metadata/pin/quota leakage.
- **I7 Idempotency:** duplicate push/commit of the same path/content is
  idempotent; retries/resume do not corrupt state.
- **I8 Bounded resources:** limits, quotas, bounded queues/buffers, timeouts,
  backpressure and disk preflight apply before writes; temp files are cleaned.
- **I9 Observability/audit:** state changes are audited, emit cache events and
  usage accounting; no per-path/tenant high-cardinality metric labels or secret
  values.
- **I10 Protocol conformance:** emitted `nix-cache-info`/narinfo/HTTP semantics
  are accepted by real Nix clients; client-supplied hashes/sizes are always
  recomputed; peer/cache scope uses `store-path-v1` with the previous
  cache-specific wire messages removed.

### 9. Failure model

Crash-stop at any point, truncated/partial writes, `ENOSPC`, corrupt
chunk/manifest/variant, index loss, network failures and clock skew are
explicit: local writes are temp+fsync+rename, metadata changes are redb ACID
transactions, uploads reserve then expire by TTL, GC/delete commit metadata
before deleting objects, temp/staging debris is cleaned on startup/shutdown,
index rebuild recovers from stored objects, and quota/disk preflight fails
closed without partial import.

## Consequences

- One self-hosted, namespace-scoped Nix binary cache is available through the
  existing `nod` binary and node runtime, with stock Nix read/write compatibility
  and an Iroh-native peer path (ADR-073) sharing one store, manifest and trust
  model.
- No mandatory external database, Postgres or separate cache service is
  required; the embedded redb index rebuilds from content-addressed objects.
- Stock Nix HTTP clients receive whole compressed NARs; chunk-level dedup and
  parallel chunk fetch benefits apply to nod peers/nodes using the native path.
- Namespace/scoping, generic ports, usage events and export/delete/rebuild keep
  a future hosted service additive rather than a fork.
- Cache TLS termination remains a reverse-proxy deployment concern; xz/bzip2
  codecs are not implemented; no legacy stdout/format compatibility is kept.

## Rejected alternatives

- **Attic/Cachix custom-push-only client protocol** — stock Nix must both
  substitute and `nix copy --to` into the cache; standard HTTP read/write
  remains the compatibility contract and nod-native push shares the same store.
- **Fixed-size chunks** — offset shifts break dedup across rebuilds; FastCDC v1
  content-defined chunking is versioned in every manifest.
- **Whole-NAR compression only** — would lose chunk-level dedup; seekable
  compressed variants are generated lazily for stock Nix while raw chunk
  encodings serve nod peers.
- **Mandatory external metadata database** — violates self-hosted simplicity;
  redb is embedded and rebuilt from objects. External Postgres remains a hosted
  service concern behind ports.
- **Serving arbitrary cached blobs or hash-only downloads** — turns the node
  into a public hash oracle; serving requires auth/grants and manifests.
- **Always-on HTTP listener, or using HTTP as the nod peer transport** — opens
  an inbound TCP port by default; HTTP is an explicit opt-in compatibility
  surface and nod peers use Iroh (ADR-065/073).
- **Caching unverified bytes or trusting client metadata** — all hashes, NARs,
  signatures and trust policy are recomputed/verified before commit/serve.

## Implementation

`crates/nod-domain/src/store_path/*` (shared manifest/closure/trust/limits/
errors), `crates/nod-domain/src/cache/{model,nix,config,keys,peer,scrub,
storage}.rs`, `crates/nod-domain/src/ports/{cache,cache_peer,store_path}.rs`,
`crates/nod-application/src/{cache,cache_peer,operations/cache}.rs`,
`crates/nod-application/src/catalog.rs`,
`crates/nod-infrastructure/src/store_path/*` (shared Nix/NAR/chunking/GC/
staging primitives), `crates/nod-infrastructure/src/cache/{storage,
object_backend,s3_backend,index,fastcdc,compression,nar,nix_export,iroh_peer,
http,signer,key_state,runtime}.rs`, `src/commands/cache.rs`,
`modules/nixos/default.nix`, `tests/nixos/vm-cache.nix`,
`tests/nixos/vm-cache-fleet.nix`,
`crates/nod-infrastructure/tests/{cache_engine_integration,cache_http_integration}.rs`
and property/failure tests. See
[cache-engine-and-http.spec.md](../spec/cache-engine-and-http.spec.md),
[configuration reference](../reference/configuration.md) and
[operations guide](../operations/cache.md).
