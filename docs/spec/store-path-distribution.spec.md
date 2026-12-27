# nod — Store-Path Distribution Specification (`store-path-v1`)

> Gherkin and contract specification for ADR-084
> (`../adr/084-store-path-distribution.md`): core path-by-path Nix store
> closure distribution shared with the cache engine, GitOps and distributed
> build. Scenarios are observable against `nod-domain::store_path`,
> `nod-application::store_path`, `nod-infrastructure::store_path`, protocol
> schemas, real-Iroh tests and VM checks. Whole-closure artifact transfer is
> removed; opaque generic artifacts are specified in
> [artifacts-and-nix-store.spec.md](artifacts-and-nix-store.spec.md). Cache
> namespace/tier policy remains in the cache specs, which now compose the
> shared manifest/protocol primitives.

---

## Data model and canonical digests

```gherkin
@store-path @model @adr-084
Feature: Store paths have bounded canonical manifests, closure graphs and deterministic identities

  Scenario: StorePathManifest is canonical, signed and namespace-free
    Given a StorePathManifest version 1
    Then it contains store_path, nar_hash (SHA-256 of raw NAR), nar_size,
      chunking (fastcdc-v1:<min>/<avg>/<max>), contiguous ordered chunks
      {content_hash, offset, raw_len}, sorted unique full references, optional
      deriver/ca, sorted unique-key Nix sigs, bounded non-secret provenance,
      serving_node_id, optional Ed25519 signature and created_at
    And no namespace field exists in the signed manifest
    And manifest_hash is BLAKE3-256 of canonical manifest bytes including
      signature
    And signing covers canonical JSON excluding only signature
    And chunks are non-empty, offsets contiguous, lengths sum to nar_size,
      each raw_len is 1..=max_chunk_bytes and chunking parameters parse
    And provenance metadata is <=16 entries, <=512-byte control-free values
      and rejects secret-like keys
    And validation rejects malformed store paths/CA/Nix signatures and
      unknown fields

  Scenario: closure graph is sorted, paginated and self-consistent
    Given a closure graph rooted at a store path
    Then entries are sorted by path and unique, with path/references/deriver
      syntax, non-zero nar_size, bounded references and Nix sigs, and a ca
      field agreeing with content_addressed
    And a root may have reference cycles; graph walking uses a visited set
      and deterministic topological order with SCC fallback
    And every closure page carries version, request_id, root, closure_digest,
      page_index, offset, total_paths, bounded sorted entries, next_offset,
      complete, serving_node_id and signature
    And pages validate monotonic offsets/indexes, complete final page with
      next_offset None, and no duplicate or missing entries across pages
    And closure_digest is BLAKE3(canonical_json({version:1, root, entries:
      sorted([{path, references, deriver, nar_hash, nar_size, ca}])}))
    And the digest is independent of pagination, source node, timestamps,
      manifest chunking/provenance and Nix signature sets/rotation
    And changing a path, reference, deriver, NAR hash/size or CA changes the
      digest

  Scenario: pinned closure reference and limits
    Then StoreClosureRef carries root, closure_digest, source_node_id and
      optional source_ticket (1..=8192 control-free characters)
    And StorePathLimits defaults are max_chunk_bytes 1 MiB (hard <=1 MiB),
      max_chunks 16,000,000, max_manifest_bytes 256 MiB, max_nar_bytes 0
      (unlimited per-path guardrail, never a closure cap), max_closure_paths
      1,000,000, max_references_per_path 100,000,
      max_closure_page_entries 1024 and max_chunk_request_entries 64
    And StoreTransferLimits defaults are max_parallel_paths 2 (1..=16),
      max_parallel_chunks 8 (1..=64), max_sources 8 (1..=8),
      request_timeout_secs 30, path_timeout_secs 3600, quarantine_secs 60,
      retry_attempts 2 (<=16)
    And StoreStagingLimits defaults are max_bytes 0 (disk-percent budget),
      max_disk_percent 50 (1..=90), min_free_bytes 1 GiB, ttl_secs 3600,
      max_concurrent_transfers 4 (1..=256), cleanup_interval_secs 30
    And StoreCleanupLimits defaults are temp_ttl_secs 3600,
      stale_lease_ttl_secs 86400 and published_root_ttl_secs 86400
    And numeric bounds/overflow fail closed with store.invalid/store.limit
```

---

## Trust policy and authorization

```gherkin
@store-path @trust @adr-084
Feature: Store-path sources, manifests and Nix paths are authenticated and verified

  Scenario: trust policy validation
    Then [store.trust] contains trusted_nodes (unique NodeIds; empty denies
      all pulls), trusted_nix_keys (<name>:<base64>, unique names),
      revoked_nix_keys (<name> or <name>:<base64> pinned; unique),
      require_manifest_signature (true), require_nix_signatures (true) and
      content_addressed_exempt (true)
    And malformed keys, duplicates or invalid revocations fail config load
    And revocation always wins over a matching trusted key

  Scenario: source identity and ticket binding
    Given an ordered StorePathSource list
    Then every ticket's NodeId must equal the pinned source node_id and the
      authenticated handshake NodeId before any request
    And a mismatched ticket/node id fails store.trust.node
    And source node trust is checked against [store.trust].trusted_nodes
      before closure pages/manifests/chunks are requested
    And tenant/trust-domain and node revocation follow the node protocol

  Scenario: page and manifest signature verification
    Then closure pages and manifests must be signed by serving_node_id equal
      to the trusted source node
    And a missing required signature, tampered page/manifest or wrong signer
      fails store.trust.signature
    And manifest store_path/references/deriver/nar_hash/nar_size/ca must
      match the verified closure entry or fail store.manifest.mismatch
    And manifest chunk map/header hash reconstruction must match or fail
      store.manifest.mismatch/store.manifest.stale

  Scenario: Nix path signatures, CA exemption and policy
    Then non-CA paths require at least one valid Nix signature by a trusted
      non-revoked key when require_nix_signatures is true
    And a missing/untrusted signature fails store.trust.nix; a revoked-key-only
      signature fails store.trust.nix.revoked
    And CA paths (ca present) are exempt only when content_addressed_exempt is
      true and are still bound by NAR hash, closure digest and manifest
      signature
    And require_nix_signatures=false is an explicit operator policy for
      unsigned build outputs; manifest signatures and digests still apply

  Scenario: serving authorization has no hash-only oracle
    Given a core-scope request from an authenticated peer
    Then serving requires [store.serve].enabled, store.serve capability,
      [peers.<name>].store_serve = true and an active published root/closure
      binding containing the path
    And cache-scope serving requires cache enabled, cache namespace grant,
      applicable cache capability/tier and cache path policy
    And manifest/chunk requests bind scope, store path and manifest hash to
      the server-resolved manifest
    And denied/unknown/unauthorized requests fail typed (store.denied/
      store.not_found) without revealing existence and record denied metrics/
      events/audit
    And per-peer concurrency/rate/bandwidth and global export caps enforce
      typed store.busy/store.rate_limited
```

---

## Protocol `store-path-v1`

```gherkin
@store-path @protocol @adr-084
Feature: Store paths move over the existing nod-node/1 Iroh endpoint using store-path-v1

  Scenario: feature negotiation and routing
    Then nod-node/1 advertises capabilities-v1 as required and
      store-path-v1, gitops-permit-v2 and build-graph-v2 as optional features
    And the store-path client requires store-path-v1 in the signed handshake
      with a trust anchor matching the source NodeId
    And the handshake pins the source ticket NodeId to the configured source
    And a peer without store-path-v1 fails with store.unavailable.feature/
      capability.version_mismatch before transfer
    And a store-path message on an unnegotiated session is rejected typed
    And no new ALPN, listener, HTTP endpoint or public discovery is used
    And the previous cache-specific peer feature and messages are removed
      (no legacy fallback)

  Scenario: closure pages
    Then StoreClosurePageRequest carries request_id, root, optional
      closure_digest, offset and optional limit (1..=max_closure_page_entries)
    And the response is a signed StoreClosurePage capped by
      max_closure_page_entries, or OperationError
    And a request expected digest different from the published closure returns
      store.closure.stale

  Scenario: manifest stream
    Then StorePathManifestRequest carries request_id, scope (core or cache
      namespace), store_path, optional expected_nar_hash, optional
      closure_binding {root, closure_digest} and optional deriver_hint
    And core scope requires a published closure binding; cache scope uses
      namespace/tier rules
    And the response streams StorePathManifestHeader (including manifest_hash,
      chunk_count, optional cache tier), zero or more
      StorePathManifestChunkPage messages, and OperationError on failure
    And descriptor pages validate contiguous chunks/page indexes/hashes and
      reconstruct the canonical manifest bound to the header hash/signature

  Scenario: chunk stream
    Then StorePathChunkRequest carries request_id, scope, store_path,
      manifest_hash and unique chunk indices (<=max_chunk_request_entries;
      empty requests all chunks)
    And the server streams StorePathChunkData with request/scope/path/
      manifest hash, chunk_index, content_hash, raw_len and base64 data
    And decoded length <=1 MiB and hash/length must equal the chunk descriptor
    And the stream ends with StorePathChunkEnd {request_id, chunks_sent,
      bytes_sent} or OperationError
    And server chunk iteration is deterministic by index with bandwidth
      throttling/per-peer caps applied

  Scenario: wire schemas and strict parsing
    Then every message is canonical JSON with deny_unknown_fields, bounded
      text/collections, base64 validation and existing 8 MiB frame limits
    And protocol schemas exist under docs/reference/schemas/protocol/ for
      store_closure_page_request, store_closure_page,
      store_path_manifest_request/header/chunk_page,
      store_path_chunk_request/data/end and store_closure_source
    And obsolete artifact closure and cache peer protocol schemas/messages
      are removed
```

---

## Delta pull algorithm

```gherkin
@store-path @pull @adr-084
Feature: Pulls verify one pinned closure and import only locally missing paths

  Scenario: request validation and idempotency journal
    Then root is a valid store path, sources are 1..=max_sources ordered and
      deduplicated by node id (first wins), optional closure_digest is 64-hex
      BLAKE3 and optional idempotency_key is a bounded control-free token
    When the same idempotency key/digest replays a completed pull
    Then the recorded StorePullReport is returned with idempotent_replay=true
    And reusing the key for a different request digest fails store.conflict
    And a live in-progress duplicate returns store.busy; a stale in-progress
      record after crash resumes under the same key while staging remains
    And a previous failed/cancelled outcome is replayed typed

  Scenario: closure fetch, spooling and digest verification
    Then the client acquires the root lock, selects trusted non-quarantined
      sources in order and fetches signed closure pages into a bounded disk
      spool
    And it validates every page (structure, signature, source trust, sorted
      unique entries, contiguous offsets, total path limit), recomputes the
      streaming closure digest and checks header/expected digest
    And a bad/corrupt/stale source is quarantined and the next source is tried
    And no path is imported before the complete closure graph is verified
    And a closure digest mismatch fails store.closure.mismatch; a source
      change between pages/requests returns store.closure.stale

  Scenario: disk-backed delta plan and dependency order
    Then the plan reads verified entries from the spool with bounded memory
      (offset index, disk-backed states/ready bitset/reverse edges,
      external edge sorting)
    And locally valid paths with matching NAR hash/size are counted as
      already present and skipped
    And a locally valid path with a different NAR hash fails
      store.path.conflict before any transfer
    And missing/invalid paths are scheduled after references in deterministic
      topological order (Kahn with sequential SCC fallback for cycles)
    And independent ready paths run concurrently up to max_parallel_paths
      while in-flight memory is bounded
    And synthetic deep-chain, wide-DAG and cyclic closures up to configured
      path limits plan without recursion blowup

  Scenario: disk and staging preflight
    Then missing NAR bytes plus staging overhead (largest parallel missing
      path sizes + 64 MiB) are compared against available store bytes
    And staging quota used+reserved+missing must fit the effective quota
    And insufficient space fails store.disk_space or store.staging.quota
      before download; ENOSPC maps to store.disk_space and keeps verified
      staged chunks

  Scenario: per-path manifest, chunks, resume and fallback
    Given a missing path
    Then under a per-path lock the client rechecks local validity
    And it requests the manifest stream with scope core, path, expected NAR
      hash and published closure binding
    And it verifies manifest signature/source trust/metadata/Nix signatures/
      CA policy and reconstructed chunk map before using chunks
    And a fallback source must provide its own signed manifest with identical
      content/chunk map or fails store.manifest.mismatch
    And staged chunks are reused; missing chunk indices are fetched in bounded
      parallel batches (max_parallel_chunks, max_chunk_request_entries) and
      every chunk hash/length is verified into persistent staging
    And a corrupt chunk is removed, source quarantined, and remaining chunks
      are tried from the next source; without one it fails typed
    And reconnect/resume reports only chunks still missing and keeps staged
      progress

  Scenario: NAR assembly, strict validation and single-path import
    Then staged chunks are assembled in order into a temporary NAR and every
      descriptor length/hash and total nar_size plus NAR SHA-256 are verified
    And strict NAR parsing rejects traversal/name/padding/depth/entry/symlink
      errors before import
    And the shared Nix adapter imports exactly one path with full manifest
      metadata (path, references, deriver, Nix sigs, CA) into the local store
    And the imported path is revalidated and pinned with a temporary GC-root
      lease immediately
    And temp NAR/staging references are released; cancellation never
      interrupts mid-import

  Scenario: final closure verification and report
    Then after all paths, exact local requisites equal the expected closure
      set and each path metadata matches the spool
    And a persistent GC root is registered under roots/<sha256(root)>.root
      and temporary import pins are released
    And StorePullReport contains root, closure_digest, optional last source
      node id, paths_total/missing/imported/already_present,
      bytes_missing/downloaded, chunks_downloaded/reused, gc_root and
      idempotent_replay
    And the report contains no tickets, credentials or secrets
    And pre-existing root with missing references fetches the missing
      references; cancellation between chunks/pages yields store.cancelled
      and keeps staged chunks for resume
```

---

## Serving and publication

```gherkin
@store-path @serve @adr-084
Feature: Published closures are served on demand with GC safety and bounded resources

  Scenario: publication and static roots
    Then [store.serve].serve_paths are validated unique Nix store paths
      published at startup with no expiry
    And publish_closure scans the local closure under a temporary GC-root
      lease and registers PublishedRoot {root, closure_digest, path_count,
      total_nar_bytes, owner, expires_at?} atomically in published.json with
      bounded membership index
    And startup/reload cleans staging/temp/stale leases, drops invalid/
      expired/stale published entries and re-verifies roots by digest/counts
    And store_serve publishes explicit roots for published_root_ttl_secs and
      returns ServedStoreClosure entries plus source_ticket when an endpoint
      is attached
    And a node without the store.serve capability or an unsigned key cannot
      serve signed pages/manifests (store.unavailable/store.trust.signature)

  Scenario: closure page serving
    Then an authorized peer requests a published root page
    And the server verifies the expected digest binding, scans the closure
      under a temporary export GC-root lease, checks digest/path_count/total
      bytes against publication, signs the page with the local node key and
      releases the lease
    And an expired/unpublished/stale/changed root fails store.not_found or
      store.closure.stale

  Scenario: manifest serving with bounded cache and stale detection
    Then an authorized path/binding is checked against published membership
      and current local validity
    And the server acquires a temporary export GC-root lease, rejects an
      expected_nar_hash mismatch as store.manifest.stale, builds/reuses a
      signed manifest in a bounded manifest_cache_entries cache keyed by
      metadata hash (invalidated on local change) and streams header/pages
    And chunking uses deterministic FastCDC v1 so manifests for unchanged
      local NARs are reproducible
    And leases/resources are released on stream close/error

  Scenario: chunk serving with verification and backpressure
    Then a chunk request resolves the current signed manifest by scope/path/
      manifest_hash and acquires export semaphore, temporary GC-root lease and
      a temp NAR file
    And the NAR is exported/verified; requested indices are served in order
      after re-verifying each chunk hash/length
    And per-peer concurrency/rate/bandwidth, global max_concurrent_exports,
      timeouts and stream limits apply and temporary files/leases release on
      close/error
    And serving retains zero persistent chunks for core scope
    And store_path_served events and store_distribution metrics record chunks/
      bytes; denials record store_path_denied
```

---

## State, GC, staging and cleanup

```gherkin
@store-path @state @adr-084
Feature: Core store-path state is shared, bounded, crash-safe and independent of cache/artifacts

  Scenario: default layout and permissions
    Then [store].state_dir defaults to <state.root>/shared/store (optional
      absolute override) with shared 2770/0660 permissions
    And staging/chunks/<scope>/<2 hex>/<blake3> stores verified raw chunks
      (core scope key), staging/ops/<op-id>.json persists reservations/refs,
      and staging/tmp/ holds temp assemblies/exports/spools
    And tmp/ holds short-lived request temp for export/assembly
    And leases/ holds temporary export/import GC-root links; roots/ holds
      persistent import roots; locks/ holds root-<sha256(root)>.lock and
      path-<sha256(path)>.lock; published.json holds published roots
    And no cache or artifact runtime/directory is required

  Scenario: staging quota, refcount and recovery
    Then acquire_operation checks concurrent transfer cap and reserves
      missing bytes against effective quota (max_bytes and/or disk percent
      with min_free_bytes) fail-closed
    And identical staged chunks are shared/refcounted; put/read verifies
      hash/length and corrupt files are discarded
    And finish_success removes chunks referenced only by the imported path
      and reports reclaimed counts/remaining bytes; finish_failure keeps
      verified partial chunks until TTL
    And persistent startup keeps verified chunks until TTL, removes temp/
      orphan ops debris and rebuilds the index; TTL cleanup expires ops/
      chunks and empty directories

  Scenario: locks and GC-root safety
    Then root/path flock locks are cross-process, retried to a bounded
      timeout (store.busy), crash-released by the kernel and never nested
    And export/import leases use nix-store --add-root -r with derivation
      anchor handling so GC cannot collect leased paths; release is
      idempotent and temp links are removed
    And persistent roots are kept across restart; stale temporary link
      cleanup leaves active leases intact on startup
    And GC on source between closure pages and chunk requests fails closed
      and client retries/falls back; target GC during pull cannot collect
      imported pinned paths

  Scenario: cleanup limits
    Then StoreCleanupLimits temp_ttl_secs, stale_lease_ttl_secs and
      published_root_ttl_secs validate >0 and drive cleanup/publication TTLs
    And startup temp/lease cleanup is bounded and idempotent
```

---

## Configuration, catalog, CLI and observability

```gherkin
@store-path @config @cli @adr-084
Feature: Operators configure, invoke and observe core store-path distribution

  Scenario: strict [store] config and moved/removed fields
    Then [store] accepts nix_store_root, optional absolute state_dir,
      [store.serve] (enabled=false, serve_paths=[], max_concurrent_exports
      1..=64 default 4, max_requests_per_sec, max_bandwidth_bytes_per_sec,
      manifest_cache_entries 1..=4096 default 256, optional absolute temp_dir),
      [store.trust], [store.limits], [store.transfer], [store.staging] and
      [store.cleanup]
    And peers.<name> accepts store_serve=false (core grant), namespaces
      (cache-only), max_concurrent_requests (1..=256) and max_bytes_per_sec
    And store.serve.enabled requires the store.serve capability
    And strict config rejects removed [artifacts] Nix fields (nix_store_root,
      max_closure_paths, require_nix_signatures, trusted_nix_public_keys,
      serve_store_paths) and removed [store.serve] fields (namespaces,
      allow_store_paths)
    And [cache.peer].allow_store_paths is the cache-only Tier 0 allowlist

  Scenario: catalog operation schemas
    Then catalog operation store_pull accepts StorePullInput {sources:
      [{node_id, ticket}] (1..=8), root, optional closure_digest,
      idempotency_key, approval_id} and returns StorePullReport
    And catalog operation store_serve accepts StoreServeInput {roots[],
      approval_id} and returns StoreServeOutput {roots[], source_ticket?}
    And store_pull/store_serve require node capabilities store.pull/store.serve,
      are state_changing, idempotent, open_world, long_running, streaming,
      MCP-exposed and policy/approval/audit gated as operation store
    And old artifact closure inputs/flags (source/transport/manifest/
      manifest_hash/artifact_id/nix_store_path) are removed
    And cache_serve remains the generic artifact-cache allowlist operation

  Scenario: CLI commands
    Then `nod store pull --root <store-path> --source <node-id>=<ticket>
      [--source ...] [--closure-digest <hex>] [--idempotency-key KEY]
      [--approval-id ID] [--node-config PATH] [--flake PATH]` validates
      --source syntax, starts the core store runtime with Iroh, binds
      --node-config state and emits the report schema
    And `nod store serve --root <store-path> [--root ...] [--approval-id ID]
      [--node-config PATH] [--flake PATH]` requires explicit roots (or uses
      configured serve_paths when omitted), publishes them and prints closure
      digests plus source ticket when the endpoint starts
    And `nod store optimize|push` remain CLI-only store operations

  Scenario: events, metrics, audit and errors
    Then store_pull emits operation_started/progress/finished plus
      store_path_pull_progress/completed/failed with safe path-hash/root/
      digest/code/detail fields (no tickets/paths secrets)
    And store_serve emits store_path_publication_changed; serving emits
      store_path_served/denied; source failures emit
      store_path_source_quarantined/fallback
    And daemon JSON metrics include RuntimeMetrics.store_distribution
      counters/gauges (pulls_*, paths_*, bytes_*, chunks_*, served_*,
      denied, publications, quarantines, fallbacks, staging_bytes,
      active_exports) with bounded labels
    And stable store.* codes map through NodError::StorePath/contract:
      store.invalid/store.path -> invalid_input; store.trust.*/store.denied ->
      auth; store.unavailable.feature -> unavailable non-retryable;
      store.unavailable -> unavailable retryable; store.timeout -> timeout;
      store.busy -> busy (retryable); store.rate_limited -> rate_limited;
      store.conflict -> conflict; store.staging.quota -> unavailable
      (non-retryable); store.cancelled -> deployment; other store.* ->
      deployment
    And error detail is bounded/control-free and never contains tickets,
      credentials or private keys
```

---

## GitOps, build and cache integration

```gherkin
@store-path @gitops @build @cache @adr-084
Feature: GitOps, distributed build and cache use core store-path distribution

  Scenario: GitOps plan and distribution (plan schema version 2)
    Then GitOpsDistributionSourceKind includes target_existing, local_existing,
      executor_serve, builder_store, executor_pull_from_builder and optional
      earlier_wave_store
    And distribution trust requirements refer to [store.trust].trusted_nodes,
      not [artifacts].trusted_nodes
    Then pool builders require exec.build, store.serve capability and
      [store.serve].enabled; artifacts/cache are not required
    And pinned source provisioning publishes/serves the source closure on the
      executor and the builder delta-pulls it with store.pull
    And builder batch output returns store_closure (StoreClosureRef) with
      closure_digest/source node/ticket instead of artifact manifest metadata
    And direct builder_store distribution, executor_pull_from_builder +
      executor_serve fallback and deterministic trusted earlier_wave_store
      candidates are ordered and hashed in the GitOpsPlan schema version 2
    And old plan hashes/approvals are invalid and must be regenerated

  Scenario: pull permits (gitops-permit-v2)
    Then GitOpsPermit carries permit_id, plan_hash, revision, target_host,
      action, expected_closure, optional/required expected_closure_digest,
      ordered store_sources (StoreClosureSource {node_id, source_ticket},
      max 8, required for activation), authority_epoch/sequence,
      tenant/trust_domain, issued/expires, nonce, signer and signature
    And persisted pull state is schema version 2; old state fails
      gitops.pull_state_invalid
    And the target enforces [store.trust].trusted_nodes, pulls through
      store.pull with root/closure_digest/sources and verifies root/digest
    And rollback permits with expected_closure_digest and store_sources
      preflight/verify the previous closure before exec.rollback; empty/absent
      digest/sources skips the optional preflight and rollback proceeds
    And permit state/verification/policy/activation/flight behavior otherwise
      follows gitops-pull-permits.spec.md

  Scenario: distributed build content references and protocol v2
    Then BuildContentRef is Artifact(ArtifactRef) or
      StoreClosure(StoreClosureRef); BuildOutputEvidence.reference,
      BuildLease.input_refs, input materialization and cached presence carry it
    And Nix build step inputs/outputs/external inputs are StoreClosure;
      graph documents and non-Nix opaque adapter content use generic artifacts
    And the Nix executor publishes each output closure, returns signed
      evidence with canonical NAR digest and an explicit GC-root lease
    And the coordinator verifies closure digest/NAR (remote streaming for
      RebuildVerify without import), materializes delta closures on
      TrustedBuilder/ContentAddressed, and compares canonical digests never
      timestamped manifest hashes
    And BuildGraph/BuildPlan/BuildLease/BuildStepResult/message schema
      versions are 2, build campaign/builder state schema is 2 and feature
      build-graph-v2 is negotiated/rejected typed without fallback
    And builder role validation requires build.execute, adapters, store.serve
      capability and [store.serve].enabled (no artifacts requirement)
    And cross-node distributed graph builds still require [artifacts] enabled
      for graph documents/opaque adapter content (typed artifact.unavailable
      otherwise); closures never require artifacts/cache

  Scenario: shared cache primitives and cache scope
    Then cache uses the shared StorePathManifest (namespace external),
      FastCDC/BLAKE3, NAR validation/export/import, shared Nix signature/
      revocation verification, GC-root leases, staging and store-path-v1
      cache scope
    And cache index schema version is 2; old index/objects/manifest format are
      rejected requiring purge/rebuild/rescan
    And cache Tier 0 serving uses [store.serve] config plus cache-only peer
      namespaces and [cache.peer].allow_store_paths; cache-only features
      remain in cache specs
    And core store-path distribution, GitOps G2/permits and exec.build work
      with [cache] disabled and [artifacts] disabled
```

---

## Limits and deferrals

- CppNix has not been live-tested; Lix 2.95.4 is the tested runtime, with
  JSON shape handling for newer Nix formats. CppNix-only fixtures remain a
  constraint.
- The >8 GiB heavy `vm-store-path-heavy` check is optional/tagged
  (`legacyPackages.<system>.vm-store-path-heavy`) and not part of the default
  `nix flake check` gate; it has been run manually and passed.
- Source serving re-exports a path NAR for manifest and chunk streams; this is
  a measured CPU/disk cost, not a correctness failure. Benchmark evidence is
  loopback/direct and local self-hosted relay, not WAN/public relay.
- No automatic source rebuild on a missing path; no Nix daemon remote-store
  protocol; no external discovery/availability registry for core; no
  cross-node multi-writer state; cache/artifacts remain optional/disabled by
  default; old nodes/config/state/index are incompatible and fail typed.
