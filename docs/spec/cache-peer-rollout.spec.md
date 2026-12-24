# Cache peer rollout and Tier 1b specification (I10b2)

Status: implemented. Extends `docs/spec/` cache/peer design and the binding
briefs `/tmp/opencode/nod-cache-peer-design.md` and
`/tmp/opencode/nod-cache-design.md` §5.8.1.

## Scope

- **Availability hints**: TTL-bound `CacheAvailabilityRecord` entries in
  `nod-domain::cache::peer` (node, namespace, optional store path, manifest
  hash, tier Tier 0/Tier 1b/Tier 2, expiry, capacity hint, advisory
  `rollout_wave`, `previous_generation`). Expiry is fail-closed at
  `now >= expires_at`; advisory hints are clamped to `availability_ttl_secs`
  on ingestion (clock-skew safety). I7 `CoordinatorWorker` records hints only
  for online registered nodes, validates tenant/trust binding, clamps TTL to
  3600 s, bounds the table, purges hints on offline presence/`mark_offline`
  and expiry, and implements `CacheAvailabilityHintPort`; snapshots expose
  `cache_availability`. Hints never authorize: the application requires
  explicit configured grants at request time and ignores unknown peers,
  invalid/expired hints and tier/namespace mismatches.
- **Source selection (pure application policy)**: deterministic ordering
  prefers authorized earlier-wave Tier 0 peers (or previous-generation Tier 0
  peers during rollback), then other Tier 0, Tier 1b, Tier 2 and explicit
  upstream HTTP; wave/load/node-id/name/endpoint tie-breaks; blacklisted or
  expired sources are excluded; peers at their concurrency cap are demoted
  behind available sources. Chunk assignment is bounded per peer
  (`max_chunks_per_peer`), with per-peer concurrency gates and
  `max_parallel_chunks_per_peer`; fallback reasons (`stale_hint`,
  `quarantined`, `unreachable`, `corrupt`, `unauthorized`, `load_capped`,
  `not_found`) and wave hit/miss counters are recorded with safe labels.
- **Previous generation**: rollback source preference consumes
  `previous_generation` hints; Tier 0 is preferred first and Tier 2/upstream is
  the deterministic fallback when the previous generation is GC'd/unreachable.
  Tier 1 retention reuses existing Nix profile/GC-root/Tier 2 pins/leases.
- **Optional Tier 1b peer cache** (`[cache.peer]`, capability `cache.peer`):
  default off; explicit namespaces; hard `max_bytes`/`max_disk_percent` quota
  checked before writes; deterministic LRU/FIFO manifest-level eviction; no
  pins; namespace-isolated content-addressed raw chunks and manifest metadata
  under `<cache>/peer-cache` (shared 2770 dirs / 0660 files); startup/temp/
  corruption cleanup; manifest-authorized chunk admission (`put_chunk` only
  for an admitted manifest, BLAKE3/size verified on write and read); reads hold
  active-read counts so eviction never unlinks bytes in use; corrupt chunks are
  quarantined; quota/oversize/corruption failures are typed and observable.
  Serving uses the existing authorized `nod-node/1` cache-peer manifest/chunk
  messages (explicit grant, rate/bandwidth/concurrency caps), advertises
  `cache.peer`, prefers Tier 2/Tier 0 before Tier 1b (and removes duplicate
  Tier 1b copies when a path is locally present/imported), and exports
  delete/rebuild/export hooks for tenants.
- **Prefetch**: catalog op `cache_prefetch` (`nod cache prefetch`) is
  policy/approval-gated (capability `cache.prefetch`), audited, emits
  `cache_prefetch_completed` events and `CacheUsageOperation::Prefetch`
  metering, and only runs when `[cache.prefetch]` enables the namespace and
  target (`store` or `tier1b`). `store` imports through the existing fetch
  pipeline; `tier1b` resolves authorized manifests, fetches missing chunks via
  staging (cleaned after admission), and fills Tier 1b without importing the
  closure into `/nix/store`. No fleet-wide replication is performed.
- **CLI/status/catalog**: `nod cache status` and `nod cache peers` surface
  Tier 1b quota/used/chunks/manifests/evictions/quota rejections/hits,
  availability hints, rollout/seeding state (including hit-ratio basis points),
  per-peer bounded load and fallback reasons; catalog schemas include
  `cache_prefetch` and updated `CacheStatus`/`CachePeersReport`/config.
- **Configuration/NixOS module**: strict `[cache.peer]`, `[cache.seeding]`,
  `[cache.prefetch]` parsed/validated by `StructConfig`/`NodeConfig`; mirrored
  in `modules/nixos/default.nix` with non-empty namespace/target assertions.

## I10c-1 extensions

- **Policy-gated build-through** (`[cache.build_through]`, default off):
  explicit trusted `builders` (`node_id`, Iroh `endpoint`, capabilities
  requiring `exec.build` and `store.serve`, optional namespaces/caps/timeout),
  allowed namespaces/derivers/store paths, global/per-builder concurrency and
  rate bounds, timeout, disk preflight, bounded negative cache and recursion
  guard. On an authorized Tier 2 `cache.serve`/fetch miss carrying a deriver
  hint, the cache node dispatches the existing `exec.build` capability over
  Iroh, fetches the builder's authorized Tier 0 manifest/chunks, verifies
  manifest signature/provenance/trust/revocation, closure completeness, chunk
  hashes and NAR hash/size, enforces allowlists/conflict guard, signs outputs
  according to policy and ingests through the namespace Tier 2 engine.
  Failures/freshness are audited, metered and exposed in `CacheStatus`
  build-through metrics/events; no SSH, new transport, implicit local build or
  fleet-wide replication is introduced.
- **Signing key lifecycle** (`[cache.signing]`): primary/overlap active keys
  via the generic signer port; public-only lifecycle/revocation state stored
  atomically per namespace under `<cache>/keys/<namespace>.json` (0660).
  Policy/approval/audit/event-gated `cache_keys` / `cache_key_rotate` /
  `cache_key_retire` / `cache_key_revoke` catalog operations and `nod cache
  keys` CLI. Narinfo re-signs on read with active keys preserving non-revoked
  incoming signatures; retirement removes old server signatures; revocation
  rejects revoked key ids/trusted Nix keys before serve/import/build-through.
  Private keys remain 0600 signer material and never appear in config output,
  reports, logs, events or audit.
- **Verification**: real Iroh builder-capability/cache integration test,
  in-process Nix fixture build-through/quota/rate/recursion/trust tests,
  rotation/revocation integration tests, `vm-cache-build` (real Nix
  `exec.build` + build-through + stock HTTP + untrusted builder), `vm-cache`
  extension (real Nix HTTP rotation/revocation) and `vm-cache-fleet`
  (multi-node prefetch/build-through/pins/GC/offline/relay/HTTP).

## I10c-2 storage, scrub and hardening extensions

- **Optional object storage** (`[cache.storage]`): `backend = "local"`
  (default) or `"s3"` with strict `[cache.storage.s3]` endpoint/bucket/
  prefix/region/path-style and 0600 credential-file or env-var reference pairs
  (no inline secrets), timeout/retry/backoff/multipart/read-your-writes
  bounds. Objects live behind the shared cache storage port with conditional
  `If-None-Match: *` writes, ETag/size verification, bounded retries on
  408/429/5xx/transport failures, multipart part retry/abort, bounded HEAD
  confirmation and typed error mapping; local state keeps the rebuildable
  redb index, staging, temporary files and key state. A namespace index is
  single-writer at a time and rebuildable via `cache rebuild-index`; no
  multi-writer linearizability is claimed. A deterministic offline S3 test
  server in `nod-testkit` exercises conditional writes, pagination, range
  reads, multipart, fault injection and secret non-leakage; local and S3
  backends share one conformance suite and S3 integration covers push,
  verify, narinfo/variant generation, index rebuild, fetch/import and HTTP
  serving.
- **Scrub/repair**: `[cache.scrub]` opt-in periodic daemon schedule
  (`enabled` default false, `interval_secs`, `verify_variants`,
  `auto_repair`); catalog `cache_scrub` (read-only) and `cache_repair`
  (destructive, policy/approval/audit/event/usage gated) with `nod cache
  scrub|repair` CLI. Scrub is non-destructive and reports orphan/manifest/
  chunk/variant consistency issues. Repair (`--dry-run` supported) rewrites
  missing/corrupt manifest objects from the embedded index, removes corrupt
  variants for lazy regeneration, quarantines/deletes corrupt chunk/manifest
  objects, cleans isolated-pool orphans and deletes/tombstones unrecoverable
  paths; metrics `scrub_runs`/`scrub_issues`/`scrub_repairs`/
  `scrub_quarantined` and events/audit expose outcomes.
- **Hardening and verification**: failure-injection tests (write failure no
  orphans, GC commit-before-delete failure, crash-before-commit TTL cleanup,
  disk-full/truncated NAR fail-closed, key-state rollback), property/model
  tests (FastCDC parity, manifests, narinfo, NAR, index rebuild, upload/GC/pin
  state machines, keys) and a seeded parser/HTTP framing fuzz harness.
  `tests/nixos/vm-cache-fleet.nix` runs four offline VMs over real Nix stores
  and Iroh direct + local relay for prefetch, build-through, pins/GC, stock
  HTTP signatures, offline fallback and relay-only fetch. Ignored benchmark
  harnesses and documented methodology/numbers are in
  `docs/performance/cache-benchmark.md` and `docs/performance/iroh-baseline.md`.

## Invariants and verification

- **T1b-1 / AUTH-1 / VER-1 / SCHED-1 / OBS-1**: bounded quota/eviction/no pins;
  explicit grants + manifest-gated chunks (no hash-only oracle); every chunk
  re-verified on read/admission; bounded chunks/streams/semaphores; metrics,
  events, audit and usage counters with safe labels.
- **Tests**: domain/config tests; application pure policy tests; coordinator
  hint TTL/clock-skew/offline-purge test; Tier 1b adapter unit tests; real Nix
  + DirectPeer integration tests (Tier 1b prefetch/serve without import, quota
  eviction fallback, corrupt/unauthorized denial, wave hints/rollback) and real
  Iroh tests; four-VM `vm-cache-rollout` check; ignored deterministic
  benchmark/measurement documented in `docs/verification-matrix.md`.
