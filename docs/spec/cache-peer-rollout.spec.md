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
