# nod — Cache Trust, Build-Through, Signing Keys, Storage Hardening and Scrub Specification

> Gherkin feature specification for ADR-074
> (`../adr/074-cache-trust-build-through-keys-and-hardening.md`), amended by
> ADR-084 (`../adr/084-store-path-distribution.md`). It defines namespace
> trust/signature/conflict/proof-of-possession policy with shared Nix
> signature/revocation/manifest verification, policy-gated build-through via
> `exec.build`, signing-key rotation/revocation, optional S3-compatible object
> storage, scrub/repair and hardening verification. Engine/HTTP and peer tiers
> are in ADR-072/073 specifications.

---

## Feature: Namespace trust, signatures and conflict guard

```gherkin
@cache @trust @adr-074
Feature: Cache content is only accepted and served under namespace trust policy

  Scenario: trust policy defaults and validation
    Then `[cache.trust]` has trusted_nix_keys (unique `name:base64`),
      trusted_builders (unique 64-hex node ids), require_manifest_signature
      (true), require_nix_signatures (true), allow_unsigned (false),
      conflict_policy (`reject` default, `quarantine`,
      `allow_content_addressed`), proof_of_possession (`require_on_duplicate`
      default, `disabled`) and require_closure_complete (true)
    And invalid keys/builders/policies fail at config load
    And an optional trust-source port may override the stored namespace trust
      policy (hosted/signed policy)

  Scenario: manifest and Nix signature verification
    Then cache manifests are shared StorePathManifest v1 (namespace external)
      and a required manifest signature verifies Ed25519 over canonical manifest
      JSON excluding signature and matches serving_node_id
    And trusted_builders (when non-empty) must contain serving_node_id and
      provenance.builder_node_id
    And non-CA Nix paths require a valid Nix store-path fingerprint signature
      by a trusted Nix public key verified through the shared store-path trust
      verifier
    And CA paths are exempt only under strict CA validation: canonical
      `text:sha256:`, `fixed:sha256:` or `fixed:r:sha256:` bound to the
      store-path derivation, `fixed:r` equal to the NAR hash, and flat/text
      paths requiring a verified raw-content digest before exemption; the
      content-proof API exists, while cache paths calling the no-content
      verifier fail flat/text CA paths closed when Nix signature verification
      is active
    And unsigned content is accepted only with explicit allow_unsigned
    And revoked key names/trusted keys from namespace key state are excluded
      through shared verification and fail closed (`cache.trust.nix`) when
      they are the only signatures before serve/import/upstream/build-through
    And incomplete closures fail when require_closure_complete is true
      (`cache.closure`)
    And manifest provenance metadata is <=16 entries, <=512 chars/control-free
      and rejects secret-like keys

  Scenario: conflict guard
    Given a namespace with an active manifest for a store path
    When a different NAR hash is uploaded for the same non-CA path
    Then `reject` returns `cache.conflict` and records the conflict
    And `quarantine` records the conflict with the incoming manifest kept
      non-active/quarantined
    And `allow_content_addressed` replaces only when the incoming path has a
      `ca` field; non-CA conflicts still reject
    And every conflict records existing/incoming hashes/manifests, actor,
      correlation id, timestamp, increments conflict metrics and emits
      cache_conflict_rejected
    And the existing active manifest is never silently overwritten

  Scenario: proof of possession
    Then full streamed NAR uploads verify hashes/sizes server-side and prove
      possession
    And metadata-only duplicate registration requires a PossessionProof with
      full_nar_verified or non-empty proved chunk_hashes under
      require_on_duplicate
    And missing proof fails `cache.proof_of_possession`; disabled policy
      accepts metadata-only dedup
```

---

## Feature: Policy-gated build-through

```gherkin
@cache @build-through @adr-074
Feature: Cache misses can build through a trusted exec.build builder safely

  Scenario: default-off strict configuration
    Then `[cache.build_through]` is disabled by default; enabled requires
      non-empty namespaces and builders
    And each builder has node_id, explicit Iroh endpoint, capabilities that
      must include `exec.build` and `store.serve` (default both), optional
      namespaces (subset of allowed), max_concurrent_builds(1..=64),
      max_requests_per_sec and timeout_secs
    And global defaults are max_concurrent_builds(2), max_requests_per_sec(0),
      timeout_secs(600), negative_cache_ttl_secs(60),
      negative_cache_max_entries(256), recursion_budget(32),
      allowed_derivers/allowed_store_paths empty, min_free_bytes(0),
      sign_outputs(true)
    And runtime requires Iroh transport, node keypair and outbound peer client
      when build-through is enabled

  Scenario: trigger and bounded dispatch
    Given an authorized Tier 2 cache.serve/peer manifest miss or cache.fetch
      miss carrying a deriver hint
    When build-through is enabled/allowed for the namespace
    Then allowlists (`allowed_store_paths`/`allowed_derivers`), negative
      cache, in-flight recursion guard, global/per-builder rate and
      concurrency limits, timeout and min_free_bytes preflight are checked
    And the first configured builder for the namespace is selected and must
      be in trusted_builders when that list is non-empty
    And the existing `exec.build` capability is invoked over Iroh to the
      trusted builder with the derivation/output and configured capabilities
    And the builder descriptor must advertise the configured capabilities and
      the result must match the requested target/closure path
    And no local implicit build, SSH transport or fleet-wide replication occurs

  Scenario: zero-trust verification and ingest
    Then the cache node fetches the builder's authorized Tier 0 closure and
      verifies each manifest signature, signer/provenance equal to the trusted
      builder, trust policy, revocation, closure completeness within
      recursion_budget, chunk/NAR hashes, path allowlists and conflict guard
    And disk/quota preflight applies before ingest
    And outputs are signed with active cache signing keys when sign_outputs is
      true and ingested through the same Tier 2 engine
    And failures are typed (`cache.build_through.policy|untrusted_builder|
      negative_cache|recursion|no_builder|disk_space|untrusted|malformed|
      unavailable`), negative-cached within TTL/size, audited and emitted via
      cache_build_through_completed/rejected/failed
    And CacheStatus.build_through exposes builders, limits, negative cache and
      metrics (builds/successes/failures/rejected_untrusted/rejected_malformed/
      timeouts/negative_hits/rate_limited/busy/disk_rejections/
      policy_rejections/manifests/chunks/bytes/latency_ms_total)
```

---

## Feature: Signing key lifecycle and revocation

```gherkin
@cache @keys @adr-074
Feature: Cache signing keys rotate with overlap, retire and revoke fail-closed

  Scenario: key loading and public-only state
    Then `signing_key_paths` are absolute Nix secret-key files (`name:base64`,
      64-byte Ed25519/libsodium secret) with mode 0600 enforced, zeroized on drop
      and never logged/serialized
    And keys load through the generic CacheNixSignerPort (file default, KMS/HSM
      possible)
    And `[cache.signing]` primary_key/overlap_keys select loaded keys; unset
      makes all loaded keys active with the first primary; invalid/duplicate/
      missing keys fail config
    And public-only lifecycle state is atomically stored at
      `<cache>/keys/<namespace>.json` (0660, version 1, <=1 MiB) with
      primary_key/active_keys/retired_keys/revocations; private material never
      enters it

  Scenario: operations and rotation overlap
    Then `cache_keys` (nod cache keys status), `cache_key_rotate`
      (`--new-key ID`), `cache_key_retire` (`--key ID`) and
      `cache_key_revoke` (`--key ID [--public-key KEY] [--reason WHY]`) are
      catalog/CLI operations with policy/approval/audit/event handling
    And rotate requires a loaded, non-revoked, non-retired key, makes it
      primary and keeps previous active keys signing (primary-first overlap)
    And retire requires an active non-primary key, removes it from signing and
      records it as retired; retiring the primary fails `cache.keys.primary`
    And unknown/inactive/revoked/retired key errors are typed
    And key status reports signer_available, primary/active/retired/revoked
      and loaded public keys only

  Scenario: re-sign-on-read, retirement and revocation
    Then narinfo resolution re-signs on read with active keys in primary-first
      order while preserving non-revoked incoming/client signatures
    And retired server signatures are not re-emitted on rewritten narinfos
    And revoke removes the key from active/retired, selects a new primary if
      needed, records revocation (optional public-key binding must match;
      conflicting pinned key fails `cache.keys.revoked_mismatch`; repeated
      revocation is idempotent) and rejects future rotation
    And revoked key ids/signatures fail closed before HTTP serve, import,
      upstream trust checks and build-through
    And rotation/retirement/revocation emit cache_keys_rotated/
      cache_keys_retired/cache_key_revoked and audit entries
```

---

## Feature: Optional S3-compatible object storage

```gherkin
@cache @storage @s3 @adr-074
Feature: Optional S3-compatible storage keeps honest single-writer consistency

  Scenario: strict backend configuration
    Then `[cache.storage] backend` is `local` (default) or `s3`
    And when backend is local all s3 fields must remain default
    And when backend is s3 `endpoint` (http/https origin without path/query/
      fragment/userinfo) and `bucket` (3..=63 lowercase S3-safe) are required
    And `prefix` is relative safe segments, `region` defaults us-east-1,
      `path_style` defaults false
    And exactly one credential mode is configured: absolute 0600 distinct
      access_key_id_file/secret_access_key_file or distinct
      access_key_id_env/secret_access_key_env; no inline secret fields exist
    And timeout_secs(1..=3600, default 30), connect_timeout_secs(1..=timeout,
      default 5), max_retries(0..=10, default 3), retry_backoff_ms(0..=60000,
      default 200), multipart_part_size_bytes(5 MiB..5 GiB, default 8 MiB),
      multipart_threshold_bytes(>=part, <=5 GiB, default 8 MiB) and
      read_your_writes(true) validate

  Scenario: object behavior and error mapping
    Then immutable chunk/manifest/variant objects use the same content-
      addressed keys behind the storage port
    And writes use conditional `If-None-Match: *`, verify ETag/size on PUT/
      HEAD/multipart, retry 408/429/5xx/transport/timeout with bounded backoff,
      retry/abort multipart parts, and optionally confirm read-your-writes via
      bounded HEAD checks
    And SigV4 signing, redirects disabled, bundled webpki TLS roots and
      redacted/zeroized credentials are used; credentials never leak into
      logs/schemas/events/audit
    And failures map to typed cache.s3.* (unavailable, not_found, conditional,
      etag_mismatch, read_your_writes, invalid_request, invalid_response) and
      auth/timeout codes
    And local state keeps the rebuildable redb index, staging/temp and key
      state; objects live in the bucket

  Scenario: consistency and conformance
    Then a namespace index is designed for a single writer per namespace
      (in-process lock locally; deployment invariant for shared storage) and
      rebuildable via `cache rebuild-index`; no distributed lock or
      multi-writer linearizability is claimed
    And local and S3 backends pass one shared storage conformance suite
      (put/get/hash/mismatch/range/list/delete/temp/NAR ingest/variant/
      integrity)
    And the deterministic offline S3 test server covers conditional writes,
      pagination, range reads, multipart, fault injection and secret
      non-leakage; integration covers push/verify/narinfo/variant/
      rebuild-index/fetch/HTTP serve
    And real cloud S3 services are not contacted by the test gate
```

---

## Feature: Scrub, repair and periodic schedule

```gherkin
@cache @scrub @repair @adr-074
Feature: Integrity is verified non-destructively and repaired only with policy

  Scenario: non-destructive scrub
    Given cache_scrub (nod cache scrub) for a namespace and optional paths
    Then it verifies manifests (canonical hash, validation, manifest signature),
      manifest objects, all chunk encodings/raw hashes, NAR reconstruction,
      cached variants and object/index orphans
    And it reports typed issues (bad_manifest, bad_manifest_object,
      missing_chunk, chunk_verify, bad_variant, corrupt_nar), orphan counts,
      checked counts and ok
    And it is read-only, fails closed on findings, emits metrics
      (scrub_runs/scrub_issues), usage, cache_scrub_completed and audit, and
      CLI exits non-zero when issues exist

  Scenario: approval-gated repair
    Given cache_repair (nod cache repair) with optional `--dry-run`
    Then dry-run reports planned rewrites/removals/quarantines/unavailable
      paths without mutating storage or index
    And execution requires destructive approval where policy requires it
    And repair rewrites missing/corrupt manifest objects from verified index
      bytes, removes corrupt variants (regenerated lazily), deletes orphan
      manifest objects and isolated-pool orphan chunks, quarantines/deletes
      corrupt chunk encodings and marks unrecoverable paths unavailable via
      delete+tombstone (`reason = scrub_repair`)
    And it rescans, records scrub_repairs/scrub_quarantined/bytes_reclaimed,
      emits cache_repair_completed, usage and audit, and returns ok only if
      no issues remain
    And repair does not automatically refetch; affected paths refetch from
      peers/upstream on demand, and Tier 1b has its own verify/rebuild hook

  Scenario: periodic schedule
    Then `[cache.scrub]` has enabled(false), interval_secs(1..=2592000,
      default 86400), verify_variants(true) and auto_repair(false)
    And when enabled, the daemon cache runtime runs scrub on the interval,
      optionally repairs findings when auto_repair is true, and stops on
      graceful shutdown
```

---

## Feature: Hardening, verification and explicit limits

```gherkin
@cache @hardening @adr-074
Feature: Cache behavior is proven with failure injection, properties and bounded checks

  Scenario: deterministic failure injection and properties
    Then tests cover object write failure/no orphans, GC commit-before-delete
      failure, crash-before-commit TTL cleanup/repair, disk-full/truncated NAR
      fail-closed and key-state save rollback
    And property/model tests cover FastCDC, canonical manifest sign/tamper,
      narinfo edges, NAR scan/reconstruction/variant parity, index rebuild,
      upload/GC/pin state machines and key parse/zeroize
    And a seeded parser/index/HTTP framing fuzz harness never panics
    And ignored release benchmarks document cold/warm push/pull, dedup,
      many small paths, closure fetch, concurrent clients, RSS, HTTP vs
      native and Iroh direct/relay Tier 0 fetch in
      `docs/performance/cache-benchmark.md`

  Scenario: explicit limits and deferrals
    Then cache TLS/mTLS termination is not built in; plain HTTP listener is
      expected behind a reverse proxy
    And only zstd/none compression is supported (no xz/bzip2)
    And there is no cargo-fuzz workspace or long soak in the normal gate
    And no real cloud S3 tests and no multi-writer S3 coordination are claimed
    And there is no public discovery/DHT/mDNS, no SSH, no inbound TCP for peer
      serving, no fleet-wide replication and no SaaS/billing/UI in core
    And no background rechunk/repack, transparency log or automatic
      background chunk refetch is implemented
```

See also:
- [cache-engine-and-http.spec.md](cache-engine-and-http.spec.md)
- [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md)
- [operations guide](../operations/cache.md)
- [cache positioning and limits](../architecture/cache-positioning.md)
