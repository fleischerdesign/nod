# nod — Content-Addressed Artifacts, `iroh-blobs` and Nix Store Transfer Specification

> Gherkin feature specification for ADR-066
> (`../adr/066-artifacts-iroh-blobs-and-nix-store.md`): manifests, chunking/
> verification, trust policy, `iroh-blobs` serving/pull, Nix NAR export/import,
> store/cache capabilities and configuration. I10b1/I10b2 peer cache serving,
> rollout/prefetch and I10c build-through/storage/scrub hardening are covered
> below. Scenarios are observable
> against domain/application artifact services and integration tests with real
> Nix stores; real network is not required.

---

## Feature: Canonical signed manifests and trust

```gherkin
@artifacts @manifest @adr-066
Feature: Artifacts are described by canonical signed manifests

  Scenario: manifest describes content-addressed chunks
    Given an artifact with id, open kind, content hash/size and contiguous
      chunks
    When the manifest is validated
    Then chunks have BLAKE3-256 hashes/lengths/offsets summing to size_bytes
    And optional Nix metadata has validated store path/root/references/NAR/
      signatures and closure metadata
    And metadata entries are bounded (64 entries, 128-byte keys, 1024-byte
      values)
    And limits cap blob size, chunk bytes/size, chunks, closure paths and
      canonical manifest bytes

  Scenario: manifest signing and verification
    Given a serving node keypair
    When a manifest is signed
    Then the signature covers canonical JSON excluding the signature
    And verification requires the serving node id to match the signer
    And a missing/tampered signature fails with `SignatureInvalid`

  Scenario: trust policy on import/pull
    Then manifest signature is required when configured
    And the serving node must be in trusted_nodes (empty denies signed pulls)
    And non-content-addressed Nix paths require a signature by a trusted Nix
      public key when configured
    And content-addressed paths are exempt from Nix signature requirement
    And path traversal/invalid store paths/closure incompleteness are rejected
```

---

## Feature: `iroh-blobs` data plane and cache

```gherkin
@artifacts @blobs @adr-066
Feature: Artifacts move over iroh-blobs on the shared node endpoint and a local content-addressed cache

  Scenario: blobs protocol mounts without another listener
    Given artifacts are enabled and the node Iroh endpoint is running
    Then the endpoint advertises the `iroh-blobs` ALPN
    And the protocol handler serves from the local content-addressed cache
    And no additional network listener is opened

  Scenario: serving is default-deny and allowlisted
    Given a trusted peer node id
    When the peer requests an explicitly allowlisted manifest/chunk blob
    Then the request is permitted
    And a blob not on the allowlist, a non-blob range or an untrusted peer is
      aborted (`Permission`)
    And get_many requires every requested hash to be servable
    And push/observe are disabled
    And only explicitly exported/served artifacts, blobs and configured
      serve_store_paths are allowlisted

  Scenario: transfer resumes and verifies chunks
    Given a partial transfer in the filesystem store
    When the same hash is fetched again
    Then the transfer resumes from cached chunks
    And every chunk is BLAKE3 verified; a mismatch removes the chunk and fails
      with `artifact.hash_mismatch`
    And parallel pulls are bounded by `max_parallel_pulls` (1..=64)
    And cancellation/backpressure is honored at safe points/stations
```

---

## Feature: Nix store export/import and pull flow

```gherkin
@artifacts @nixstore @adr-066
Feature: Nix closures are exported, verified and imported into the local store

  Scenario: export produces NAR/registration metadata and a signed manifest
    Given a Nix store closure root
    When `export_store_path` runs
    Then the closure is queried with Nix path-info (`--sigs --recursive`)
    And a canonical Nix export stream/NAR metadata is written path by path
      without ARG_MAX overflow
    And the payload is chunked deterministically and stored in the cache
    And the manifest is signed/validated and indexed, with an explicit
      `publish` flag controlling the serving allowlist
    And Nix signatures and path metadata are preserved in the manifest

  Scenario: pull verifies and imports atomically
    Given a source descriptor and signed manifest or manifest hash
    When the artifact is pulled
    Then the operation journal deduplicates/returns recorded results
    And manifest/trust/signature/serving-node checks run before transfer
    And disk space preflight (`required_import_space`) runs before transfer/
      import and fails `artifact.disk_space` without partial import
    And only missing chunks are fetched in parallel and verified
    And the assembled payload's size/content hash are verified
    Then the Nix adapter verifies metadata/signatures/traversal/closure, runs
      `nix-store --import` (with `--store` when configured), checks closure
      completeness, adds a GC root, cleans temp files and reports success
    And store DB/permission/import failures map to artifact error codes
    And cancellation never interrupts mid-import and reports final state

  Scenario: optional HTTP cache source
    Given `artifacts.http_cache.base_url` (http/https) and optional timeout
    Then a read-only HTTP content-addressed source adapter is registered
    And `iroh-blobs` remains the primary data plane
    And a missing/unreachable/corrupt source fails typed and falls back only
      when another source is configured by the caller
```

---

## Feature: Store/cache capabilities and operations

```gherkin
@artifacts @capability @adr-066
Feature: store.pull, store.serve and cache.serve are catalog operations

  Scenario: store.pull pulls/verifies/imports an artifact
    Given the `store_pull` catalog operation
    Then it accepts source, optional transport, inline manifest or manifest
      hash, optional idempotency key and approval id
    And it is policy/approval gated, audited as operation `store`, emits
      progress events and is idempotent

  Scenario: store.serve exports explicit store paths for serving
    Given `store_serve` with explicit Nix store paths
    Then it rejects an empty path list or artifact_id with multiple paths
    And it exports/serves each closure with signed manifests and returns the
      exported artifacts and local source ticket
    And it is policy/approval gated and audited

  Scenario: cache.serve exposes cached artifacts/blob hashes
    Given `cache_serve` with explicit artifact ids or blob hashes
    Then it rejects an empty list
    And it verifies cached manifests/chunks exist, allowlists them and returns
      served artifacts/hashes and the local source ticket
    And it is policy/approval gated and audited

  Scenario: artifacts configuration
    Then `[artifacts]` defaults disabled with bounded limits, signature/trust
      defaults, trusted nodes/Nix public keys, explicit serve_store_paths and
      optional http_cache
    And cache_dir defaults to `<state.root>/shared/artifacts`
    And invalid bounds/trust entries/urls are rejected at config load
```

---

## Feature: Cache peer serving, staging and fetch (I10b1)

```gherkin
@artifacts @cache @adr-066
Feature: Authorized peers serve and fetch cache closures by tier

  Scenario: Tier 0 on-demand local-store serving
    Given `[store.serve]` is enabled with allowed namespaces and an explicit
      peer namespace grant under `[peers.<name>].namespaces`
    When an authorized peer requests a manifest or chunks for a local store path
    Then nod exports the path on demand under a temporary GC-root lease,
      verifies NAR hash/size, chunks deterministically with FastCDC v1 parity
      with upload scanning and returns bounded manifest metadata/chunks
    And no persistent chunk copy is retained for the Tier 0 path
    And unauthorized/denied peers, rate/concurrency/export/bandwidth limits
      and store corruption fail closed with typed errors/events/audit

  Scenario: Bounded Tier 1 staging
    Given `[cache.stage]` configures a hard byte/disk quota, TTL and
      concurrency limit
    When chunks are downloaded or resumed into `<cache>/stage`
    Then quota checks fail closed before writes, identical chunks are shared
      by reference count, startup/crash/TTL cleanup removes scratch state and
      successful import purges chunks referenced only by that closure
    And partial failed transfers remain resumable until TTL

  Scenario: Multi-source fetch and import
    Given explicit trusted peer and upstream HTTP cache configuration
    When a node fetches a store path/closure
    Then it skips verified local Nix store paths, resumes staged chunks,
      selects authorized Tier 0/Tier 2 peers then explicit upstream HTTP
      caches deterministically with bounded parallelism/timeouts and
      quarantines failed or corrupt sources
    And it verifies manifest signatures/trust, per-chunk hashes and final
      NAR/closure hashes, aligns per-source Tier 0 manifests, imports through
      Nix with a persistent GC root, records metrics/events/audit and leaves
      staging at zero after successful import

  Scenario: CLI, catalog and configuration
    Then `cache_peers`/`cache_fetch` are catalog/MCP operations with
      `nod cache peers`/`nod cache fetch` CLI surfaces and policy/approval
      classification
    And `[store.serve]`, `[cache.stage]`, `[cache.fetch]`, peer grant/cap
      fields and NixOS module options are strict and schema-snapshotted
```

```gherkin
@artifacts @cache @storage @scrub @adr-066
Feature: Optional S3-compatible object storage, scrub and cache hardening

  Scenario: optional S3-compatible object storage
    Given `[cache.storage] backend = "local"` (default) or `"s3"` with strict
      `[cache.storage.s3]` endpoint/bucket/prefix/region/path-style, file or
      environment credential references (no inline secrets), timeout/retry and
      multipart/read-your-writes bounds
    When the cache runtime opens its storage port
    Then chunk/manifest/variant objects live through the shared storage
      conformance contract with conditional `If-None-Match: *` writes,
      ETag/size verification, bounded retry/backoff, multipart part retry/abort
      and read-your-writes HEAD confirmation
    And failures map to typed `cache.s3.*`, auth or timeout errors without
      leaking credentials; local state keeps only rebuildable index, staging,
      temp and key state with single-writer-per-namespace semantics documented
    And `cache verify`, narinfo/variant generation, HTTP serving,
      `cache rebuild-index` and fetch work transparently over S3

  Scenario: scrub and repair
    Given `[cache.scrub]` optional periodic schedule (`enabled` false,
      `interval_secs`, `verify_variants`, `auto_repair`) and the
      `cache_scrub` (read-only) / `cache_repair` (destructive, approval-gated)
      catalog operations and CLI leaves
    When scrub scans manifests/chunks/variants/object-index consistency
    Then it is non-destructive, reports issues/metrics/events and fails closed
      on findings
    And repair can dry-run or execute manifest object rewrite from the
      embedded index, corrupt variant removal, corrupt chunk quarantining/
      deletion, isolated orphan cleanup and unavailable-path delete/tombstone,
      recording audit/usage/events without touching safe paths

  Scenario: failure injection, properties, fuzz and model checking
    Then deterministic tests cover write failure/no orphans, GC
      commit-before-delete failure, crash-before-commit TTL cleanup, disk-full/
      truncated NAR fail-closed and key-state rollback
    And deterministic property/model/fuzz tests cover FastCDC boundaries,
      manifest canonicalization/signing/tamper, narinfo edge cases, NAR
      reconstruction/verification parity, index rebuild, upload/GC/pin state
      machines, key parsing and seeded parser/HTTP framing without panics

  Scenario: multi-node fleet VM and benchmarks
    Then `vm-cache-fleet` verifies four offline VMs over real `/nix/store`
      and Iroh direct plus local self-hosted relay: prefetch, build-through,
      pins/GC, stock HTTP signatures, offline fallback and relay-only fetch
    And ignored benchmark harnesses record cold/warm push/pull, dedup ratio,
      many small paths, closure fetch, concurrent clients, RSS and HTTP vs
      native/Iroh methodology/numbers
    And cache TLS termination remains expected at a reverse proxy, xz/bzip2
      codecs and full Writer docs/soak/fuzz workspace remain future work
```
