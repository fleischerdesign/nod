# nod — Cache Storage Tiers, Peer Serving and Rollout Seeding Specification

> Gherkin feature specification for ADR-073
> (`../adr/073-cache-tiers-peer-serving-and-rollout-seeding.md`), amended by
> ADR-084 (`../adr/084-store-path-distribution.md`). It defines storage tiers,
> Tier 0/1/1b/2 behavior, explicit peer authorization, the shared Iroh
> `store-path-v1` cache-scope protocol, availability hints, rollout-aware
> source selection, multi-source fetch and explicit prefetch. The cache
> engine/storage/HTTP and trust/key/build-through/hardening are in ADR-072/074
> specifications.

---

## Feature: Storage tiers, authority and invariants

```gherkin
@cache @tiers @adr-073
Feature: Cache storage is split into explicit bounded tiers

  Scenario: tier definitions
    Then Tier 0 serves verified paths from the local Nix store on demand with
      zero persistent chunk copies and temporary GC-root leases
    And Tier 1 is bounded ephemeral staging under `<cache>/stage` for
      in-flight/resumable chunks, purged after import
    And Tier 1b is an optional default-off hard-quota evictable peer cache
      under `<cache>/peer-cache` with no pins
    And Tier 2 is the retained namespace cache/object storage with pins/GC/
      quotas/signing/build-through
    And explicit upstream HTTP caches are read-only fallback sources, not
      discovered implicitly

  Scenario Outline: tier invariants
    Then `<invariant>` holds
    Examples:
      | invariant |
      | T0-1 no persistent duplication for local-store paths |
      | T0-2 deterministic export/chunking reproduces the manifest |
      | T0-3 export GC-root lease safety and cleanup |
      | T1-1 bounded staging quota and fail-closed rejection |
      | T1-2 staging bytes return to zero after import |
      | T1b-1 bounded/evictable/no-pins peer cache |
      | T1b-2 active-read-safe eviction |
      | T2-1 only Tier 2 or local Nix roots guarantee retention |
      | AUTH-1 no hash-only oracle; grants and manifest binding required |
      | VER-1 all received bytes/signatures/closure verified before import |
      | SCHED-1 bounded work, streams, bandwidth, queues and backpressure |
      | OBS-1 observable tier/source/eviction/policy outcomes |

  Scenario: threat and failure model
    Then unauthorized/cross-tenant peer probes are denied (AUTH-1) with no
      inventory leak and audit/metrics
    And corrupt/truncated/stalled peer bytes fail VER-1 and trigger
      retry/fallback/quarantine
    And tampered/missing local store paths are refused (never served
      unverified)
    And policy/identity revocation changes fail closed at request boundaries
    And peer availability is best-effort; correctness falls back to Tier 2/
      upstream/build-through without depending on peers
```

---

## Feature: Tier 0 on-demand serving and explicit peer grants

```gherkin
@cache @tier0 @adr-073
Feature: Authorized peers can serve local Nix store paths without duplicate storage

  Scenario: [store.serve] policy and grant gating
    Given `[cache] enabled = true`, capability `store.serve` and
      `[store.serve] enabled = true`
    And an explicit `[peers.<name>]` namespace grant and cache-only path
      allowlist `[cache.peer].allow_store_paths`
    When an authorized peer requests a cache-scope manifest/chunk for a local
      store path
    Then the path must be in an allowed namespace, match optional
      allow_store_paths (empty allows any valid local path in an authorized
      namespace), and be present in the local Nix store
    And an unknown peer, empty namespace grant, disallowed namespace/path or
      unconfigured capability fails closed with denied metrics/event/audit

  Scenario: deterministic on-demand export and manifest finalization
    Given a local store path present and verified in the Nix store
    When its manifest is required
    Then nod acquires a temporary GC-root lease under
      `<cache>/tier0-gc-root-leases`
    And exports the NAR once, verifies nar_hash/nar_size, chunks with FastCDC
      v1, validates the manifest, verifies Nix signatures/trust and signs with
      the node key
    And it caches bounded manifest metadata in memory (`manifest_cache_entries`)
      and retains no persistent chunks
    And cache Tier 0 chunk serving re-exports/scans the NAR using the
      manifest's versioned chunking and verifies chunk-map parity
      (`cache.tier0.parity`) and every chunk hash/length (core store-path
      serving uses the shared per-path export cache described in ADR-084)
    And cached metadata is dropped/refused if the local path NAR hash changed
    And the GC-root lease and temporary file are released on completion,
      cancel, error and startup cleanup

  Scenario: Tier 0 bounds and observability
    Then `max_concurrent_exports` (1..=64), configured request-rate caps
      (`[store.serve].max_requests_per_sec` combined with
      `[cache.peer].max_requests_per_sec`), `max_bandwidth_bytes_per_sec` and
      `manifest_cache_entries` (1..=4096) bound serving
    And temporary export files go under optional absolute `temp_dir` or
      storage tmp
    And serving records tier0 metrics (`tier0_exports`, served bytes/chunks,
      failures/denied, active exports, cached manifests, active leases) and
      events (`cache_tier0_exported`, `cache_tier0_failed`)
```

---

## Feature: Tier 1 bounded staging

```gherkin
@cache @staging @adr-073
Feature: Tier 1 stages chunks transiently with hard bounds and cleanup after import

  Scenario: quota, reservations and refcounting
    Given `[cache.stage]` configured with max_bytes, optional max_disk_percent
      (1..=90), ttl_secs, max_concurrent_transfers (1..=64) and
      cleanup_interval_secs
    When a fetch/pull acquires a staging operation for missing chunks
    Then it checks used + reserved + new bytes against the effective hard quota
      and rejects with `cache.stage.quota` before writes
    And already staged identical chunks are claimed/resumed and refcounted
      across concurrent operations
    And put_chunk verifies chunk hash/length and fails closed on quota/corruption

  Scenario: TTL, crash cleanup and cleanup after import
    Then staging startup clears previous scratch state (crash recovery)
    And periodic cleanup removes expired operations/chunks by TTL and emits
      cache_stage_evicted
    And failed/cancelled operations release reservations while partial chunks
      remain resumable until TTL
    And finish_success purges chunks referenced only by the imported closure
      and reports chunks/bytes reclaimed and remaining staged bytes
    And staging is namespace-scoped and internal (not a capability/retention
      tier; no pins)
```

---

## Feature: Tier 1b optional bounded peer cache

```gherkin
@cache @tier1b @adr-073
Feature: Optional bounded peer cache serves other nodes without importing

  Scenario: opt-in config and hard bounds
    Given `[cache.peer] enabled = true`, non-empty namespaces, capability
      `cache.peer` and Iroh transport
    Then max_bytes/max_disk_percent enforce a hard fail-closed quota before
      writes
    And max_manifests, ttl_secs, max_concurrent_requests, max_requests_per_sec
      and max_bytes_per_sec bound content and serving
    And eviction_policy is deterministic `lru` or `fifo` at manifest level
    And there is no pin API or pin retention; eviction affects only
      availability/latency

  Scenario: manifest-authorized verified admission and eviction safety
    Then content arrives only through authorized prefetch/admission with an
      admitted manifest
    And put_chunk/read verify BLAKE3 hash/length against the manifest and
      reject/quarantine corrupt files
    And quota pressure evicts deterministic victims until fit and fails
      `cache.peer_cache.quota` when size/manifest count cannot fit
    And active reads hold counts so eviction never unlinks chunks in use and
      orphan chunks are removed after the last reader releases
    And startup/crash/temp recovery verifies on-disk manifests/chunks and
      drops corrupt/orphan entries; export/clear/rebuild namespace hooks work
    And shared state permissions are 2770/0660 and namespaces are isolated

  Scenario: serving priority and duplicate removal
    Then serving resolves Tier 2 first, then local Tier 0 (removing any
      duplicate Tier 1b copy), then Tier 1b
    And Tier 1b serving requires explicit peer grants and records tier1b
      hits/misses/served metrics/evictions/corruptions
    And after successful import the client removes Tier 1b copies for the
      imported closure
```

---

## Feature: Iroh cache-peer protocol and authorization

```gherkin
@cache @protocol @adr-073
Feature: Peer serving uses the Iroh node protocol with explicit grants

  Scenario: protocol messages and feature negotiation
    Then cache scope requires the `store-path-v1` protocol feature
    And `StorePathManifestRequest {request_id, scope: {cache: {namespace}},
      store_path, optional expected_nar_hash, optional closure_binding,
      deriver_hint?}` streams `StorePathManifestHeader` plus
      `StorePathManifestChunkPage` messages reconstructing the shared
      `StorePathManifest` (namespace remains an index/auth scope, not a signed
      manifest field) with optional cache `tier`
    And `StorePathChunkRequest {request_id, scope, store_path, manifest_hash,
      chunks[]}` streams verified `StorePathChunkData` messages and terminates
      with `StorePathChunkEnd` or `OperationError`
    And chunk payloads/query sizes are bounded and base64 payload length matches
      raw_len
    And messages travel on the node Iroh endpoint (no new listener/HTTP/SSH)

  Scenario: authorization and fair serving
    Then serving resolves the requester NodeId against explicit configured
      peer grants for the namespace (default deny)
    And the client handshake pins the configured peer NodeId from the endpoint
      ticket and rejects mismatches
    And chunk requests require the active manifest hash for the resolved
      entry; knowing a raw hash is insufficient
    And per-peer concurrency/bandwidth caps (StorePeerGrant carries only
      concurrency and bandwidth), configured request-rate caps, export
      semaphore, stream timeouts and bandwidth throttle apply and failures
      return typed errors
```

---

## Feature: Rollout-aware seeding and availability hints

```gherkin
@cache @seeding @adr-073
Feature: Earlier waves and rollback generations seed later waves without new storage

  Scenario: availability records are TTL-bound and fail-closed
    Then a CacheAvailabilityRecord carries node_id, namespace, optional
      store_path, manifest_hash, tier (Tier0/Tier1b/Tier2), expires_at,
      optional capacity_hint, authoritative, optional rollout_wave and
      previous_generation
    And records expire at now >= expires_at
    And the bounded table prunes expired entries and evicts soonest-expiring
      entries at capacity (`availability_max_entries`)
    And ingestion clamps future expiry to availability_ttl_secs from local
      time and skips invalid/expired hints

  Scenario: coordinator hints and explicit grants
    Then coordinator worker snapshots expose `cache_availability` hints only
      for online registered nodes with valid tenant/trust binding, clamped TTL
      (<=3600 s), bounded size and purge on offline/revocation/expiry
    Then nodes read active hints read-only from the snapshot (publish is a
      no-op on the snapshot adapter) and never rewrite the coordinator snapshot
    And hints never authorize requests: explicit configured grants are checked
      at request time; unknown peers/expired hints/tier or namespace
      mismatches are ignored
    And no mDNS/public DHT/public discovery is used

  Scenario: wave preference and rollback
    Given `[cache.seeding]` with wave_preference (default true), local
      rollout_wave, rollback (default false), max_chunks_per_peer (default 64)
      and max_parallel_chunks_per_peer (default 4)
    Then earlier-wave authorized Tier 0 peers are preferred when local wave is
      greater than the peer hint wave
    And during rollback, authorized previous-generation Tier 0 peers are
      preferred first, with deterministic Tier 2/upstream fallback when absent
    And chunk assignment is bounded per peer/round and per-peer concurrency;
      load-capped peers are demoted behind available sources
    And wave seeding hits/misses, hit ratio basis points and safe fallback
      reasons are recorded

  Scenario: publishing after import
    Then after a successful import nod records a local Tier 0 availability
      record with availability_ttl_secs and calls the bound hint port's
      best-effort publish when publish_availability is true
    And no fleet-wide inventory broadcast is performed
```

---

## Feature: Multi-source fetch and source selection

```gherkin
@cache @fetch @adr-073
Feature: Fetching is deterministic, verified, resumable and fallback-safe

  Scenario: local skip and resume
    Given a requested store path and closure flag
    Then paths verified present locally (Nix store) are skipped and reported
      in local_store_skips/bytes_skipped_local
    And `--no-closure` requires references to be present locally or fails
      closure incomplete
    And staged chunks are resumed from Tier 1
    And verified chunks present in the local namespace Tier 2 index are staged
      first (recorded as a Tier 2 source with no node id) before remote fetch

  Scenario: deterministic source ordering and quarantine
    Then manifest lookup checks the local namespace index, then authorized
      candidates and upstream caches
    And source ordering prefers earlier-wave/previous-generation Tier 0,
      other Tier 0, Tier 1b, Tier 2, upstream HTTP (configured order), then
      load-capped peers
    And unauthorized/expired/quarantined sources are excluded
    And failures/corruption/timeouts/rate limits quarantine the source for
      quarantine_secs and emit fallback events/metrics with safe labels
    And fetch parallelism/timeouts are bounded by max_parallel_chunks,
      max_parallel_sources and request_timeout_secs and per-path locks prevent
      duplicate fetches

  Scenario: verify, import and retain
    Then every resolved manifest checks namespace/store-path binding, canonical
      hash, node/manifest signature, Nix signatures/trust/revocation and
      closure completeness
    And every chunk is verified into staging; NAR assembly verifies nar_hash/
      nar_size; Nix import verifies metadata/signatures/closure, adds a
      persistent GC root under gc-roots, re-verifies closure completeness,
      removes duplicate Tier 1b copies and purges staging chunks for the
      closure
    And disk preflight (required_import_space) runs before transfer/import
    And cache_fetch reports imported/skipped paths, chunks/bytes from
      staging/remote, per-source usage, gc_root and staging reclaimed bytes
    And cache_fetch is policy/approval/audit/event/usage gated and accepts
      optional deriver hint for Tier 2 build-through (ADR-074)
```

---

## Feature: Explicit policy-gated prefetch

```gherkin
@cache @prefetch @adr-073
Feature: Prefetch warms configured nodes or Tier 1b without fleet-wide replication

  Scenario: configuration and policy
    Given `[cache.prefetch]` enabled with namespaces and at least one of
      allow_store/allow_tier1b
    Then max_paths bounds root paths per request (1..=4096, default 256)
    And cache_prefetch requires capability cache.prefetch, non-empty valid
      store paths and policy/approval/audit/event/usage handling
    And disabled namespace/target fails `cache.prefetch.disabled` or
      `cache.prefetch.target`

  Scenario: store and Tier 1b targets
    Then target `store` runs the fetch/import pipeline to warm the local Nix
      store and reports imported paths
    And target `tier1b` requires the Tier 1b role/namespace enabled, resolves
      authorized manifests, fetches missing chunks via staging, admits chunks
      to Tier 1b and never imports into `/nix/store`
    And Tier 1b quota rejection fails closed and evicts deterministically as
      configured; staging is cleaned after admission
    And responses/events/metrics report manifests/chunks/bytes/sources/
      evictions/staging reclaimed
    And prefetch never performs fleet-wide replication
```

---

## Feature: Configuration, state and observability

```gherkin
@cache @config @adr-073
Feature: Tier, peer and prefetch configuration is strict and observable

  Scenario: strict config sections
    Then `[store.serve]` is core config: enabled(false), serve_paths,
      max_concurrent_exports(1..=64, default 4), max_requests_per_sec
      (0 unlimited), max_bandwidth_bytes_per_sec(0 unlimited),
      manifest_cache_entries(1..=4096, default 256), temp_dir; no namespaces
      or allow_store_paths fields exist there
    And `[cache.peer]` has enabled(false), max_bytes(1 GiB),
      max_disk_percent, namespaces, allow_store_paths (cache-only Tier 0
      allowlist), ttl_secs(86400), max_concurrent_requests(1..=64, default 8),
      max_requests_per_sec, max_bytes_per_sec, max_manifests(4096),
      eviction_policy(lru|fifo)
    And `[cache.stage]` has max_bytes(256 MiB), max_disk_percent(1..=90),
      ttl_secs(3600), max_concurrent_transfers(1..=64, default 4),
      cleanup_interval_secs(30)
    And `[cache.fetch]` has max_parallel_chunks(1..=64, default 8),
      max_parallel_sources(1..=16, default 2), availability_ttl_secs(300),
      availability_max_entries(1..=100000, default 1024),
      request_timeout_secs(30), quarantine_secs(60)
    And `[cache.seeding]` has wave_preference(true), rollout_wave, rollback,
      max_chunks_per_peer(1..=100000, default 64),
      max_parallel_chunks_per_peer(1..=64, default 4),
      publish_availability(true)
    And `[cache.prefetch]` has enabled(false), namespaces, allow_store,
      allow_tier1b, max_paths(1..=4096, default 256)
    And `[peers.<name>]` has node_id, endpoint, expected_capabilities,
      namespaces, store_serve (core grant), max_concurrent_requests(1..=256),
      max_bytes_per_sec
    And the NixOS module mirrors all options and enforces non-empty namespace/
      target assertions

  Scenario: state layout and permissions
    Then `<cache>/stage` (Tier 1), optional `<cache>/peer-cache` (Tier 1b),
      `<cache>/gc-roots` and `<cache>/tier0-gc-root-leases` are the cache tier/
      export state (shared Nix/GC/staging primitives underneath)
    And core store-path state lives separately under `<state>/shared/store`
    And shared directories/files use 2770/0660 and ephemeral/scratch content
      is cleaned on startup/shutdown/crash

  Scenario: CLI/status and events
    Then `nod cache status` and `nod cache peers` expose tier0/staging/tier1b/
      seeding/source metrics, availability hints, per-peer load/grants, quota
      and prefetch policy
    And `nod cache fetch` introduces syntax `--path PATH [--deriver DRV]
      [--no-closure] [--namespace NAME] [--approval-id ID] ...`
    And `nod cache prefetch` accepts repeatable `--path`, `--target
      store|tier1b`, `--no-closure`, namespace/approval/config flags
    And cache events include cache_tier0_exported/failed, cache_stage_evicted,
      cache_peer_denied, cache_peer_cache_evicted, cache_peer_fallback,
      cache_fetch_completed and cache_prefetch_completed

  Scenario: explicit limits and non-goals
    Then there is no fleet-wide closure replication, no persistent chunk cache
      on normal nodes by default, no unbounded cache, no pins in Tier 1b,
      no public discovery/DHT/mDNS, no public relay dependency, no inbound
      TCP for peer serving and no SSH
    And tests cover direct Iroh and local self-hosted relay only; WAN/public
      relay/NAT rebinding behavior is a documented deferral
```

See also:
- [cache-engine-and-http.spec.md](cache-engine-and-http.spec.md)
- [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)
- [operations guide](../operations/cache.md)
