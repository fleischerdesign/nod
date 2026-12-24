# ADR-066: Content-Addressed Artifacts, `iroh-blobs` and Nix Store Transfer

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-015 (store and generations), ADR-019 (store optimization and binary caching)
- **Related:** ADR-063 (open artifact kinds/transports and capabilities), ADR-065 (Iroh transport), ADR-067 (SSH-free execution), ADR-072 (cache engine and HTTP frontend), ADR-073 (cache tiers and peer serving), ADR-074 (cache trust, build-through and hardening), [artifacts-and-nix-store.spec.md](../spec/artifacts-and-nix-store.spec.md)

## Context

Closure transfer used `nix copy --to ssh://` (and Git/SSH), coupling artifact
movement to SSH and providing no content-addressed, resumable,
trust-verifiable data plane for peers. I4 moved store/artifact transfer onto
`iroh-blobs` over the shared node endpoint, with signed canonical manifests,
BLAKE3 chunk verification, Nix export/import verification, disk preflight,
bounded parallelism and explicit serving allowlists. This ADR covers the store
data plane and local artifact cache primitives; the namespace cache engine,
tiers, trust/build-through and hardening built on it are recorded in
ADR-072–074.

## Decision

### 1. Canonical signed artifact manifests

`domain::artifact` defines transport-neutral artifacts:

- `ArtifactManifest` version 1 with opening `artifact_id` (validated, <=128),
  open `kind: ArtifactKind` (core understands `generic` and
  `nix_store_closure`; arbitrary validated kinds may flow through), content
  hash/size, ordered chunks `{ hash (BLAKE3-256 hex), length, offset }` that
  must be contiguous and sum to `size_bytes`, optional Nix metadata (store
  path, root, references, NAR hash/size, content-addressed flag, per-path Nix
  signatures, deriver, closure paths), opaque bounded metadata (<=64 entries,
  <=128-byte keys, <=1024-byte values), `serving_node_id`, optional
  `manifest_signature`. Secrets never appear in manifests.
- The manifest is canonical JSON; signing covers all fields except
  `manifest_signature` and is Ed25519 by the serving node key. Validation
  enforces configured limits: `max_blob_bytes` (default 8 GiB),
  `max_chunk_bytes` (<=1 MiB, default 1 MiB), `max_chunks` (100000),
  `max_closure_paths` (100000), `max_manifest_bytes` (64 MiB). Nix paths are
  validated against `/nix/store/<32-char-base32>-name` syntax, NAR parsing
  rejects traversal and malformed archives, and closure completeness is
  checked against references.
- `ArtifactTrustPolicy` verifies manifest signature when present or requires
  one when configured, requires the serving node id to be in `trusted_nodes`
  (empty denies all signed pulls), and requires every non-content-addressed
  Nix path to carry a signature by a configured trusted Nix public key
  (`<name>:<base64>`). Content-addressed paths are exempt from Nix signatures.
- Stable `ArtifactError` codes (`artifact.invalid`, `artifact.limit`,
  `artifact.invalid_hash`, `artifact.path`, `artifact.closure`,
  `artifact.trust`, `artifact.trust.nix`, `artifact.hash_mismatch`,
  `artifact.disk_space`, `artifact.cancelled`, `artifact.not_found`,
  `artifact.unavailable`, `artifact.conflict`, `artifact.io`).

### 2. `iroh-blobs` data plane and local cache

- `LocalArtifactCache` is a content-addressed filesystem store (`<state>/
  shared/artifacts` by default or `artifacts.cache_dir`) with manifest index,
  temp workspace, GC roots and a persisted serving allowlist; operations are
  atomic and paths bounded.
- `IrohArtifactDataPlane` mounts `iroh_blobs::BlobsProtocol` on the node's
  shared Iroh endpoint under `iroh_blobs::ALPN` (no extra listener). Serving is
  default-deny: only blobs explicitly allowlisted (`export ... publish`,
  `store.serve`, `cache.serve`) and whose requester node id is in
  `trusted_nodes` are served; `get_many` requires every requested hash to be
  servable; push and observe are disabled. Non-allowed or non-blob requests are
  aborted with permission. Pulls use BLAKE3-verified `iroh-blobs` streaming;
  partial data remains in the filesystem store so a retry resumes.
- `ArtifactSource { transport, address }` resolves the source adapter by open
  transport id (`iroh` endpoint ticket or `http(s)` cache base URL are the
  built-ins; plugins may register more). Missing source adapter is
  `artifact.unavailable`.
- Optional read-only HTTP cache source (`artifacts.http_cache.base_url`,
  `timeout_secs`) is an adapter behind the same source port; it is not the
  primary data plane.
- Configuration `[artifacts]`: `enabled` (off by default), `cache_dir`,
  `nix_store_root` (optional `--store` for custom/test stores), limits,
  `require_manifest_signature` (default true), `require_nix_signatures`
  (default true), `trusted_nodes`, `trusted_nix_public_keys`,
  `serve_store_paths` (explicit paths exported/served at startup), optional
  `http_cache`.

### 3. Pull/import flow and Nix store adapter

`application::artifacts::ArtifactService` orchestrates:

1. Begin/resume via operation journal keyed by idempotency key; duplicates
   return the recorded result; retention is bounded.
2. Resolve the manifest (inline or fetch canonical manifest blob by hash),
   validate limits/signature/trust and serving-node binding. If source
   supplies a node id it must equal `manifest.serving_node_id`.
3. Disk-space preflight (`required_import_space`) before transfer; failure is
   `artifact.disk_space` without partial import.
4. Fetch missing chunks from the source adapter with bounded parallel pulls
   (`max_parallel_pulls`), verify every chunk's length and BLAKE3 hash, remove
   corrupt chunks and fail with `artifact.hash_mismatch`.
5. Assemble the payload/temp file, verify whole-content hash/size, invoke the
   Nix store adapter for closure import: parse/verify NAR + registration
   metadata, reject untrusted signatures/traversal/incomplete closure, run
   `nix-store --import` (with `--store` when configured), verify closure
   completeness/references, add a GC root, clean temp files, and map store
   DB/permission/import failures to artifact error codes. Cancellation is
   honored only at safe points and never mid-import; import failures report
   final state.

`LocalNixStoreAdapter` handles export (`nix path-info --json --sigs
--recursive`, NAR export stream, Nix signature metadata, closure export) and
import as above. Nix remains the final safe importer.

### 4. Node capabilities and operations

- `store.pull` (pull/verify/import an artifact from an `iroh`/`http` source;
  idempotent; journaled; supports `approval_id`), `store.serve` (export
  explicit Nix store paths, publish manifests/chunks and return local source
  ticket; bounded limits), `cache.serve` (allowlist existing cached artifacts
  or blob hashes for serving). All three are catalog operations
  (`store_pull`, `store_serve`, `cache_serve`), policy/approval gated and
  audited as `AuditOperation::store()`, with progress events for pull/serve.
  The `cache.serve` capability also gates retained Tier 2 namespace-cache
  peer serving when `[cache]` is enabled (ADR-072/073); `cache_serve` remains
  the artifact-cache allowlist operation.
- `exec.build` may opportunistically export its built closure to the artifact
  service when artifacts are enabled, and the execution router uses
  `store.serve`/`store.pull` to transfer closures between local and remote
  executors when those capabilities are advertised (ADR-067).
- Local cache configuration is explicit; no fleet-wide replication or
  automatic background pull is performed.

### 5. Cache engine, tiers and trust (I10)

The namespace cache engine and its storage forms build on this data plane and
are recorded in ADR-072 (FastCDC/BLAKE3 two-level chunk store, canonical
manifests/narinfo, embedded redb index, local/S3 storage, namespace scoping,
opt-in Nix HTTP read/write frontend, catalog/CLI surfaces), ADR-073 (Tier 0
on-demand local-store serving with GC-root leases, Tier 1 bounded staging
cleared after import, optional Tier 1b bounded peer cache, Tier 2 retained
cache, rollout-aware seeding/availability hints, source selection and explicit
`cache prefetch`) and ADR-074 (trust/signatures, proof-of-possession,
conflict guard, policy-gated `exec.build` build-through, signing-key
rotation/retirement/revocation, optional S3-compatible object storage,
non-destructive scrub and approval-gated repair, hardening/verification and
explicit limits). Active specs are
`cache-engine-and-http.spec.md`,
`cache-peer-serving-and-tiers.spec.md` and
`cache-trust-build-through-and-keys.spec.md`; this ADR's
`artifacts-and-nix-store.spec.md` keeps the I4 artifact scenarios and points
to them.

## Consequences

- Artifact transfer is content-addressed, BLAKE3-verified, resumable and
  independent of SSH; closures can move directly between nodes over the shared
  Iroh endpoint.
- Serving is default-deny and authorized per node allowlist; untrusted peers
  and untrusted Nix signatures are rejected before import.
- Disk-full, corrupt chunks, untrusted sources, Nix store DB/permission
  failures and partial transfers have bounded, typed handling and cleanup.
- The Nix store remains canonical after import; temp payloads/GC roots are
  managed explicitly.
- Cache tiers and hardening are implemented as recorded in ADR-072–074:
  on-demand Tier 0, bounded Tier 1 staging/1b peer cache, retained Tier 2
  with optional S3-compatible objects, policy-gated build-through, signed
  manifests and scrub/repair; cache TLS termination stays at a reverse proxy,
  no multi-writer S3 linearizability is claimed and explicit limits remain
  documented.

## Rejected alternatives

- **`nix copy --to ssh://` / Nix remote builders over SSH** — removed with SSH
  and cannot serve content-addressed peer transfers; node capabilities plus
  artifacts replace them.
- **Unverified chunk transfer or trusting peer-provided manifests** — a
  malicious peer could poison the Nix store; manifests are signed, chunks
  BLAKE3-verified and Nix signatures checked.
- **Open serving of all cached blobs** — turns a node into an unintended
  public cache and creates a hash oracle; explicit allowlist plus trusted node
  check is required.
- **A separate blob server/listener or public DHT** — another port/attack
  surface and dependence; `iroh-blobs` mounts on the node endpoint.
- **Pre-chunking every local store path (I10 Tier 0 alternative)** — doubles
  storage and GC work; the I10 tier design chooses on-demand NAR
  export/chunking (ADR-073).

## Implementation

`domain/artifact.rs`, `application/artifacts.rs`,
`application/operations/store.rs`, `infrastructure/artifacts/{runtime,cache,
iroh_blobs,nix,http_cache}.rs`, `infrastructure/execution.rs` (`exec.build`
publish, store capabilities), `domain/node_config.rs` (`ArtifactsConfig`),
`tests/nixos/vm-artifacts.nix`,
`nod-infrastructure/tests/artifacts_integration.rs` and property tests. See
[artifacts-and-nix-store.spec.md](../spec/artifacts-and-nix-store.spec.md)
and, for the I10 cache built on this data plane, ADR-072–074.
