# ADR-073: Cache Storage Tiers, Peer Serving, Rollout Seeding and Source Selection

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-066 (artifacts, `iroh-blobs` and Nix store transfer), ADR-072 (cache engine and HTTP frontend), ADR-065 (Iroh transport), ADR-069 (coordinator worker boundary)
- **Related:** ADR-067 (SSH-free execution), ADR-070 (verification and performance), ADR-074 (cache trust, build-through, keys and hardening), [cache-peer-serving-and-tiers.spec.md](../spec/cache-peer-serving-and-tiers.spec.md), [operations guide](../operations/cache.md)


> **Amended 2026-12-27 (ADR-084):** cache peer transport now uses the shared
> `store-path-v1` protocol with `StorePathScope::Cache`; the previous
> cache-specific peer feature/messages and client are removed. Tier 0 cache
> serving reuses the shared store-path exporter/manifest/staging/GC/NAR
> primitives and shared `StorePathManifest`. `[store.serve]` is core
> store-path serving config (`serve_paths`, export/rate/bandwidth/manifest
> cache/temp dir); cache Tier 0 namespaces come from explicit peer
> `[peers.<name>].namespaces` grants and its cache-only store-path allowlist
> moves to `[cache.peer].allow_store_paths`. Core earlier-wave sources are
> optional GitOps plan/rollout store sources (ADR-076/077/084), not cache
> availability hints; cache wave/rollback hints remain cache-only.

## Context

Fleet deployments need a pre-built closure present before every target is
switched. Copying every closure to every host duplicates Nix stores and wastes
disk; proxying everything through one HTTP cache node centralizes bandwidth
and adds a bottleneck; and a public discovery/DHT or inbound listener conflicts
with nod's Iroh-first, self-hosted, no-SSH boundary. Nodes also already hold
previous or earlier-wave closures in their local Nix store, which are natural
LAN/direct sources at zero additional persistent storage. The design therefore
needs explicit tiers, bounded/ephemeral caches, explicit authorization and a
deterministic fetch/source-selection pipeline.

## Decision

### 1. Four storage tiers plus an external upstream source

- **Tier 0 — on-demand local Nix store serving (zero extra persistent
  storage).** Cache Tier 0 requires `[cache] enabled = true`, capability
  `store.serve`, `[store.serve].enabled = true`, explicit peer namespace
  grants (`[peers.<name>].namespaces`) and cache-only path allowlist
  `[cache.peer].allow_store_paths` (empty allows any valid local path in an
  authorized namespace). It exports the NAR on demand under a temporary Nix
  GC-root lease in `<cache>/tier0-gc-root-leases` via the shared store-path
  exporter, verifies NAR hash/size, chunks deterministically with shared
  FastCDC v1, finalizes/signs the shared `StorePathManifest` (verifying Nix
  signatures/trust) and serves requested chunks in a verified stream. Only
  small manifest metadata is cached in memory (`manifest_cache_entries`,
  bounded oldest-insertion eviction); no chunk copy is persisted. Temporary
  export files and GC-root leases are released on completion/cancel/error and
  stale leases are cleaned on startup. Stale cached manifests are dropped when
  the local path changes NAR hash; tampered/missing local paths fail closed.
  Core-scope store serving uses the same service with `[store.serve]`,
  published roots and `[peers.<name>].store_serve` grants (ADR-084).
- **Tier 1 — bounded ephemeral staging (`[cache.stage]`).** A per-node scratch
  cache under `<cache>/stage` for in-flight/resumable raw chunks, namespace
  isolated, bounded by hard `max_bytes` and optional `max_disk_percent`
  (1..=90), `ttl_secs`, `max_concurrent_transfers` and periodic
  `cleanup_interval_secs`. Acquisition checks quota before work starts and
  reserves missing bytes; identical raw chunks are refcounted across
  concurrent operations; quota exhaustion rejects new work fail-closed.
  Staging is wiped on startup (crash recovery), expires idle operations by TTL,
  and `finish_success` purges chunks referenced only by the imported closure
  (remaining bytes return to zero unless another pending operation shares
  them). It is not a capability or retention surface.
- **Tier 1b — optional bounded peer-cache role (`[cache.peer]`, capability
  `cache.peer`).** Default off, explicit `namespaces`, namespace-isolated
  content-addressed raw chunks and manifest metadata under
  `<cache>/peer-cache`, hard `max_bytes`/`max_disk_percent` quota checked
  before writes, bounded `max_manifests`, deterministic manifest-level
  `lru`/`fifo` eviction, entry TTL, configured concurrency/request-rate/
  bandwidth caps (peer grants carry concurrency and bandwidth, while
  `[cache.peer]`/`[store.serve]` request-rate caps also apply) and **no
  pins**. Content is admitted only through manifest-authorized
  prefetch/admission (hash/length verified on write and read); reads hold
  active-read counts so eviction never unlinks a chunk under a reader;
  corrupt files are quarantined and counted; startup/crash/temp recovery
  verifies on-disk state; serving prefers Tier 2/Tier 0 first and removes
  duplicate Tier 1b copies when a path is locally present or imported.
- **Tier 2 — retained namespace cache / object storage (ADR-072, ADR-074).**
  A cache node enables `[cache] enabled = true` and `cache.serve`; it retains
  manifests/chunks/variants, pins/leases, quotas, closure-aware GC, signing,
  HTTP frontend, build-through and optional S3-compatible objects. Only Tier 2
  (or explicit local Nix roots) provides retention guarantees.
- **Upstream HTTP cache** — explicit `cache.upstream_http_caches` base URLs
  provide read-only narinfo/NAR read-through fallback with pinned trust checks
  and full hash/size/NAR verification; they are never discovered implicitly
  and are charged in configured order.

### 2. Serving resolution and authorization

- A cache-scope manifest/chunk request is authorized per **explicit** peer
  namespace grant (`[peers.<name>].namespaces`; empty is default-deny;
  capability tiers derive from `expected_capabilities`: `store.serve` → Tier
  0, `cache.peer` → Tier 1b, `cache.serve` → Tier 2). Core-scope requests use
  `[peers.<name>].store_serve` and published roots (ADR-084). Requests without
  a grant, in an unconfigured namespace/scope, or from an unconfigured peer
  fail closed with `Unauthorized`/`store.denied` and emit a denied event/
  metric/audit entry.
- Serving resolution order for a store path is deterministic: **Tier 2** (when
  `cache.serve` and manifest exists) → **Tier 0** (when `store.serve` allows
  the namespace/path and the path is in the local Nix store; also drops a
  duplicate Tier 1b copy) → **Tier 1b** (when allowed/cached) → miss
  (`cache.not_found`), with optional policy-gated build-through on a Tier 2
  miss carrying a derivation hint (ADR-074).
- Cache-scope chunk requests include the cache `scope` (namespace),
  `store_path` and the active `manifest_hash`; serving verifies the manifest
  hash matches the resolved entry. Chunks are returned by manifest index with
  content hash/length; a raw hash alone cannot address chunks (no hash-only
  oracle). Per-peer rate, concurrency and export caps plus configured
  bandwidth throttling apply, and all requests are bounded/backpressured.
- No mDNS, public DHT or implicit discovery is used. Peers must be explicitly
  configured with NodeId, Iroh endpoint ticket and grants; the handshake pins
  the expected peer NodeId and requires the shared `store-path-v1` protocol
  feature (cache scope).

### 3. Shared `store-path-v1` Iroh protocol (cache scope)

- The existing node Iroh endpoint and `nod-node/1` handshake carry the shared
  store-path messages (no new listener, no HTTP for nod peers):
  `StorePathManifestRequest {request_id, scope: {cache: {namespace}},
  store_path, deriver_hint?}` streams `StorePathManifestHeader` (including
  `manifest_hash`, optional cache `tier`) plus `StorePathManifestChunkPage`
  messages reconstructing the shared `StorePathManifest`; and
  `StorePathChunkRequest {request_id, scope, store_path, manifest_hash,
  chunks[]}` streams verified `StorePathChunkData {…, chunk_index,
  content_hash, raw_len, data_base64}` terminated by `StorePathChunkEnd
  {chunks_sent, bytes_sent}` or `OperationError`. Namespace remains an
  index/auth scope, not a signed manifest field. Chunk payloads are bounded
  and base64 encoded on the wire; validation binds scope/store path/manifest
  hash and checks hash/length.
- `IrohStorePathCacheClient` composes the shared `StorePathIrohClient` with
  cache scope, reuses the signed handshake/stream framing, rejects tickets
  whose NodeId differs from the configured grant, applies per-request
  timeouts and returns typed errors; the composite server routes cache scope
  to `CachePeerService`, which enforces authorization, concurrency/rate/
  bandwidth caps and verifies every emitted chunk against the manifest before
  sending. Core and cache share one wire/trust/auth framing.
- Stock Nix clients continue to use the opt-in HTTP frontend (ADR-072); peer
  serving over Iroh never requires or opens TCP.

### 4. Rollout-aware seeding and TTL-bound availability hints

- `CacheAvailabilityRecord {node_id, namespace, store_path?, manifest_hash,
  tier (Tier0/Tier1b/Tier2), expires_at, capacity_hint?, authoritative,
  rollout_wave?, previous_generation}` is advisory, namespace-scoped and
  fail-closed (expired at `now >= expires_at`). The in-memory table is bounded
  (`availability_max_entries`), prunes expired entries and evicts the
  soonest-expiring entry; ingestion clamps expiry to `availability_ttl_secs`
  from local time (clock-skew safety) and skips invalid/expired hints instead
  of failing a whole fetch.
- The coordinator worker (ADR-069) records hints only for online registered
  nodes, validates tenant/trust binding, clamps TTL to 3600 s, bounds the table,
  purges hints on offline presence/revocation/expiry and exposes
  `cache_availability` in its snapshot. Nodes read active hints read-only from
  the shared coordinator snapshot (`SnapshotCacheAvailabilityHints`); the
  snapshot adapter's publish is a no-op, and nodes never rewrite the
  coordinator snapshot. Availability hints never authorize requests: explicit
  config grants are still required and checked at request time, and unknown
  peers, expired/invalid hints and tier/namespace mismatches are ignored.
- **Wave preference:** when `[cache.seeding] wave_preference = true` and the
  local `rollout_wave` is set, authorized Tier 0 peers advertising an earlier
  wave are preferred over other sources. **Rollback:** with `rollback = true`,
  authorized Tier 0 peers marked `previous_generation` are preferred first;
  Tier 2/upstream remain the deterministic fallback when the previous
  generation was GC'd or unreachable. Per-peer assignment is bounded by
  `max_chunks_per_peer` per round and `max_parallel_chunks_per_peer` concurrent
  streams; peers at their concurrency cap are demoted behind available sources
  (still returned for backpressure). Nodes record local Tier 0 availability
  after successful import with `availability_ttl_secs` and call the bound hint
  port's best-effort publish; no fleet-wide inventory broadcast exists.

### 5. Multi-source fetch and source selection

- Fetching a path/closure checks the local Nix store first (verified present
  paths are skipped, reported as `local_store_skips`), resumes staged chunks
  from Tier 1, then resolves manifests/sources. Verified chunks available in a
  local namespace Tier 2 index are copied into staging first (recorded as a
  Tier 2 source with no node id, e.g. after local build-through) before remote
  sources are tried. Candidate sources are filtered by explicit authorization,
  tier enablement, expiry and quarantine blacklist.
- Deterministic source ordering: **preferred earlier-wave or
  previous-generation Tier 0** → other **Tier 0** → **Tier 1b** → **Tier 2** →
  **upstream HTTP** (configured order) → load-capped peers; ties break by
  node id/name/endpoint. Failed/corrupt/unauthorized/unreachable sources are
  quarantined for `quarantine_secs` and counted with safe fallback reason
  labels (`stale_hint`, `quarantined`, `unreachable`, `corrupt`,
  `unauthorized`, `load_capped`, `not_found`). Parallel chunk streams and
  source budget are bounded (`max_parallel_chunks`, `max_parallel_sources`,
  request timeout); per-source failures fall back to the next source.
- Manifest resolution verifies namespace/store-path binding, canonical manifest
  hash, node/manifest signature, Nix signatures/trust policy (incl. revocation)
  and closure completeness. Chunk fetch verifies every chunk hash/length into
  staging; assembly verifies NAR hash/size; Nix import verifies metadata/signatures/
  closure, adds a persistent GC root under `<cache>/gc-roots`, re-checks
  closure completeness, removes duplicate Tier 1b copies and purges staging
  chunks for the imported closure. Disk preflight runs before transfer/import.
  Per-path fetch locks prevent duplicate concurrent fetch work.
- `cache fetch` (`nod cache fetch`) is the catalog/CLI operation; it accepts a
  store path, optional `--deriver` hint, closure flag, namespace and approval
  id, and is policy/approval/audit/event/usage gated. `cache fetch --no-closure`
  still requires references to be present locally or fails incomplete closure.

### 6. Explicit prefetch

- `cache_prefetch` / `nod cache prefetch` is policy/approval/audit/event/usage
  gated and requires `[cache.prefetch] enabled = true` with explicit
  `namespaces`, at least one allowed target (`allow_store`, `allow_tier1b`) and
  a `max_paths` root-path bound. It never performs fleet-wide replication.
- Target `store` runs the fetch/import pipeline to warm a node's local Nix
  store; target `tier1b` resolves authorized manifests, fetches missing chunks
  through staging, admits them to the bounded Tier 1b cache and never imports
  the closure into `/nix/store`. Both report manifests/chunks/bytes/sources,
  evictions and staging bytes reclaimed; Tier 1b quota rejection fails closed.

### 7. Tiers and authorization invariants (testable)

- **T0-1 No duplication:** a verified local store path is served from Tier 0;
  no persistent chunk copy for that path is retained in Tier 1/1b on the same
  node (duplicate Tier 1b manifests/chunks are removed on serve/import).
- **T0-2 Deterministic reconstruction:** on-demand export + chunking with the
  manifest's versioned FastCDC parameters reproduces the manifest chunk map
  and hashes; NAR bytes match `nar_hash` (wrong params/mismatch fail
  `cache.tier0.parity`).
- **T0-3 GC safety:** each Tier 0 export holds a temporary GC-root lease for
  its duration, released on completion/cancel/error and cleaned on startup; if
  the path disappears/corrupts the request fails cleanly for fallback.
- **T1-1 Bounded staging:** staging never exceeds its hard byte or disk-percent
  quota; quota rejection is fail-closed and never corrupts an in-flight
  import; crash/startup and TTL cleanup remove scratch state.
- **T1-2 Cleanup after import:** after successful import, staging bytes for the
  imported closure return to zero (accounted in tests), except chunks still
  referenced by another pending operation.
- **T1b-1 Bounded, evictable, no pins:** Tier 1b enforces hard quota/manifest
  bounds, holds no pins, and eviction affects only availability/latency.
- **T1b-2 Active-read safety:** eviction never unlinks a chunk while an
  authorized read holds it; an unlinked-in-flight chunk is removed after the
  last reader releases it.
- **T2-1 Retention authority:** only Tier 2 (or explicit local Nix roots)
  guarantees retention; Tier 0/1/1b are best-effort.
- **AUTH-1 No hash oracle:** manifests/chunks require an authorized peer
  namespace grant and a manifest-binding request; knowing a hash is never
  sufficient access.
- **VER-1 Zero-trust bytes:** every received encoding/raw chunk hash, manifest
  signature, NAR hash, Nix signature/trust policy and closure completeness is
  verified before import/serve; corrupt sources are rejected and quarantined.
- **SCHED-1 Bounded work:** per-peer/per-node exports, streams, chunk requests,
  bandwidth, staging quota and queues are bounded with backpressure/timeouts.
- **OBS-1 Observability/audit:** tier decisions, source outcomes, fallbacks,
  evictions, GC-root failures, policy denials and admin changes emit typed
  metrics/events/usage and security-relevant audit entries with safe labels (no
  per-path/tenant high-cardinality metric labels or secrets).

### 8. Configuration, state and operations

- `[store.serve]`: core store-path serving policy `enabled`, `serve_paths`,
  `max_concurrent_exports` (1..=64, default 4), `max_requests_per_sec`
  (0 unlimited), `max_bandwidth_bytes_per_sec` (0 unlimited),
  `manifest_cache_entries` (1..=4096, default 256), optional absolute
  `temp_dir`; cache Tier 0 additionally requires `[cache] enabled = true`,
  peer namespace grants and `[cache.peer].allow_store_paths`.
- `[cache.stage]`, `[cache.fetch]`, `[cache.peer]` (now including cache-only
  `allow_store_paths`), `[cache.seeding]`, `[cache.prefetch]` are strict with
  safe defaults (see configuration reference); `peers.<name>` carries explicit
  `namespaces` (cache scope), `store_serve` (core scope), `max_concurrent_requests`
  and `max_bytes_per_sec`.
- State: local Nix store (Tier 0, authority by Nix GC/roots), ephemeral
  `<cache>/stage` (Tier 1), optional `<cache>/peer-cache` (Tier 1b),
  `<cache>/gc-roots` (persistent import roots), `<cache>/tier0-gc-root-leases`
  (temporary export leases), plus Tier 2 under `<cache>` (ADR-072); core
  store-path state lives under `<state>/shared/store` (ADR-084). Shared
  directories/files use `2770`/`0660`.
- `nod cache status` and `nod cache peers` expose tier0/staging/tier1b/seeding/
  source metrics, per-peer load/grants, availability hints and quota; events
  include `cache_tier0_exported`, `cache_tier0_failed`, `cache_stage_evicted`,
  `cache_peer_denied`, `cache_peer_cache_evicted`, `cache_peer_fallback`,
  `cache_fetch_completed`, `cache_prefetch_completed`; core serving/pull emits
  `store_path_*` events and `store_distribution` JSON metrics (ADR-084).
- Non-goals: full-mesh replication of fleet closures, persistent chunk caches
  on normal nodes, unbounded caches, DHT/public discovery, public relay
  dependency, inbound TCP for peer transport, SSH, and unauthorized or
  cross-tenant serving.

## Consequences

- Normal nodes keep zero extra persistent cache storage (Tier 0/1 only) while
  still serving their own store paths to authorized LAN/direct peers; a node
  that needs spare capacity opts into a hard-quota Tier 1b cache; fleet-wide
  retention stays on cache nodes or object storage.
- Earlier rollout waves and rollback generations become zero-storage Tier 0
  sources without new replication machinery; source selection is deterministic
  and bounded, and peer availability never grants access.
- Staging cleanup after import and no-pin Tier 1b eviction mean correctness
  never depends on peer availability or caches; Tier 2/upstream/build-through
  remain fallbacks.
- Peer caching benefits require nod nodes over Iroh; stock Nix sees only the
  opt-in HTTP frontend (ADR-072).
- Verification limits: tests cover direct Iroh and a local self-hosted relay,
  not WAN/public-relay or NAT-rebinding behavior; no public discovery is
  implemented.

## Rejected alternatives

- **Chunk cache on every node** — duplicates `/nix/store`, wastes disk and
  complicates GC; Tier 0 serves the local store on demand and Tier 1b is
  opt-in/bounded.
- **Pre-chunking every local store path** — doubles storage and GC work;
  on-demand export/chunking with bounded small manifest metadata is used.
- **Fleet-wide mirroring** — not required for correctness, creates unbounded
  disk usage; prefetch/delta warmup is explicit and bounded.
- **Public discovery/DHT or hash-only chunk providers** — privacy/security and
  hash-oracle risk; explicit trusted peers/grants and coordinator snapshot
  hints are used.
- **Tier 1b pins or unbounded caches** — turns a best-effort peer cache into a
  second retention store; pins/GC exist only in Tier 2.
- **HTTP as the nod peer transport** — adds an inbound listener/proxy
  bottleneck; peers use Iroh and stock Nix uses the explicit HTTP frontend.

## Implementation

`crates/nod-domain/src/cache/peer.rs`, `crates/nod-domain/src/cache/config.rs`,
`crates/nod-domain/src/ports/cache_peer.rs`,
`crates/nod-application/src/cache_peer/{mod,fetch,build_through}.rs`,
`crates/nod-infrastructure/src/cache/{staging,peer_cache,peer_directory,
iroh_peer,availability,upstream_http,nix_export,runtime}.rs`,
`crates/nod-infrastructure/src/node_protocol.rs`,
`crates/nod-protocol/src/messages.rs`, `crates/nod-coordinator/src/worker.rs`,
`modules/nixos/default.nix`, `src/commands/cache.rs`,
`crates/nod-infrastructure/tests/cache_peer_integration.rs`,
`crates/nod-testkit/tests/cache_peer_iroh.rs`,
`tests/nixos/{vm-cache-peer,vm-cache-rollout,vm-cache-fleet}.nix`. See
[cache-peer-serving-and-tiers.spec.md](../spec/cache-peer-serving-and-tiers.spec.md)
and [operations guide](../operations/cache.md).
