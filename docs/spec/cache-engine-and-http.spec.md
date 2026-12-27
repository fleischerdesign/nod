# nod — Cache Engine and Nix HTTP Binary Cache Specification

> Gherkin feature specification for ADR-072
> (`../adr/072-cache-engine-chunks-index-and-nix-http.md`), amended by ADR-084
> (`../adr/084-store-path-distribution.md`). It defines the namespace-scoped
> cache engine, shared canonical `StorePathManifest`/narinfo, redb index schema
> v2, local storage, opt-in Nix HTTP binary-cache frontend, catalog/CLI
> surfaces and engine invariants. Peer tiers/fetch/rollout are in
> `cache-peer-serving-and-tiers.spec.md` (ADR-073); trust, build-through, key
> lifecycle, S3 storage and scrub/repair are in
> `cache-trust-build-through-and-keys.spec.md` (ADR-074). Scenarios are
> observable against domain/application services, infrastructure adapters and
> the CLI/MCP tests; no external network is required.

---

## Feature: Cache object model, chunking and canonical manifests

```gherkin
@cache @engine @adr-072
Feature: Cache content is addressed by verified chunks and canonical manifests

  Scenario: chunks use two-level BLAKE3 content addressing
    Given a raw chunk
    Then its content hash is BLAKE3-256 of the raw bytes
    And a stored encoding records codec (zstd or none), optional zstd level
      (1..=22), encoded_hash (BLAKE3 of encoded bytes), raw_len and encoded_len
    And one content hash may have multiple stored encodings
    And reading verifies encoded length/hash, decodes, then verifies raw
      length/hash

  Scenario: FastCDC v1 chunking is deterministic and versioned
    Given chunking parameters min/avg/max
    Then min >= 64, avg is a power of two, min <= avg <= max, max <= 1 MiB
    And defaults are min=64 KiB, avg=256 KiB, max=1 MiB
    And the shared FastCDC v1 module stores the identifier
      `fastcdc-v1:<min>/<avg>/<max>`
    And chunk_slice and streaming FastCdcReader produce identical chunks
    And concatenating chunks reproduces the input bytes exactly
    And changing parameters creates a new identifier without invalidating old
      manifests
    And no background rechunk/repack job is performed

  Scenario: manifests are the shared canonical signed StorePathManifest
    Given a cache manifest using shared StorePathManifest version 1
    Then it contains store_path, nar_hash/nar_size (Nix SHA-256), chunking id,
      ordered contiguous NarChunk descriptors (content_hash/offset/raw_len),
      sorted unique references, optional deriver/CA, unique-key Nix sigs,
      bounded non-secret StorePathProvenance, serving_node_id, optional
      Ed25519 signature and created_at
    And no namespace field exists in the signed manifest; namespace remains in
      the cache index/storage/authorization scope
    And chunk lengths sum to nar_size and each chunk respects the chunking
      max and configured limits
    And canonical bytes are deterministic and strict parsing rejects unknown
      fields and malformed paths/CA/Nix signatures; CA fields accept only
      canonical `text:sha256:`, `fixed:sha256:` or `fixed:r:sha256:` bound to
      the store-path derivation, with `fixed:r` NAR-hash equality and
      flat/text raw-content proof required before CA exemption
    And signing covers canonical JSON excluding only signature, and verification
      checks the signature against serving_node_id
    And manifest_hash is BLAKE3-256 of canonical manifest bytes including the
      signature

  Scenario: Nix narinfo and nix-cache-info are protocol-correct
    Then `nix-cache-info` renders StoreDir `/nix/store`, WantMassQuery `1`
      and configurable Priority (default 30) with MIME text/x-nix-cache-info
    And narinfo renders StorePath, URL, explicit Compression (zstd or none),
      FileHash/FileSize, NarHash/NarSize, References base names, Deriver
      (unknown-deriver when absent), multiple Sig lines and optional CA
    And parsing ignores unknown fields, rejects duplicate single-valued
      fields, rejects omitted/bzip2/xz Compression and validates hashes,
      sizes, paths and references
    And Nix store-path fingerprints and Ed25519 signatures are
      libsodium/Nix compatible

  Scenario: HTTP variants are seekable compressed NAR objects
    Given a manifest and its stored chunk records
    When a variant for (nar_hash, compression, level) is requested
    Then it is generated lazily under singleflight
    And it records file_hash/file_size, a contiguous raw-to-stored chunk map
      and URL `nar/<nix-base32 file_hash><.nar|.nar.zst>`
    And its compressed or uncompressed bytes verify against file_hash/size
    And it is cached with lower retention priority than base chunks
```

---

## Feature: Namespace model, quotas and limits

```gherkin
@cache @namespace @adr-072
Feature: Every cache object and operation is namespace-scoped and bounded

  Scenario: namespace identifiers and records validate
    Then a namespace is 1..=64 characters starting with a lowercase letter or
      digit and containing lowercase letters, digits, `.`, `_` or `-`
    And a namespace record stores chunk pool mode, quota, trust policy,
      default compression and compression level and creation time
    And an unknown namespace fails with `cache.namespace`
    And metadata is always namespace-isolated

  Scenario: chunk pools are isolated by default
    Then `chunk_pool = "isolated"` stores chunks under `ns-<namespace>`
    And `chunk_pool = "shared"` stores physical chunk objects under `shared`
      for opt-in cross-namespace dedup
    And shared objects still require authorized manifests/grants for access

  Scenario: quotas and limits fail closed
    Then quotas bound bytes, active manifests, distinct chunks and pins
      (defaults 10 GiB, 100000 manifests, 1000000 chunks, 10000 pins)
    And limits bound max_nar_bytes (8 GiB), max_chunk_bytes (1 MiB default),
      max_chunks (633102 default, aligned with max_manifest_bytes / minimum
      canonical chunk descriptor size), max_manifest_bytes (64 MiB),
      max_narinfo_bytes (1 MiB) and max_closure_paths (100000)
    And quota/limit violations are rejected before commit or write
    And chunking max must not exceed max_chunk_bytes

  Scenario: unnecessary content is rejected
    Then invalid store paths, path traversal, malformed NARs, duplicate/
      unsorted references, invalid CA fields, secrets in provenance and
      oversized bodies/documents are rejected
```

---

## Feature: Embedded redb index and transactional state

```gherkin
@cache @index @adr-072
Feature: Metadata is stored in an embedded ACID index and is rebuildable

  Scenario: index schema is strict and rebuildable
    Then `metadata.redb` uses schema version 2 and rejects v1/unknown versions
      with `cache.index_version` (purge/rebuild instead of migrate)
    And old v1 cache manifest objects are rejected by the shared strict
      StorePathManifest parser and are not migrated
    And it stores namespaces, manifests/store-path mappings, chunks/encodings,
      variants/URL mappings, upload transactions, pins, conflicts, tombstones
      and metrics
    And large chunk bytes are never stored in the index
    And `cache rebuild-index` recovers valid shared manifests/chunks from
      stored objects and counts/skips invalid ones

  Scenario: upload transaction state machine commits atomically
    Given a NAR upload into a namespace
    Then a Pending transaction reserves bytes with a TTL and quota check
    And NAR bytes are verified, chunked, encoded and stored before commit
    And the manifest is Staged, then namespace mapping/chunk metadata/conflict
      check/metrics are committed in one ACID transaction
    And duplicate identical path/content commit is idempotent
    And conflict/trust/signature/closure/limit failures abort and clean
      newly created chunks/manifest objects and reservations
    And expired/pending transactions are cleaned by TTL and startup cleanup
    And disk-space preflight and `ENOSPC` fail closed without partial import

  Scenario: pins and closure-aware GC respect leases and grace
    Given pins of kind manual, generation, rollout or desired_state (owner,
      path, closure flag, optional TTL)
    Then expired pins (now >= expires_at) do not protect content
    And GC marks pinned paths and their reference closures, protects chunks of
      active pending uploads and retains unpinned manifests newer than grace
    And GC returns a dry-run plan with retained reasons/pin ids/missing refs
    And executing GC commits metadata changes before physical deletion
      (commit-before-delete)
    And a physical deletion failure reports `cache.gc_cleanup` while metadata
      stays committed

  Scenario: export, delete and tombstones
    Then `cache export` writes a version 1 export document and manifest/chunk/
      variant objects to a destination directory
    And `cache delete` removes store paths or a whole namespace, records
      tombstones (id, namespace, path/manifest hash, reason, timestamp,
      correlation id) and physically deletes unreferenced objects
    And `cache rebuild-index --reset` resets entries before repopulating and
      reports invalid objects
```

---

## Feature: Local content-addressed storage, permissions and temp safety

```gherkin
@cache @storage @adr-072
Feature: Local cache storage is content-addressed, atomic and permissioned

  Scenario: local object layout uses validated hashes and namespaces
    Then chunk objects live under
      `chunks/<scope>/<2 hex>/<encoded_hash>.<codec-tag>`
    And manifest objects live under
      `manifests/ns-<namespace>/<2 hex>/<manifest_hash>.json`
    And variants live under `variants/ns-<namespace>/<nar-hash>/<stem>.variant`
      with `.variant.json` metadata
    And object keys reject empty/parent/unsafe segments and client file names
      are never path components

  Scenario: permissions, atomicity and cleanup
    Then shared cache directories use mode 2770 and files 0660
      (temp files start 0600 and are finalized to 0660)
    And writes use temporary files, fsync and atomic rename; object writes
      are idempotent on existing identical objects
    And `tmp/` holds temporary/export files cleaned on startup/shutdown and
      storage `staging/` is cleared by temp cleanup
    And reads verify object hashes on read; corrupt reads fail closed
    And local storage `available_bytes` feeds disk-space preflight

  Scenario: state layout
    Then the default cache root is `<state.shared>/cache` (or cache_dir)
    And it contains chunks/manifests/variants objects, metadata.redb,
      stage/ (Tier 1), optional peer-cache/ (Tier 1b), keys/<namespace>.json,
      gc-roots/ (persistent import roots), tier0-gc-root-leases/ (temporary
      export leases) and scratch tmp/ and staging/ (cleaned on startup)
    And with `[cache.storage] backend = "s3"` immutable objects live in the
      bucket while local state keeps index, staging/temp and key state
```

---

## Feature: Opt-in Nix HTTP binary-cache frontend

```gherkin
@cache @http @adr-072
Feature: Stock Nix clients can read and write the cache over explicit opt-in HTTP

  Scenario: listener is off by default and requires explicit config
    Given default node config
    Then `[cache.http] enabled` is false and no listener is opened
    When `cache.enabled = true` and `cache.http.enabled = true`
    Then `listen = "IP:port"` is required and validated as a socket address
    And the listener serves one configured namespace
    And it is the only inbound TCP listener nod can open (no nod transport)
    And TLS termination/mTLS are not built in and are expected at a reverse
      proxy

  Scenario: read protocol
    Then GET/HEAD `/nix-cache-info` returns StoreDir, WantMassQuery and
      Priority with `text/x-nix-cache-info` and cache headers
    And GET/HEAD `/<32-char-hash>.narinfo` returns canonical narinfo with
      `?compression=zstd|none` selecting/generating a variant
    And GET/HEAD `/nar/<file>` serves the variant with Content-Length,
      Accept-Ranges, ETag (FileHash), immutable Cache-Control, single-range
      Range -> 206 with Content-Range or 416, and 404 for unknown paths
    And HEAD returns headers without body and wrong methods return 405
    And non-named/admin/unknown routes return 404

  Scenario: read/write authentication
    Then `read_policy` is `public` or `authenticated` (default authenticated)
    And writes always require authentication
    And auth file is a mode-0600 JSON document `{version:1, credentials:[
      {name, kind:basic|bearer, secret_hash:"sha256:<64 hex>",
      namespaces:[...], permissions:[read|write]}]}` with strict fields
    And basic auth (stock netrc) and bearer tokens are scoped by namespace and
      permission; write implies read
    And daemon-issued agent tokens are accepted as bearer tokens when
      `allow_agent_tokens` is true (default true)
    And missing/invalid credentials return 401, wrong namespace/permission
      returns 403, and credentials/secrets never appear in logs/responses

  Scenario: write protocol commits atomically
    Given an authenticated writer and `PUT /nar/<file>` with a bounded body
    Then the body streams to a temporary staging file while SHA-256/size are
      computed
    And `PUT /<32-char-hash>.narinfo` verifies the store hash matches the URL,
      parses narinfo, matches staged FileHash/FileSize and NarHash/NarSize,
      and runs namespace push verification (NAR syntax/hash, trust/Nix
      signatures, closure completeness, conflict/PoP, server signing)
    And the commit is atomic and returns 200; an idempotent metadata retry for
      an identical existing path returns 200
    And PUT narinfo before NAR returns 409; hash mismatch/bad input returns
      400; conflict returns 409; untrusted/forbidden returns 403; unknown
      path/method returns 404/405; oversize body returns 413; quota returns
      507
    And staging files are cleaned by TTL, on shutdown and on startup

  Scenario: request bounds and failures
    Then body size, global rate, in-flight concurrency and staging TTL are
      bounded
    And rate-limit returns 429 with Retry-After, overload returns 503, and
      failures are sanitized with typed/mapped status codes
    And graceful shutdown stops accepting requests, waits for in-flight
      handlers and removes staging/temp files
```

---

## Feature: Cache catalog operations, CLI, config and capabilities

```gherkin
@cache @catalog @cli @adr-072
Feature: Cache operations are one catalog contract across CLI and MCP

  Scenario: cache catalog operations carry schemas and policy metadata
    Then catalog operations include cache_serve, cache_status, cache_push,
      cache_verify, cache_gc, cache_pin, cache_unpin, cache_export,
      cache_delete, cache_rebuild_index, cache_peers, cache_fetch,
      cache_prefetch, cache_keys, cache_key_rotate, cache_key_retire,
      cache_key_revoke, cache_scrub and cache_repair
    And each has an input schema, `Envelope<Output>` output schema, effect,
      scope (none), idempotency, open_world, streaming flags, MCP exposure
      and required node capabilities
    And read-only cache operations are cache_status, cache_verify, cache_peers,
      cache_keys and cache_scrub
    And destructive cache operations are cache_gc, cache_delete,
      cache_rebuild_index, cache_key_revoke and cache_repair
    And schemas are committed under docs/reference/schemas/ and checked by
      schema snapshots

  Scenario: CLI maps to catalog operations
    Then `nod cache status|push|verify|scrub|repair|gc|pin|unpin|export|delete|rebuild-index|peers|fetch|prefetch|keys|serve`
      leaves delegate to their catalog operation (already-enforced) rather
      than a separate cli_cache policy capability
    And `nod cache keys [status]|rotate --new-key ID|retire --key ID|revoke --key ID [--public-key KEY] [--reason WHY]`
      selects cache_keys/cache_key_rotate/cache_key_retire/cache_key_revoke
    And `nod cache push` pushes into the local namespace cache and requires
      `--path` (repeatable) while `nod store push` remains the separate
      ADR-019 host-closure push to an external `--cache URI`

  Scenario: operation inputs/outputs are bounded
    Then cache_push requires non-empty paths; cache_unpin requires id, path or
      owner; cache_status/report structs include quota, manifests/chunks/
      variants/pins/uploads/conflicts/metrics and tier1b/staging/seeding/
      build-through status
    And cache_verify reports ok/manifests_checked/chunks_checked/
      variants_checked/issues
    And cache_gc reports plan/executed/counts/bytes_reclaimed; cache_delete
      reports paths/tombstones/counts; cache_rebuild_index reports recovered/
      invalid/reset counts; cache_export reports counts/bytes
    And cache_keys report exposes public keys, active/retired/revoked state
      and never secret material

  Scenario: strict configuration
    Then `[cache]` has enabled(false), namespace(default), cache_dir,
      chunk_pool(isolated|shared), compression(zstd|none),
      compression_level(1..=22, unset with none), default_compression,
      upload_txn_ttl_secs(3600), gc_grace_secs(86400), chunking,
      quota, limits, trust, http, stage, fetch, peer, seeding, prefetch,
      signing_key_paths, signing, build_through, upstream_http_caches,
      storage, scrub
    And `[cache.stage]`, `[cache.fetch]`, `[cache.peer]` (including
      cache-only `allow_store_paths`), `[cache.seeding]`, `[cache.prefetch]`,
      `[cache.build_through]`, `[cache.storage]`/`[cache.storage.s3]`,
      `[cache.scrub]`, `[cache.signing]` and `[peers.<name>]` are strict;
      core `[store.serve]` lives under `[store]` (ADR-084)
    And unknown fields/aliases are rejected; the NixOS module mirrors the
      options and generated schema
    And capability ids include cache.serve/status/push/verify/gc/pin/unpin/
      export/delete/rebuild/fetch/peers/peer/prefetch/keys/scrub/repair and
      store.serve

  Scenario: governance and observability
    Then every cache operation is policy-authorized; destructive/mutating
      operations enforce approvals where policy requires them (GC/repair
      dry-run is non-destructive)
    And cache audit entries use operation `cache`; typed cache events include
      cache_upload_committed, cache_conflict_rejected, cache_gc_finished,
      cache_pin_changed, cache_data_deleted, cache_scrub_completed and
      cache_repair_completed (tier/peer/build-through/key events are in the
      other cache specifications)
    And usage events report namespace, operation, bytes/requests/dedup/GC and
      correlation ids
    And secrets never appear in schemas, reports, logs, events, audit or
      metrics
```

---

## Feature: Engine invariants, failure modes and limits

```gherkin
@cache @invariants @adr-072
Feature: Cache engine invariants hold under failures and hostile input

  Scenario: engine invariants
    Then I1: stored encoding/raw chunk hashes, NAR hash/size and manifest
      canonical hash verify before serve/import and NAR reconstruction is
      byte-identical
    And I2: closure completeness is enforced per policy and on import
    And I3: namespace trust/signature/revocation policy is enforced
    And I4: same-path different-NAR uploads are never silently accepted
      (reject/quarantine/CA-only replace), and conflicts are recorded
    And I5: GC never deletes pinned/leased/pending content and deletes
      metadata before physical objects
    And I6: metadata is namespace-isolated; shared pools remain
      authorization-gated
    And I7: duplicate push/commit is idempotent and partial work resumes
    And I8: limits/quotas/queues/buffers/timeouts/disk preflight are bounded
    And I9: state changes are audited/observable without secret or
      high-cardinality labels
    And I10: narinfo/nix-cache-info/HTTP behavior is accepted by real Nix
      clients and never trusts client hashes

  Scenario: crash consistency and failure injection
    Then temp+fsync+rename, redb ACID commits, upload TTL cleanup,
      commit-before-delete GC, startup/temp cleanup and index rebuild recover
      from crash-stop/partial writes
    And disk full/ENOSPC/truncated NAR/quota exhaustion fail closed without
      partial import or leaked metadata
    And object-write failure aborts upload with no orphan metadata/chunks;
      GC deletion failure leaves committed metadata and repair cleans orphans;
      crash before commit recovers via TTL cleanup + repair

  Scenario: explicit limits and deferrals
    Then only zstd and none compression are supported (no xz/bzip2)
    And the HTTP frontend is plain HTTP; TLS/mTLS termination is a reverse
      proxy concern
    And no SaaS/billing/UI/tenant provisioning is in core
    And no mandatory external DB is used; redb index is the embedded default
    And there is no background rechunk/repack, transparency log or
      automatic fleet-wide replication
```

See also:
- [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md)
- [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)
- [configuration reference](../reference/configuration.md)
- [operations guide](../operations/cache.md)
