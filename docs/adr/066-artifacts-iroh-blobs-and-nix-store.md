# ADR-066: Content-Addressed Artifacts, `iroh-blobs` and Generic Opaque Content

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-015 (store and generations), ADR-019 (store optimization and binary caching)
- **Related:** ADR-063 (open artifact kinds/transports and capabilities), ADR-065 (Iroh transport), ADR-067 (SSH-free execution), ADR-072 (cache engine and HTTP frontend), ADR-073 (cache tiers and peer serving), ADR-074 (cache trust, build-through and hardening), ADR-084 (store-path distribution), [artifacts-and-nix-store.spec.md](../spec/artifacts-and-nix-store.spec.md), [store-path-distribution.spec.md](../spec/store-path-distribution.spec.md)

> **Amended 2026-12-27 (ADR-084):** the artifact plane is reduced to
> **generic opaque content** (`build graph documents`, non-Nix adapter
> payloads, metadata/evidence blobs). Nix closures no longer use
> `ArtifactManifest`, Nix metadata, `nix_store_closure` kind, closure
> `export_store_path`/import, Nix trust/limits config, `serve_store_paths`,
> `max_closure_paths` or `store.pull`/`store.serve` closure semantics; those
> are superseded by core store-path distribution (`store-path-v1`, ADR-084).
> The canonical signed manifest/chunk cache primitives, `iroh-blobs` data
> plane and generic `cache_serve` allowlist remain. Sections below describe
> the current generic contract; historical closure statements are removed.

## Context

Closure transfer used `nix copy --to ssh://` (and Git/SSH), coupling artifact
movement to SSH and providing no content-addressed, resumable,
trust-verifiable data plane for peers. I4 moved generic store/artifact
transfer onto `iroh-blobs` over the shared node endpoint, with signed canonical
manifests, BLAKE3 chunk verification, disk preflight, bounded parallelism and
explicit serving allowlists. The namespace cache engine, tiers,
trust/build-through and hardening built on those primitives are recorded in
ADR-072–074. ADR-084 later moved Nix store-path closures to core path-wise
store distribution and left this ADR as the contract for opaque content only.

## Decision

### 1. Canonical signed opaque artifact manifests

`domain::artifact` defines transport-neutral opaque artifacts:

- `ArtifactManifest` version 1 with `artifact_id` (validated <=128), open
  `kind: ArtifactKind` (core understands/defaults to `generic`; other
  validated kind ids are carried opaquely and never interpreted), BLAKE3-256
  `content_hash`, `size_bytes`, ordered contiguous chunks
  `{index, offset, length, hash}` summing to `size_bytes`, `serving_node_id`,
  optional Ed25519 `manifest_signature` over canonical JSON excluding the
  signature, `created_at` and opaque bounded `metadata` (<=64 entries,
  <=128-byte keys, <=1024-byte values). Secrets never appear in manifests and
  no Nix/store/closure/vendor fields are present.
- Validation enforces configured limits: `max_blob_bytes` (default 8 GiB),
  `max_chunk_bytes` (<=1 MiB, default 1 MiB), `max_chunks` (100000),
  `max_manifest_bytes` (64 MiB), strict canonical parsing and unknown-field
  rejection.
- `ArtifactTrustPolicy` verifies the serving-node signature when present or
  requires one when configured and requires the serving node id in
  `trusted_nodes` (empty denies signed pulls).
- Stable `ArtifactError` codes: `artifact.invalid`, `artifact.limit`,
  `artifact.invalid_hash`, `artifact.trust`, `artifact.hash_mismatch`,
  `artifact.disk_space`, `artifact.cancelled`, `artifact.not_found`,
  `artifact.unavailable`, `artifact.conflict`, `artifact.io` and classified
  cache/bridge codes.

### 2. `iroh-blobs` generic data plane and local cache

- `LocalArtifactCache` is a content-addressed filesystem store (`<state>/
  shared/artifacts` by default or `artifacts.cache_dir`) with manifest index,
  temp workspace, GC roots and a persisted serving allowlist; operations are
  atomic and paths bounded.
- `IrohArtifactDataPlane` mounts `iroh_blobs::BlobsProtocol` on the node's
  shared Iroh endpoint under `iroh_blobs::ALPN` (no extra listener). Serving
  is default-deny: only blobs explicitly allowlisted (generic artifact
  export or `cache_serve`) and whose requester node id is in
  `artifacts.trusted_nodes` are served; `get_many` requires every requested
  hash to be servable; push and observe are disabled. Non-allowed or non-blob
  requests are aborted with permission. Pulls use BLAKE3-verified
  `iroh-blobs` streaming; partial data remains in the filesystem store so a
  retry resumes.
- `ArtifactSource { transport, address }` resolves the source adapter by open
  transport id (`iroh` endpoint ticket or `http(s)` cache base URL are the
  built-ins; plugins may register more). Missing source adapter is
  `artifact.unavailable`.
- Optional read-only HTTP cache source (`artifacts.http_cache.base_url`,
  `timeout_secs`) is an adapter behind the same source port; it is not the
  primary data plane.
- Configuration `[artifacts]`: `enabled` (off by default), `cache_dir`,
  `max_blob_bytes`, `max_chunk_bytes`, `max_chunks`, `max_parallel_pulls`,
  `max_manifest_bytes`, `require_manifest_signature` (default true),
  `trusted_nodes`, optional `http_cache {base_url, timeout_secs}`. Nix/closure
  fields (`nix_store_root`, `max_closure_paths`, `require_nix_signatures`,
  `trusted_nix_public_keys`, `serve_store_paths`) are removed and rejected by
  strict config.

### 3. Generic export/pull flow

`application::artifacts::ArtifactService` orchestrates opaque bytes:

1. `export_bytes` chunks/signs/indexes raw bytes (for example a build graph
   document), stores manifest/chunk blobs and allowlists them for serving.
2. `pull` begins/resumes via operation journal keyed by idempotency key;
   duplicates return recorded results within bounded retention.
3. Resolve the manifest (inline or canonical manifest blob by hash),
   validate limits/signature/trust and serving-node binding.
4. Disk-space preflight before transfer; failure is `artifact.disk_space`
   without partial data.
5. Fetch missing chunks through source adapters with bounded parallel pulls
   (`max_parallel_pulls`), verify every chunk length/BLAKE3 hash, remove
   corrupt chunks and fail `artifact.hash_mismatch`; assemble/verify the
   complete payload hash/size and return bytes/report to the caller (build
   graph or opaque adapter content). There is no Nix store import here.
6. `cache_serve` validates explicitly named cached artifact ids or blob hashes
   exist, allowlists manifests/chunks and returns served artifacts/hashes and
   the local source ticket. It is the only catalog operation exposing generic
   artifact allowlisting; `store_pull`/`store_serve` belong to ADR-084.

### 4. Store capabilities moved to ADR-084; retained cache surfaces

- `store.pull`/`store.serve` (capability descriptor version 2, catalog
  `store_pull`/`store_serve`, CLI `nod store pull|serve`) now transfer Nix
  store closures path-by-path over `store-path-v1`, shared with cache and
  used by GitOps/build (ADR-084). They do not use this artifact plane.
- `cache.serve` gates both the generic `cache_serve` artifact allowlist
  operation and retained Tier 2 namespace-cache peer serving when `[cache]` is
  enabled (ADR-072/073); the artifact-cache allowlist and namespace peer
  serving remain distinct paths.
- `exec.build` may export opaque build content through generic artifacts only
  for graph documents/opaque payloads; Nix build outputs use
  `BuildContentRef::StoreClosure` and core store-path distribution (ADR-084).
- Local cache configuration is explicit; no fleet-wide replication or
  automatic background pull is performed.

### 5. Cache engine, tiers and trust (I10)

The namespace cache engine builds on shared store-path primitives (ADR-072,
ADR-084) and is recorded in ADR-072 (FastCDC/BLAKE3 two-level chunk store,
canonical shared `StorePathManifest`, narinfo, embedded redb index schema v2,
local/S3 storage, namespace scoping, opt-in Nix HTTP read/write frontend,
catalog/CLI surfaces), ADR-073 (Tier 0 on-demand local-store serving with
GC-root leases, Tier 1 bounded staging, optional Tier 1b bounded peer cache,
Tier 2 retained cache, rollout-aware seeding/availability hints, source
selection and explicit `cache prefetch`) and ADR-074 (trust/signatures,
proof-of-possession, conflict guard, policy-gated `exec.build` build-through,
signing-key rotation/retirement/revocation, optional S3-compatible object
storage, non-destructive scrub and approval-gated repair, hardening and
limits). Active specs are `cache-engine-and-http.spec.md`,
`cache-peer-serving-and-tiers.spec.md` and
`cache-trust-build-through-and-keys.spec.md`.

## Consequences

- Generic opaque content transfers with content-addressed, BLAKE3-verified,
  resumable transfer independent of SSH over the shared Iroh endpoint; build
  graph documents and non-Nix payloads no longer share Nix store abstractions.
- Serving is default-deny and authorized per node allowlist; untrusted peers
  and corrupt data are rejected before serving/pull use.
- Disk-full, corrupt chunks, untrusted sources, conflicts and partial
  transfers have bounded, typed handling and cleanup.
- Nix closure transport, trust and GC are handled by core store-path
  distribution (ADR-084) with no whole-closure artifact fallback.
- Cache tiers/hardening remain implemented as recorded in ADR-072–074; cache
  TLS termination stays at a reverse proxy, no multi-writer S3 linearizability
  is claimed and explicit limits remain documented.

## Rejected alternatives

- **`nix copy --to ssh://` / Nix remote builders over SSH** — removed with SSH
  and cannot serve content-addressed peer transfers; node capabilities replace
  them.
- **Unverified chunk transfer or trusting peer-provided manifests** — a
  malicious peer could poison content; manifests are signed and chunks
  BLAKE3-verified.
- **Open serving of all cached blobs** — turns a node into an unintended
  public cache and creates a hash oracle; explicit allowlist plus trusted node
  check is required.
- **A separate blob server/listener or public DHT** — another port/attack
  surface and dependence; `iroh-blobs` mounts on the node endpoint.
- **Keep Nix closures inside the generic artifact plane** — whole-closure
  artifacts impose a total-size cap, resend present paths and couple generic
  content to Nix semantics; ADR-084 uses path-wise store distribution instead.

## Implementation

`crates/nod-domain/src/artifact.rs`,
`crates/nod-application/src/artifacts.rs`,
`crates/nod-application/src/operations/store.rs` (`cache_serve`),
`crates/nod-infrastructure/src/artifacts/{runtime,cache,iroh_blobs,
http_cache}.rs`, `crates/nod-infrastructure/src/build/{transfer,remote_transfer}.rs`
(opaque graph/artifact content), `crates/nod-domain/src/node_config.rs`
(`ArtifactsConfig`), `tests/nixos/vm-artifacts.nix` (store-path closure
transfer migrated to ADR-084), `crates/nod-application/tests/artifact_generic_guard.rs`,
`crates/nod-infrastructure/tests/artifacts_integration.rs` and property tests.
See [artifacts-and-nix-store.spec.md](../spec/artifacts-and-nix-store.spec.md),
[store-path-distribution.spec.md](../spec/store-path-distribution.spec.md) and,
for the I10 cache built on shared primitives, ADR-072–074.
