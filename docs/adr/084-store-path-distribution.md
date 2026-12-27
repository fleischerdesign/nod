# ADR-084: Store-Path Distribution (`store-path-v1`), Shared with Cache and Used by GitOps/Build

- **Status:** Accepted
- **Date:** 2026-12-27
- **Deciders:** maintainers
- **Refines:** ADR-064 (node protocol and identity), ADR-065 (Iroh transport), ADR-067 (SSH-free execution and target lock), ADR-068 (remote trust, policy, approvals and authority), ADR-071 (evaluate once, realize once)
- **Related:** ADR-066 (generic opaque artifacts; amended), ADR-072/073/074 (cache engine/tiers/trust; amended), ADR-076/077/079 (GitOps plan, builder distribution and pull permits; amended), ADR-080/081/082/083 (distributed build; amended), [store-path-distribution.spec.md](../spec/store-path-distribution.spec.md), [artifacts-and-nix-store.spec.md](../spec/artifacts-and-nix-store.spec.md), [store-distribution.md](../operations/store-distribution.md), [store-path-benchmark.md](../performance/store-path-benchmark.md), [verification-matrix.md](../verification-matrix.md)

## Context

Whole-closure artifacts were the only Nix transfer mechanism before this
decision. `ArtifactService::export_store_path` exported the complete recursive
closure into one temporary file, chunked it into one signed artifact and
rejected payloads over `max_blob_bytes` (default 8 GiB); a real 20,767,750,120
byte closure therefore failed with `artifact size 20767750120 exceeds
8589934592 bytes`. A target with most paths already present still downloaded
the remaining artifact bytes for paths it did not have, the executor could not
pull the closure, and distributed build exported every input/output as a
closure artifact. The cache engine already had a proven per-path
FastCDC/BLAKE3 manifest, chunk, NAR-verification, GC-root lease, staging and
Iroh peer protocol, but it was cache-gated and duplicated with the artifact
plane. GitOps singles and pull permits, and distributed build outputs, all
depended on the artifact plane even though only opaque content (build graph
documents, non-Nix adapter payloads) actually needs blob semantics.

Moving Nix store paths requires path-level delta transfer, no total-closure
byte cap, shared trust and GC semantics, one wire/trust model across GitOps,
distributed build and cache, and operation with `[cache]` and `[artifacts]`
disabled (the default).

## Decision

### 1. Core store-path distribution is the only closure transfer mechanism

- **Capabilities:** `store.pull` and `store.serve` keep their ids and catalog
  operations (`store_pull`, `store_serve`, CLI `nod store pull|serve`), with
  path-level semantics and capability descriptor version `2`. They require
  Nix, network and the Iroh transport; neither artifacts nor cache is a
  precondition (`crates/nod-domain/src/capability.rs`).
- **Protocol feature:** the optional `nod-node/1` feature `store-path-v1`
  replaces `cache-peer-v1`. Store paths never use `iroh-blobs` or the artifact
  data plane. The shared `nod-node/1` signed handshake, NodeId identity,
  relays/TLS fallback and stream framing apply unchanged; no new ALPN,
  listener or public discovery is introduced.
- **Transfer unit:** a signed, paginated **closure graph** pins the closure;
  each store path has a signed **`StorePathManifest`** with a SHA-256 NAR
  hash/size, deterministic FastCDC v1 chunk list, references, Nix
  signatures/CA field and serving-node signature. Targets enumerate the
  closure, check their local store and request manifests/chunks only for
  **missing** paths. There is no whole-closure artifact and no closure-wide
  byte cap.
- **Config:** a strict core `[store]` section (`[store.serve]`,
  `[store.trust]`, `[store.limits]`, `[store.transfer]`, `[store.staging]`,
  `[store.cleanup]`) is independent of `[cache]` and `[artifacts]`. Peer
  serving authorization uses explicit `[peers.<name>].store_serve = true`
  grants; pulling trust uses `[store.trust].trusted_nodes`.

### 2. Domain model and invariants (`nod-domain::store_path`)

- `StorePathManifest` version 1: canonical JSON containing `store_path`,
  `nar_hash` (SHA-256 of the raw NAR), `nar_size`, versioned `chunking`
  (`fastcdc-v1:<min>/<avg>/<max>`), contiguous ordered chunks
  `{content_hash, offset, raw_len}`, sorted unique references, deriver,
  optional `ca` field, unique-key Nix `sigs`, bounded non-secret provenance,
  `serving_node_id`, optional Ed25519 `signature`, and `created_at`.
  Namespace is deliberately absent; it is an index/storage/authorization scope
  only. `manifest_hash()` is BLAKE3-256 of canonical manifest bytes.
- `StoreClosureEntry { path, references, deriver, nar_hash, nar_size, sigs,
  ca, content_addressed }`; `StoreClosureHeader`; signed, paginated
  `StoreClosurePage`; and `StoreClosureRef { root, closure_digest,
  source_node_id, source_ticket? }` used by GitOps, build evidence and pull
  permits.
- **Closure digest:** `BLAKE3(canonical_json({version: 1, root, entries:
  sorted_by_path([{path, references, deriver, nar_hash, nar_size, ca}])}))`.
  It is independent of pagination, source node, manifest timestamps,
  chunking/provenance and Nix signature rotation (Nix signatures are verified
  separately for trust/revocation). Content, references, NAR hash/size or CA
  changes change the digest.
- Dependency traversal uses a visited set and deterministic topological order
  (`Kahn` with SCC fallback for cycles); references are bounded, sorted and
  unique; final completeness is rechecked against the local Nix store.
- `StoreTrustPolicy`: `trusted_nodes` (empty denies all pulls),
  `trusted_nix_keys`, `revoked_nix_keys` (name or pinned name:key; revocation
  always wins over trust), `require_manifest_signature`,
  `require_nix_signatures` and `content_addressed_exempt`. Pages and manifests
  must be signed by the pinned source node; non-CA paths require a trusted,
  non-revoked Nix signature; CA paths are exempt only by policy; metadata must
  match the verified closure entry; chunk maps are valid and bounded.
- `StorePathLimits` (max chunk <=1 MiB, default 1 MiB; max chunks 16,000,000;
  max manifest 256 MiB; `max_nar_bytes` per-path guardrail default 0/unlimited;
  max closure paths 1,000,000; max references per path 100,000; page entries
  1024; chunk request entries 64), `StoreTransferLimits` (parallel paths 2,
  parallel chunks 8, sources 8, timeouts, quarantine 60 s, retry attempts 2),
  `StoreStagingLimits` (hard bytes and/or disk percent 50, min free 1 GiB, TTL,
  concurrent transfers) and `StoreCleanupLimits` (temp/lease/root TTLs).
- `StorePathError` maps every failure to a stable `store.*` code in
  `NodError::StorePath { code, detail }`; details are bounded and secret-free.

### 3. Protocol `store-path-v1`

Messages (strict canonical JSON, `deny_unknown_fields`, bounded/base64 chunk
data <=1 MiB raw):

1. `StoreClosurePageRequest { request_id, root, closure_digest?, offset,
   limit? }` → signed `StoreClosurePage` stream terminated by
   `OperationError`; pages are server-capped by `max_closure_page_entries`.
   A mismatched expected digest yields `store.closure.stale`.
2. `StorePathManifestRequest { request_id, scope: "core" | {"cache":
   {"namespace": ...}}, store_path, expected_nar_hash?, closure_binding?,
   deriver_hint? }` → `StorePathManifestHeader` (includes `manifest_hash`,
   `chunk_count`, optional cache `tier`) → zero or more
   `StorePathManifestChunkPage` → `OperationError` on failure. Core scope
   requires a published root/closure binding; cache scope uses cache namespace
   and tier policy. Manifest header + descriptor pages reconstruct and verify
   the canonical manifest/signature.
3. `StorePathChunkRequest { request_id, scope, store_path, manifest_hash,
   chunks[] }` (empty = all, <=64 indices) → verified
   `StorePathChunkData { ..., chunk_index, content_hash, raw_len, data_base64 }`
   stream terminated by `StorePathChunkEnd { request_id, chunks_sent,
   bytes_sent }` or `OperationError`.

Negotiation and rejection: the client handshake requires `capabilities-v1`
and `store-path-v1` plus a trust anchor matching the source NodeId; the ticket
NodeId must equal the pinned source NodeId (`store.trust.node`). The server
routes core and cache scopes through one composite handler; messages on a
session without `store-path-v1` fail typed (`store.unavailable.feature`),
unconfigured handlers fail `capability.unavailable`, and cache scope disabled
fails `store.denied`. Old `cache-peer-v1` and cache-specific wire messages are
removed; there is no fallback to whole-closure artifacts or legacy cache peer
messages. Mixed-version peers fail closed with a typed capability/feature
error before transfer.

### 4. Pull algorithm and serving algorithm

**Pull** (`StoreDistributionService::pull_closure`):

1. Validate request (`sources` 1..=max_sources ordered, deduplicated by first
   entry; valid root; optional closure digest; bounded idempotency key;
   approval/policy enforced by the catalog wrapper). An idempotency journal
   key `store_pull:<key>:<request-digest>` replays a completed report
   (`idempotent_replay=true`), rejects a different request with `store.conflict`,
   returns `store.busy` for a live duplicate, resumes a stale in-progress
   record, and replays recorded failure/cancellation outcomes.
2. Acquire a cross-process root `flock` (bounded wait; `store.busy`).
3. Select ordered sources deterministically against `trusted_nodes` and the
   bounded quarantine map; fetch and verify signed closure pages to a disk
   spool, validating sorted unique entries, offsets/counts, references and the
   streaming closure digest against the header and optional expected digest.
   A failed/corrupt/stale source is quarantined and the next trusted source is
   tried; no path is imported before the closure graph is verified.
4. Build a disk-backed dependency/delta plan: locally valid paths with matching
   NAR metadata are skipped; a local valid path with a different NAR hash fails
   `store.path.conflict` before transfer; invalid/missing paths are scheduled
   in deterministic dependency-ready order, independent ready paths run up to
   `max_parallel_paths`, and reference cycles use a sequential fallback group.
   Planning uses a JSONL entry spool + fixed-width index, disk-backed ready/
   dependency/edge state and external edge sorting, keeping memory bounded.
5. Disk/staging preflight checks `bytes_missing + staging_overhead` against
   available bytes and the staging quota before any download.
6. Per missing path, under a per-path lock and recheck: fetch the manifest
   stream with core closure binding and expected NAR hash from the active
   source (fallback source must present an identically signed deterministic
   content map, else `store.manifest.mismatch`); reconstruct/verify the
   manifest signature/source trust/metadata/Nix signatures; reuse staged
   chunks and request missing chunk indices in bounded parallel batches
   (`max_parallel_chunks`, `max_chunk_request_entries`); verify chunk
   hash/length; stage atomically with reservations/refcounts; reassemble the
   raw NAR, verify SHA-256/size and strict NAR syntax; import the single path
   with full manifest metadata through Nix under the path lock; hold a
   temporary import GC-root pin; release staging refs and temp files.
7. Verify final local closure completeness/metadata against the spool; register
   a persistent GC root (`roots/<sha256(root)>.root`), release temporary pins,
   and return `StorePullReport` (root, closure digest, last source node,
   paths total/missing/imported/already present, missing/downloaded bytes,
   chunks downloaded/reused, gc root, idempotent replay). Cancellation is
   cooperative between pages/chunks/paths and never interrupts an import;
   failures leave only complete valid store paths and retain verified staged
   chunks for TTL resume. Reports never include tickets or secrets.

**Serving** (`StoreDistributionService::serve_*` / `StorePathServePort`):

- Publication: `publish_closure(root, owner, ttl)` scans the local closure
  under a temporary root GC lease, computes the deterministic digest and
  registers `PublishedRoot { root, closure_digest, path_count,
  total_nar_bytes, owner, expires_at? }` atomically in `published.json` with a
  bounded membership index. `initialize()` cleans staging/temp/stale leases,
  drops invalid/expired/stale publications, and publishes static
  `[store.serve].serve_paths` (no expiry). Requests require a published root
  whose current local closure digest/count still match (`store.closure.stale`
  otherwise).
- Authorization: core scope requires `[store.serve].enabled`, the `store.serve`
  capability, an authenticated peer with `[peers.<name>].store_serve = true`,
  and a path inside a published closure binding (or membership index). No
  arbitrary path lookup or hash-only oracle. Per-peer concurrency/rate/
  bandwidth caps and global export semaphore/timeouts apply
  (`store.denied`/`store.busy`/`store.rate_limited`).
- Closure pages are signed by the local node key and re-validate the published
  digest/counts. Manifest streams acquire a temporary export GC-root lease,
  check `expected_nar_hash` (`store.manifest.stale`), build/reuse a bounded
  signed manifest cache entry, and stream header + descriptor pages; cached
  entries are invalidated when local metadata changes. Chunk streams export
  the NAR once to a temporary file, verify hash/size, serve requested indices
  in order with per-chunk hash/length verification and bandwidth throttling,
  and release temp files/leases/permits on close/error. Serving never stores
  durable chunks for core scope.
- `store_serve` catalog/CLI publishes explicit roots and returns
  `StoreServeOutput { roots: [ServedStoreClosure { root, closure_digest,
  path_count, total_nar_bytes, signer_node_id }], source_ticket? }`. The
  one-shot CLI `nod store serve --root ...` registers the publication in
  shared state and prints the source ticket when its Iroh endpoint starts; a
  running daemon reloads `published.json` at startup and serves it. The
  `store.serve` capability operation is the way to publish into a running
  daemon through capability routing.

### 5. State layout, GC, locks, staging, cleanup and configuration

State root defaults to `<state.root>/shared/store` (optional absolute
`[store].state_dir`), using shared `2770`/`0660` permissions:

```
staging/chunks/<scope>/<2 hex>/<blake3>   verified raw chunks (content-addressed, refcounted)
staging/ops/<op-id>.json                 persistent operation reservations/refs
staging/tmp/                             NAR assembly/export/closure spool temp
tmp/                                     short-lived request temp (export/assembly)
leases/                                  temporary export/import GC-root links
roots/                                   persistent import GC-root links
locks/root-<sha256(root)>.lock            same-root pull serialization
locks/path-<sha256(path)>.lock            per-path check/import serialization
published.json                           published root registrations
```

- Core staging is persistent across restart: verified chunks are retained for
  TTL resume, temp files and orphan operation records are cleaned, corrupt
  chunks are discarded on verification/read, hard quota/percent/min-free
  bounds fail closed and reservations/refcounts prevent quota bypass.
- Cross-process `flock` locks retry to a bounded timeout (`store.busy`) and
  release on crash; no nested path locks. Startup removes temp files and stale
  temporary GC-root leases without active operations while keeping persistent
  `roots/`; serving also purges expired/stale publications.
- `[store]` strict config: `nix_store_root`, `state_dir`; `[store.serve]`
  `enabled`, `serve_paths`, `max_concurrent_exports` (1..=64, default 4),
  `max_requests_per_sec`, `max_bandwidth_bytes_per_sec`,
  `manifest_cache_entries` (1..=4096, default 256), optional absolute
  `temp_dir`; `[store.trust]`; `[store.limits]`; `[store.transfer]`;
  `[store.staging]`; `[store.cleanup]`. `[peers.<name>].store_serve` grants
  core serving; `max_concurrent_requests` (1..=256) and `max_bytes_per_sec`
  cap peer store/cache serving. Removed fields are rejected by strict TOML:
  `[artifacts].nix_store_root`, `max_closure_paths`,
  `require_nix_signatures`, `trusted_nix_public_keys`, `serve_store_paths`,
  `[store.serve].namespaces`, `[store.serve].allow_store_paths`. Cache retain
  only `[cache.peer].allow_store_paths` and cache policy.
- Catalog operations `store_pull` / `store_serve` remain policy/approval/audit
  gated, streaming (`operation_progress` + typed progress), audited as
  `AuditOperation::store()`, and emit `store_path_*` events and JSON
  `RuntimeMetrics.store_distribution` counters/gauges (`pulls_*`, paths,
  bytes, chunks, served requests/bytes, denied, publications, quarantines,
  fallbacks, staging bytes, active exports). Labels are bounded (path hashes,
  never tickets/secrets).

### 6. Trust, security and threat model

- Source identity is pinned twice: the ticket's NodeId must match the
  expected `StorePathSource.node_id`/`StoreClosureRef.source_node_id`, and the
  signed handshake authenticates that NodeId. Tenant/trust-domain and node
  revocation remain enforced by the node protocol.
- Pull trust is explicit (`[store.trust].trusted_nodes`; empty denies all);
  pages and manifests are node-signed and bound to the source node; Nix
  signatures are verified against trusted keys with revocation winning;
  content-addressed paths are exempt only when `content_addressed_exempt` is
  true; unsigned build outputs require an explicit operator
  `require_nix_signatures = false` while manifest signatures, signed build
  evidence and closure digests still apply.
- No hash-only oracle: core manifest/chunk requests require an authorized peer
  grant plus a published root/closure binding containing the path; cache
  scope requires namespace/tier policy and manifest binding. Denials do not
  distinguish absence and emit denied events/metrics/audit.
- Strict path/NAR validation rejects traversal, malformed store paths,
  duplicate/overlapping/gap chunks, duplicate/unsorted pages, non-monotonic
  cursors, oversized pages/manifests/frames and secret-like metadata keys.
  Every chunk, NAR hash/size, signature, closure digest and final local
  closure is verified before success; source changes yield
  `store.manifest.stale`/`store.closure.stale`; source GC/TOCTOU is caught by
  temporary export/import GC-root leases and bounded retry/fallback.
- Disk exhaustion, quotas, concurrency, stream sizes, timeouts and exports are
  bounded fail-closed; staging/state cleanup is deterministic; no secrets or
  source tickets appear in reports, manifests, events, audit, metrics or logs.
- Residual limits: local root/admin can alter the Nix store/state; Iroh
  relay/metadata trust follows the existing transport model; there is no
  transparency log beyond signed manifests/evidence/audit; cross-node source
  rebuild on a missing path is not automatic; benchmark coverage is
  loopback/direct and local relay, not WAN/public relay.

### 7. GitOps integration

- `GitOpsPlan` schema version bumps `1 -> 2`; distribution source kinds are
  `target_existing`, `local_existing`, `executor_serve`, `builder_store`,
  `executor_pull_from_builder` and optional `earlier_wave_store`. Trust
  requirements refer to `[store.trust].trusted_nodes`; `distribution` stays
  part of the plan hash, so every existing plan hash changes and old
  approvals are rejected as `plan.mismatch` until re-planned/re-approved.
- Builder eligibility requires `store.serve` capability and
  `[store.serve].enabled` (plus adapter/platform eligibility); artifacts/cache
  are not required. Pinned source provisioning publishes the source closure on
  the executor and delta-pulls it on the builder through `store.serve`/
  `store.pull` (trust: builder `[store.trust].trusted_nodes` includes the
  executor; executor peer grant `store_serve = true` for the builder).
  Builder batch results return `StoreClosureRef`/closure digest instead of
  artifact manifest metadata; the executor verifies root, builder signer node
  id and closure digest. Distribution order is direct trusted builder store,
  executor pull-from-builder + serve fallback, or executor serve for local
  builds; optional earlier-wave store peers are appended deterministically
  when inventory knows they serve and the target trusts them. No artifact,
  ticket or manifest hash is used for closures; cache/artifacts stay
  optional.
- Pull permits move to `gitops-permit-v2`: `StoreClosureSource { node_id,
  source_ticket }`, `store_sources` (max 8, non-empty for activation),
  `expected_closure_digest` (64-hex BLAKE3; required for activation, optional
  for rollback), and persisted target state schema version 2. The worker
  checks `[store.trust].trusted_nodes`, invokes `store.pull` with
  root/digest/sources, verifies returned root/digest, and never activates
  without the verified closure. Rollback permits may carry closure digest and
  sources to pre-fetch the previous closure before `exec.rollback`; if both
  are present the worker delta-ensures/verifies them (failure is
  `gitops.pull_closure_unavailable` without touching the current generation),
  and if they are absent/empty the preflight is skipped (optional in the
  current protocol). Target trust requirements use `[store.trust]`, not
  `[artifacts]`.

### 8. Distributed build integration

- `BuildContentRef` is a tagged enum: `Artifact(ArtifactRef)` for opaque
  generic content and `StoreClosure(StoreClosureRef)` for native store
  closures. `BuildOutputEvidence.reference`, `BuildLease.input_refs`,
  `CachedOutputPresence.reference` and input materialization carry
  `BuildContentRef`; Nix build step inputs/outputs/external inputs use
  `StoreClosure`, while graph documents and non-Nix opaque adapter content use
  generic artifacts (`iroh-blobs`).
- The Nix executor publishes each declared output closure via
  `StoreDistributionService::publish_closure` (serving publication TTL 86,400
  s), builds signed evidence with the closure reference and canonical NAR
  digest, and retains explicit GC-root leases returned in the result. Builder
  `publish_output` re-verifies/republishes the closure and persists verified
  output metadata; restart recovery revalidates unacked outputs and replaces
  unservable results with signed failures. The coordinator verifies closure
  digest/signature/NAR without trusting a same-path local copy, materializes
  only missing paths delta-style, and acquires campaign GC roots; release on
  completion/failure/cancel remains best-effort.
- `BuildGraph`/`BuildPlan`/`BuildLease`/`BuildStepResult`/message schema
  versions bump to 2 and the optional protocol feature becomes
  `build-graph-v2` (`build-graph-v1` is removed; mixed peers fail typed).
  Builder/campaign state schema versions bump to 2; old in-flight state is
  rejected/refused rather than migrated. Builder role validation requires
  `build.execute`, an adapter, `store.serve` capability and
  `[store.serve].enabled`; artifacts are not required for closures. Cross-node
  distributed graph builds still require `[artifacts] enabled = true` for the
  graph document (and non-Nix opaque outputs/content) because graph
  documents are generic artifacts; failure is typed `artifact.unavailable`.
- `TrustedBuilder` builder ids come from `[store.trust].trusted_nodes` (plan
  trust policy still applies); `RebuildVerify` verifies the remote closure
  digest/NAR stream without importing it into the coordinator store and
  compares canonical content/NAR digests, never timestamped manifest hashes.
- `nod build`/catalog/MCP operations remain six `build_*` operations; catalog
  total stays 58 operations, 57 MCP tools, 29 read-only and 17 streaming.

### 9. Cache reuse and optionality

- Shared primitives live under `nod-domain::store_path`,
  `nod-infrastructure::store_path` and distributed application modules:
  `StorePathManifest`/`NarChunk`/provenance, closure graph/digest, Nix
  path/signature/CA/revocation verification, FastCDC v1 chunker, strict NAR
  parser/export/import/metadata query, GC-root lease/root management,
  persistent/ephemeral staging engine, `store-path-v1` wire messages/Iroh
  client-server framing and fetch/source-selection primitives.
- Cache uses the shared signed `StorePathManifest` (namespace stays external
  in index/auth scope), shared Nix signature/revocation verifier and shared
  staging/GC/NAR code; the cache index schema version bumps `1 -> 2` and old
  index/manifest objects are rejected rather than migrated. Cache-only
  features remain cache-only: namespaces/quotas/pins/Tier 1b/Tier 2
  retention/redb index/S3/HTTP frontend/Nix variants/build-through/prefetch/
  availability-wave-rollback hints/key lifecycle/scrub/repair.
- Cache peer scope uses `store-path-v1` (`StorePathScope::Cache`) with Tier 0
  `[store.serve]` fields (no namespaces), peer namespace grants and
  `[cache.peer].allow_store_paths`; old cache wire messages and
  `cache-peer-v1` are removed.
- Optionality: core store-path distribution, GitOps G2/pull permits and
  `exec.build` work with `[cache]` disabled and `[artifacts]` disabled.
  Generic artifacts are needed only for opaque content (distributed build
  graph documents and non-Nix adapter payloads). Cache Tier 0 serving still
  requires `[cache] enabled`, `store.serve` capability and `[store.serve]`
  enabled for cache-scope requests, plus namespace grants.

### 10. Breaking migration and rollout

No compatibility shims are provided:

- **Protocol:** mixed-version peers advertising only old optional features
  (`cache-peer-v1`, `gitops-permit-v1`, `build-graph-v1`) cannot transfer
  store closures/permits/build refs with new nodes; upgrade the fleet
  together and fail closed typed, never fall back to whole-closure artifacts.
- **Config/module:** strict config rejects removed `[artifacts]` Nix fields
  and old `[store.serve]` namespace/allowlist fields; operators move settings
  to `[store]`, `[store.trust]`, `[store.serve].serve_paths`,
  `[peers.*].store_serve` and `[cache.peer].allow_store_paths`. NixOS module
  options are renamed accordingly and old options fail evaluation.
- **Schemas/catalog/CLI/MCP:** regenerate/commit all schema snapshots; old
  `store_pull`/`store_serve` inputs/outputs, protocol artifact/cache messages,
  pull permit schema and build lease/result schemas are removed. `nod store
  serve` uses `--root` (no closure `--artifact-id`/manifest flags); `nod store
  pull` uses repeatable `--source <node-id>=<ticket>` with optional
  `--closure-digest`, `--idempotency-key`, `--approval-id`. Plan hashes
  change and approvals must be regenerated.
- **State:** cache index schema v2 (purge/rebuild cache state and rescan; old
  cache objects/manifest format rejected); target pull-permit state schema v2
  (old state rejected `gitops.pull_state_invalid`, re-issue permits); rollout
  state schema v2; build campaign/builder state schema v2 (finish/abort old
  in-flight campaigns before upgrade); old operation-journal closure pull
  entries reject as invalid keys; staging/temp/lease state cleans on startup.
- **Rollout order:** deploy the upgraded binary/config/module to all nodes
  (or maintenance window), configure `[store]` trust and peer `store_serve`
  grants, verify `store.serve`/`store.pull` descriptor version 2 and
  `store-path-v1` negotiation, then create fresh plans/deployments. Single
  builder/GitOps deployments work with cache/artifacts disabled; enable
  `[artifacts]` only for distributed graph documents/opaque adapters.

### 11. Validation, verification and limits

- Domain/unit/property tests cover path validation, canonical manifest
  signing/hash, closure digest determinism/sensitivity, trust/revocation/CA
  matrices, limits/overflow, closure graph cycles/topological order,
  idempotency/journal replay/cancel, source selection/quarantine and chunk/
  page parser hardening. Application/infrastructure tests cover delta plans,
  conflict, disk/staging quota, GC/TOCTOU, restart cleanup, bounded parallel
  paths with disk-backed bounded-memory planning (including a synthetic
  100,000-entry deep/wide/cyclic closure), manifest/chunk streaming,
  concurrent pulls, idempotency and real-Nix import/export fixtures. Real
  Iroh tests cover grants/trust/wrong ticket/corrupt/offline/drop-mid-chunk
  resume/concurrent pulls without cache/artifacts.
- NixOS VM suite: `vm-store-path` (four VMs, cache/artifacts disabled; cold/
  near-seeded delta, trust/revocation denial, offline/restart resume, source
  GC fallback to trusted earlier-wave peer, corrupt-source failover, path
  conflict, tiny `[artifacts].max_blob_bytes` scale proof, concurrent pulls,
  partly-GC'd rollback closure, target GC, strict config rejection),
  `vm-gitops-build`, `vm-gitops-pull`, `vm-gitops-distributed`,
  `vm-gitops-federation` and `vm-artifacts` migrated to store closures. The
  optional >8 GiB `vm-store-path-heavy` check is exposed under
  `legacyPackages.<system>.vm-store-path-heavy`, not in the default
  `nix flake check` gate, and has passed manually on a worker machine.
- Real-Iroh release baseline is recorded in
  [store-path-benchmark.md](../performance/store-path-benchmark.md): 1000-path
  cold vs 999-seeded delta (0.1% payload bytes), 100 MiB single path, chunk/
  path parallelism, resume after mid-chunk drop, direct vs local relay and
  real Nix export/import cost. The D4 distributed-build baseline remains a
  historical mock-orchestration/local-transfer baseline.
- Explicit limits: CppNix has not been live-tested (Lix 2.95.4 was tested,
  with JSON shape/format tests for newer Nix); no WAN/public relay
  measurements; source serving re-exports a NAR per manifest/chunk stream
  (optimization target); no automatic source rebuild on missing path; no
  cross-node multi-writer state; no Nix daemon remote-store protocol; heavy
  >8 GiB path VM is optional; cache/artifacts stay disabled by default; old
  nodes/state/index/config are incompatible. No independent security
  certification is claimed: this ADR records implemented fail-closed behavior
  and tested limits, not a review attestation.

## Consequences

- Nix closures move path-by-path with delta transfer, no total-size artifact
  cap, explicit trust/GC/state and one shared implementation for core, GitOps,
  distributed build and cache scope.
- Default deployments no longer need cache or artifacts enabled; opaque
  artifact semantics are cleanly separated from Nix store storage.
- Operators face breaking protocol/config/state changes and must re-plan/
  re-approve, purge/rebuild cache state, and upgrade nodes together; the new
  `[store]` configuration is explicit and separately bounded.
- Cache retains its namespace-scoped tiers, HTTP/S3/build-through features on
  shared primitives with an index schema break; stale whole-closure artifact
  code/wire/schemas are gone.
- Limits are explicit: Lix-tested/CppNix untested, optional heavy VM, no WAN
  benchmark, source export cost and best-effort GC-root cleanup unchanged.

## Rejected alternatives

- **Keep whole-closure artifacts and raise/remove the 8 GiB cap** — still
  transfers the full closure to a mostly-seeded target, keeps the temp-file
  and artifact-copy bloat, and retains the wrong abstraction for GitOps/build
  evidence and permits.
- **Nix binary-cache HTTP or Nix remote-store over Iroh as core transport** —
  requires an inbound HTTP listener/reverse proxy or Nix daemon wire coupling,
  bypasses nod permits/leases/GitOps trust/authorization, and makes core
  deployment depend on cache/Nix protocol internals.
- **Keep separate cache-peer and core transfer protocols** — duplicates
  manifest/chunk/NAR/staging/GC/trust code and creates two trust and wire
  models; one `store-path-v1` scope model is shared.
- **Target self-build instead of transfer** — violates deterministic binary
  deployment/source pinning/trust and fails for bootstrap, rollback, canary
  and non-buildable targets.
- **Add compatibility aliases/fallback to old whole-closure artifacts** —
  keeps a second long-term transfer path; breaking migration is accepted with
  typed refusals and explicit rollout notes.

## Implementation and references

Domain: `crates/nod-domain/src/store_path/*`, `ports/store_path.rs`;
application: `crates/nod-application/src/store_path/{mod,pull,serve,plan,verify,distribution,fetch_plan,locks}.rs`,
`operations/store.rs`, `execution.rs`, `pull.rs`, `gitops_plan.rs`,
`gitops_build.rs`, `build_campaign.rs`, `build_worker.rs`;
infrastructure: `crates/nod-infrastructure/src/store_path/{runtime,state,nix,nar,chunking,gc_roots,staging,locks,spool,iroh_client,server}.rs`,
`build/{transfer,remote_transfer,nix}.rs`, `cache/*`, `node_protocol.rs`;
protocol: `crates/nod-protocol/src/{lib,messages,schemas}.rs`; cache shared use:
`crates/nod-domain/src/cache/*`, `crates/nod-application/src/cache_peer/*`,
`crates/nod-infrastructure/src/cache/*`; state/protocol schemas under
`docs/reference/schemas/`; CLI/MCP `src/{commands/artifacts,config/options,main}.rs`;
module `modules/nixos/default.nix`. See
[store-path-distribution.spec.md](../spec/store-path-distribution.spec.md),
[store-distribution.md](../operations/store-distribution.md),
[store-path-benchmark.md](../performance/store-path-benchmark.md) and
[verification-matrix.md](../verification-matrix.md).
