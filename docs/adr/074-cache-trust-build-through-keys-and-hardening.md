# ADR-074: Cache Trust, Build-Through, Key Lifecycle, Storage Hardening and Scrub

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-24
- **Deciders:** maintainers
- **Refines:** ADR-066 (artifacts and Nix store transfer), ADR-068 (remote trust, policy and audit), ADR-072 (cache engine), ADR-073 (cache tiers/peer serving), ADR-070 (verification and performance)
- **Related:** ADR-063 (capabilities), ADR-064 (identity), ADR-067 (SSH-free execution), ADR-069 (coordinator boundary), [cache-trust-build-through-and-keys.spec.md](../spec/cache-trust-build-through-and-keys.spec.md), [operations guide](../operations/cache.md), [cache-positioning.md](../architecture/cache-positioning.md)


> **Amended 2026-12-27 (ADR-084):** Nix signature/revocation/CA and manifest
> signature verification is shared with core store-path distribution through
> `nod-domain::store_path::manifest`/`trust` and `nod-infrastructure::store_path`
> adapters; cache manifests use the shared `StorePathManifest` format with a
> cache namespace external in index/auth scope. Core `[store.trust]` carries
> explicit revoked Nix keys; cache key lifecycle/revocation state,
> conflict/PoP/trusted_builders/allow_unsigned policy, signing re-sign-on-read,
> S3, scrub/repair and build-through remain cache policy/features. Cache trust
> shares strict CA validation: canonical `text:sha256:`/`fixed:sha256:`/
> `fixed:r:sha256:` bound to the store-path derivation, `fixed:r` NAR-hash
> binding, and verified raw-content digest proof for flat/text CA paths
> (`verify_nix_signatures_with_revoked_and_content`); when Nix signature
> verification is active, cache paths calling the no-content verifier fail
> flat/text CA paths closed.

## Context

A Nix binary cache is a trust boundary: it receives externally supplied NARs
and metadata, serves bytes to build/substitution pipelines and can trigger
builds on miss. Self-hosted operation needs default-deny trust and signature
verification, conflict/reproducibility protection, proof-of-possession against
metadata-only dedup abuse, a safe key-rotation/revocation lifecycle without
downtime, an opt-in path to build missing derivations on trusted builders,
optional S3-compatible object storage with honest consistency claims, and
integrity verification/repair that is policy-gated and observable. Core must
not become a hosted SaaS or depend on a cloud provider for tests.

## Decision

### 1. Namespace trust policy and Nix/module signatures

- Each namespace stores a strict `CacheTrustPolicy`:
  `trusted_nix_keys` (`<name>:<base64>` unique key names),
  `trusted_builders` (unique 64-hex node ids), `require_manifest_signature`
  and `require_nix_signatures` (both default true), `allow_unsigned` (default
  false), `conflict_policy` (`reject` default, `quarantine`,
  `allow_content_addressed`), `proof_of_possession` (`disabled` or
  `require_on_duplicate` default) and `require_closure_complete` (default true).
  Policy is stored in the namespace record; an optional `CacheTrustSourcePort`
  can supply a policy override (a hosted service can bind signed policy).
- Manifest node signatures use the shared `StorePathManifest` fields
  `serving_node_id`/`signature`: Ed25519 over canonical manifest JSON excluding
  `signature`; verification requires a signer and checks that the signer is in
  `trusted_builders` when that list is non-empty. Provenance
  `builder_node_id` is also checked against trusted builders. Nix signatures
  cover the canonical Nix store-path fingerprint and are verified against
  configured trusted Nix public keys; CA paths are exempt from the Nix
  signature requirement only under strict CA validation (canonical
  `text:sha256:`/`fixed:sha256:`/`fixed:r:sha256:` bound to the path
  derivation, `fixed:r` matching the NAR hash, and verified raw-content digest
  proof for flat/text paths; no-content verification fails flat/text closed).
  Malformed/unknown store paths, invalid references/CA fields, path traversal
  and incomplete closures are rejected.
- Unsigned content is accepted only under explicit `allow_unsigned` (development
  mode); `require_closure_complete = false` is the explicit escape hatch for
  serving partial closures. No untrusted path is silently served or imported.
- Revoked Nix key names/trusted keys are filtered from the effective trust set
  and cause fail-closed rejection (`cache` trust error) when they are the only
  signatures before serve/import/build-through.
- **Proof of possession:** streamed NAR uploads (HTTP PUT and native pushes)
  are verified in full by the server, which proves possession. For
  metadata-only/dedup registration (`push_manifest_only` with
  `PossessionProof {full_nar_verified, chunk_hashes}`), duplicate content
  requires `full_nar_verified` or at least one proved chunk hash when policy is
  `require_on_duplicate`; otherwise `cache.proof_of_possession` is returned.
  HTTP streaming uploads satisfy this naturally because the server hashes the
  full staged body before commit.
- **Conflict guard:** per namespace, a store path with a different NAR hash than
  the active manifest is never silently replaced. `reject` fails
  `cache.conflict` and records a conflict; `quarantine` records the conflict
  with the incoming manifest kept as non-active/quarantined storage;
  `allow_content_addressed` permits replacement only when the incoming path has
  a `ca` field (non-CA paths still reject). Conflicts emit
  `cache_conflict_rejected`, increment `conflicts` and are audited.
- **Provenance:** manifests record builder node id, builder label, derivation,
  inputs hash, build timestamp, source label and bounded non-secret metadata
  (<=16 entries; keys resembling secrets are rejected). Provenance and Nix
  signature sets are preserved and included in narinfo output.

### 2. Policy-gated build-through via `exec.build`

- `[cache.build_through]` is disabled by default and fail-closed: `enabled`
  requires non-empty `namespaces` and `builders`. Each
  `[[cache.build_through.builders]]` requires `node_id` (64-hex) and an explicit
  Iroh `endpoint` ticket, capabilities that must include `exec.build` and
  `store.serve` (default both), optional namespace subset (must be allowed by
  build-through namespaces), optional per-builder concurrency/rate/timeout
  limits. Global bounds: `max_concurrent_builds` (1..=64, default 2),
  `max_requests_per_sec` (0 unlimited), `timeout_secs` (default 600),
  `negative_cache_ttl_secs` (default 60),
  `negative_cache_max_entries` (1..=100000, default 256), `recursion_budget`
  (1..=256, default 32), explicit `allowed_derivers`/`allowed_store_paths`
  allowlists (empty = trust policy only), `min_free_bytes` disk preflight and
  `sign_outputs` (default true).
- Trigger: only on an authorized Tier 2 cache `cache.serve`/peer manifest miss
  or `cache.fetch` miss **carrying a derivation hint** (`cache fetch --deriver`
  or peer request metadata). The node selects the first configured builder
  permitted for the namespace, enforces allowlists, negative cache, in-flight
  recursion guard, global/per-builder rate and concurrency limits, timeout and
  disk preflight. There is no implicit local build and no unrequested build.
- Dispatch uses the existing `exec.build` capability contract over the existing
  Iroh node protocol (no SSH, no new transport): the builder must advertise the
  configured capabilities and return exactly the requested target/closure path.
  The cache node then fetches the builder's complete closure from the builder's
  authorized Tier 0 store view, verifies every manifest (manifest signature,
  signer/provenance equal to the trusted builder, trust policy, revocation,
  closure completeness within `recursion_budget`), every chunk/NAR hash,
  conflict policy and path allowlists, optionally signs outputs with active
  cache signing keys, and ingests through the same Tier 2 engine
  (quota/disk/conflict/trust apply).
- Build-through state requires Iroh transport + node keypair + outbound peer
  client; enabling it without them fails at runtime. Failures are bounded,
  negative-cached (TTL/size), audited, emitted
  (`cache_build_through_completed|rejected|failed`) and exposed in
  `CacheStatus.build_through` metrics/status; builder/output trust rejections
  increment `rejected_untrusted`/`rejected_malformed` and never cache bytes.
  Build-through never performs fleet-wide replication and does not introduce a
  new capability or transport.

### 3. Signing key lifecycle, rotation, re-sign-on-read and revocation

- `signing_key_paths` lists absolute Nix secret-key files (mode `0600`
  enforced; format `<name>:<base64>`; 64-byte libsodium/Ed25519 secret key;
  zeroized on drop; never serialized/logged). Keys load through the generic
  `CacheNixSignerPort` (file-backed default; a hosted deployment can bind
  KMS/HSM). `[cache.signing] primary_key` and `overlap_keys` select initial
  active keys; if unset, all loaded keys are active with the first primary.
  Config validation rejects duplicate/overlap-primary/missing keys.
- Public-only lifecycle state (version 1) is atomically persisted per namespace
  at `<cache>/keys/<namespace>.json` (`0660`, temp+fsync+rename, <=1 MiB):
  `primary_key`, `active_keys`, `retired_keys`, `revocations`
  (`key_name`, optional pinned `public_key`, `revoked_at`, `reason`). It is
  reloaded per request; private key bytes never enter state, reports, logs,
  events, audit or schemas.
- Catalog/CLI operations (read-only status; mutating actions
  policy/approval/audit/event gated): `cache_keys` (`nod cache keys status`),
  `cache_key_rotate` (`nod cache keys rotate --new-key ID`), `cache_key_retire`
  (`nod cache keys retire --key ID`) and `cache_key_revoke`
  (`nod cache keys revoke --key ID [--public-key KEY] [--reason WHY]`).
- **Rotation overlap:** rotate makes a loaded, non-revoked, non-retired key the
  new primary while keeping previous active keys signing; new narinfos carry
  all active signatures (primary first) so clients can trust old+new during
  overlap. Retire removes an active non-primary key from signing and adds it to
  `retired_keys`; primary cannot be retired (`cache.keys.primary`) and unknown/
  inactive keys fail (`cache.keys.unknown`/`not_active`). Revoke removes the key
  from active/retired (selecting a new primary if needed), records a consistent
  revocation (conflicting pinned public key fails `cache.keys.revoked_mismatch`;
  already-revoked is idempotent) and rejects future rotation
  (`cache.keys.revoked`).
- **Re-sign on read / retirement:** narinfo resolution re-signs with the
  ordered active key set while preserving non-revoked incoming/client
  signatures; retired/revoked server signatures are not re-emitted, so
  rewritten narinfos after retirement carry only remaining active keys.
  Revocation is fail-closed before HTTP serve, import, upstream trust check and
  build-through; a stored/upstream signature by a revoked key does not satisfy
  trust when no other valid non-revoked trusted signature exists and yields a
  revoked-signature error. Rotation/retirement/revocation emit events
  (`cache_keys_rotated`, `cache_keys_retired`, `cache_key_revoked`) and audit
  entries.

### 4. Optional S3-compatible object storage and consistency contract

- `[cache.storage] backend` is `local` (default) or `s3`. When `local`, all
  `[cache.storage.s3]` fields must remain at defaults (dead settings rejected);
  when `s3`, `endpoint` (http/https origin without path/query/fragment/userinfo)
  and `bucket` (3..=63 lowercase S3-safe) are required. Supported strict
  fields: `prefix` (relative safe segments), `region` (default `us-east-1`),
  `path_style`, exactly one credential reference mode — either absolute
  `access_key_id_file` + `secret_access_key_file` (mode `0600`, distinct) or
  `access_key_id_env` + `secret_access_key_env` (distinct env names; no inline
  secrets) — `timeout_secs` (1..=3600, default 30), `connect_timeout_secs`
  (1..=timeout, default 5), `max_retries` (0..=10, default 3),
  `retry_backoff_ms` (0..=60000, default 200), `multipart_threshold_bytes` and
  `multipart_part_size_bytes` (part >=5 MiB, threshold >= part, both <=5 GiB;
  defaults 8 MiB) and `read_your_writes` (default true).
- The same content-addressed keys live behind `CacheObjectBackend` with SigV4
  signing, redirects disabled, bundled webpki TLS roots, secret redaction and
  zeroization. Writes use conditional `If-None-Match: *`; ETags/sizes are
  verified on PUT/HEAD/multipart; retryable failures (408/429/5xx, transport,
  timeout) retry with bounded exponential backoff; multipart parts retry and
  abort on failure; `read_your_writes` confirms new objects with bounded HEAD
  visibility/ETag checks. Errors map to typed `cache.s3.unavailable`,
  `not_found`, `conditional`, `etag_mismatch`, `read_your_writes`,
  `invalid_request`, `invalid_response` (plus existing auth/timeout/IO codes)
  without leaking credentials. Multipart part size is bounded to 5 MiB..5 GiB
  and the multipart threshold to <=5 GiB.
- Local state keeps the rebuildable redb index, temporary/staging files and key
  state; immutable chunk/manifest/variant objects live in the bucket. A
  namespace index is designed for a **single writer** per namespace (the
  in-process namespace lock serializes local operations; shared storage
  deployments must enforce one writer per namespace) and is rebuildable with
  `cache rebuild-index`; no distributed lock, multi-writer S3 coordination or
  linearizability is claimed. Eventual consistency is bounded by optional
  read-your-writes HEAD confirmation and retry semantics.
- All object backends share one storage conformance suite (validation, put/
  get/hash/mismatch/range/list/delete/temp/NAR ingest/variant/integrity); the
  deterministic offline S3 test server (`nod-testkit`) covers conditional
  writes, pagination, range reads, multipart, fault injection and secret
  non-leakage. Real cloud S3 services are not contacted by tests; the S3
  backend is verified against the conformance server/integration suite only.

### 5. Scrub, repair, self-heal and bounded background schedule

- `cache_scrub` (`nod cache scrub`) is **read-only and non-destructive**: it
  verifies manifests (canonical hash, validation, manifest signature),
  manifest objects against index metadata, all chunk encodings (encoded hash/
  size, decode, raw hash/length), NAR reconstruction against `nar_hash`/`size`,
  cached variants (hash/size) and object/index consistency (orphan manifest
  objects and chunk objects not referenced by index/conflicts/protected pending
  uploads), reporting typed issues (`bad_manifest`, `bad_manifest_object`,
  `missing_chunk`, `chunk_verify`, `bad_variant`, `corrupt_nar`). It fails
  closed on findings, emits metrics (`scrub_runs`, `scrub_issues`), usage,
  `cache_scrub_completed` and audit; CLI exits non-zero when issues exist.
- `cache_repair` (`nod cache repair`, destructive; supports `--dry-run`) is
  policy/approval/audit/event/usage gated (dry-run bypasses destructive
  enforcement). It rewrites missing/corrupt manifest objects from the embedded
  index when canonical bytes verify, removes corrupt variants (regenerated
  lazily), deletes orphan manifest objects and isolated-pool orphan chunk
  objects, quarantines/deletes corrupt chunk encodings, and marks unrecoverable
  paths unavailable via delete + tombstone (`reason = scrub_repair`). It
  performs a final rescan, records `scrub_repairs`/`scrub_quarantined`/
  `bytes_reclaimed`, emits `cache_repair_completed` and audit, and returns
  `ok:false` if issues remain. Repair does not automatically refetch content;
  affected paths are refetched on demand from reachable peers/upstream, while
  Tier 1b has its own verify/rebuild hook.
- `[cache.scrub]` schedules a periodic daemon scrub (off by default): `enabled`,
  `interval_secs` (1..=2592000, default 86400), `verify_variants` (default
  true) and `auto_repair` (default false; runs repair after a scrub with
  findings using the system context). The schedule runs in the daemon cache
  runtime and stops on graceful shutdown.

### 6. Hardening, failure injection and verification boundaries

- Deterministic failure-injection tests cover object write failure leaving no
  orphan metadata/chunks, GC commit-before-delete deletion failure keeping
  committed metadata with repair-cleaned orphans, crash after chunks + manifest
  before commit recovering through TTL cleanup/repair, disk-full preflight and
  truncated NAR fail-closed, and key-state save failure preserving the previous
  state after restart.
- Property/model and seeded fuzz tests cover FastCDC determinism/reassembly/
  boundary shifts, canonical manifest encode/sign/tamper, narinfo parse/render/
  framing edges, NAR reconstruction/scan/variant parity, index rebuild,
  upload/GC/pin state machines and key parsing/zeroization, plus a seeded
  parser/index/HTTP framing harness that must not panic.
- Verification matrix: integration tests with real Nix stores, real Iroh
  direct/local-relay tests, VM checks `vm-cache`, `vm-cache-peer`,
  `vm-cache-rollout`, `vm-cache-build`, `vm-cache-fleet`, and ignored release
  benchmarks documented in `docs/performance/cache-benchmark.md`.
- **Explicit limits/deferrals:** cache TLS/mTLS is not built in (plain HTTP
  listener behind a reverse proxy); xz/bzip2 are not supported (`zstd`/`none`
  only); no cargo-fuzz workspace or long soak is part of the gate (a seeded
  fuzz harness and property tests are); no real cloud S3 tests; no multi-writer
  S3 coordination; no public discovery/DHT/mDNS; no SSH; Iroh is the only peer
  transport; no fleet-wide replication; no transparency/provenance log; no
  background rechunk/repack; no automatic background chunk re-fetch.

## Consequences

- Cache content cannot enter or leave a namespace without trust, signature,
  closure, conflict, proof-of-possession and quota checks; conflicts are
  recorded instead of silently overwriting content.
- Build-through is policy-gated, bounded, auditable and uses the existing
  `exec.build` capability over Iroh; misconfigured/untrusted builders fail
  closed without caching bytes.
- Signing keys rotate with overlap and re-sign-on-read without changing
  content; revocation fails closed for serve/import/upstream/build-through and
  private material never leaves configured files/ports.
- S3-compatible storage is an optional backend behind the same conformance
  contract with explicit single-writer/rebuild semantics; operators run repair
  with approval and observe scrub/repair outcomes.
- Deferred items above are documented as limits rather than implied
  capabilities.

## Rejected alternatives

- **Trusting uploaded hashes/sizes/signatures or merging conflicting NARs** —
  cache poisoning/reproducibility hazard; hashes are recomputed, signatures
  verified, conflicts quarantined/rejected.
- **Silent last-writer-wins for same store path** — destroys content-addressed
  semantics and hides non-reproducible builds; conflict guard is mandatory.
- **A separate build path for build-through (local implicit build or SSH)** —
  breaks capability routing/policy and SSH-free architecture; reuse
  `exec.build` over Iroh to explicit trusted builders.
- **Implicit key loading/rotation or deleting old keys** — risk of unplanned
  downtime/trust breakage; overlap rotation, explicit retirement/revocation and
  public-only lifecycle state are used.
- **Multi-writer S3 index or claiming linearizability** — no safe coordination
  primitive exists in scope; single-writer-per-namespace + rebuildable index
  is the honest contract.
- **Automatic destructive repair or unapproved scrub deletion** — data-loss
  hazard; scrub is read-only and repair is dry-run-able/approval-gated.
- **Hiding integrity failures or key failures in logs** — scrub/verify/import
  fail closed with typed errors, metrics/events and audit.

## Implementation

`crates/nod-domain/src/store_path/*`, `crates/nod-domain/src/cache/{keys,build_through,scrub,storage,model,config}.rs`,
`crates/nod-domain/src/ports/cache.rs`,
`crates/nod-application/src/{cache,cache_peer/build_through,operations/cache}.rs`,
`crates/nod-infrastructure/src/store_path/{nix,nar,chunking,gc_roots,staging}.rs`,
`crates/nod-infrastructure/src/cache/{signer,key_state,build_executor,
s3_backend,object_backend}.rs`,
`crates/nod-domain/src/cache/scrub.rs`, `crates/nod-testkit/src/{s3_server,
storage_conformance}.rs`, `crates/nod-testkit/tests/{storage_conformance,
s3_cache_integration}.rs`,
`crates/nod-infrastructure/tests/{cache_keys_integration,cache_failure_injection,
cache_properties,cache_fuzz_harness}.rs`,
`tests/nixos/{vm-cache,vm-cache-build,vm-cache-fleet}.nix`. See
[cache-trust-build-through-and-keys.spec.md](../spec/cache-trust-build-through-and-keys.spec.md),
[operations guide](../operations/cache.md) and
[verification matrix](../verification-matrix.md).
