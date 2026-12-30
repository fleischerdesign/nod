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
      and iterative Kosaraju strongly connected components ordered as
      sequential SCC units over the condensation DAG, so every dependency
      component precedes its dependents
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
      max_chunks 2,532,409 (effective bound min(max_chunks,
      max_manifest_bytes / 106) where 106 is the minimum canonical chunk
      descriptor size), max_manifest_bytes 256 MiB, max_nar_bytes 0
      (unlimited per-path guardrail, never a closure cap), max_closure_paths
      1,000,000, max_references_per_path 100,000,
      max_closure_page_entries 1024, max_chunk_request_entries 64,
      max_closure_spool_bytes 268,435,456 (256 MiB cumulative spool plus
      offset index) and max_plan_metadata_bytes 536,870,912 (512 MiB
      cumulative closure plan metadata)
    And StoreTransferLimits defaults are max_parallel_paths 2 (1..=16),
      max_parallel_chunks 8 (1..=64), max_sources 8 (1..=8),
      request_timeout_secs 30, path_timeout_secs 3600, quarantine_secs 60,
      retry_attempts 2 (<=16)
    And StoreStagingLimits defaults are max_bytes 0 (disk-percent budget),
      max_disk_percent 50 (1..=90), min_free_bytes 1 GiB, ttl_secs 3600,
      max_concurrent_transfers 4 (1..=256), cleanup_interval_secs 30
    And StoreCleanupLimits defaults are temp_ttl_secs 3600,
      stale_lease_ttl_secs 86400 and published_root_ttl_secs 86400
    And numeric bounds/overflow fail closed with store.invalid/store.limit;
      metadata/spool/plan bound violations fail store.limit and ENOSPC maps
      to store.disk_space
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
    And local identity lifecycle state is checked before use: a revoked
      source node, non-active enrollment or expired key-rotation previous key
      rejects the source
    And tenant/trust-domain and node revocation follow the node protocol
    And Iroh endpoint tickets are public addressing metadata (node id,
      addresses/relay URL), not private key material or credentials; reports/
      events/audit/metrics/logs omit tickets while explicit serve/closure
      outputs carry source_ticket as needed

  Scenario: page and manifest signature verification
    Then closure pages and manifests must be signed by serving_node_id equal
      to the trusted source node
    And closure page signing sets serving_node_id before computing signature
      bytes so altered signer fields fail verification
    And a missing required signature, tampered page/manifest or wrong signer
      fails store.trust.signature
    And manifest store_path/references/deriver/nar_hash/nar_size/ca must
      match the verified closure entry or fail store.manifest.mismatch
    And manifest chunk map/header hash reconstruction must match or fail
      store.manifest.mismatch/store.manifest.stale
    And descriptor pages are validated incrementally against the manifest/
      chunk limits so oversized manifests fail closed

  Scenario: Nix path signatures, CA exemption and policy
    Then non-CA paths require at least one valid Nix signature by a trusted
      non-revoked key when require_nix_signatures is true
    And a missing/untrusted signature fails store.trust.nix; a revoked-key-only
      signature fails store.trust.nix.revoked
    And CA fields accept only canonical text:sha256:, fixed:sha256: or
      fixed:r:sha256: forms bound to the store-path derivation; malformed or
      non-binding CA fields fail closed
    And fixed:r CA digests must equal the NAR hash; flat/text CA paths require
      verified raw root-file content digest proof before trust/import
    And CA paths are exempt only when content_addressed_exempt is true and
      are still bound by the strict CA checks, NAR hash, closure digest and
      manifest signature
    And cache trust shares the strict CA binding and revocation-aware Nix
      signature verification; flat/text paths without content proof fail
      closed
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
    And expired roots are denied for chunk requests as well as pages/manifests
    And StorePeerGrant carries only concurrency and bandwidth caps; global
      rate limits are checked before denial/accounting and denial events are
      bounded to at most one per peer per second and 100 globally
    And per-peer concurrency/bandwidth and global export/rate caps enforce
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
    And store-path stream writes time out after 30 seconds at protocol and
      Iroh transport layers
    And the connection accept loop keeps a connection while streams are
      active instead of closing it on the 10-second idle timer; a client that
      reuses a stale cached connection evicts it after handshake failure and
      retries once on a fresh connection
    And when keepalive_interval_secs is unset the transport applies a default
      keepalive of max(1, effective_idle_timeout_secs / 3) (default 60 s idle
      -> 20 s), while an explicit keepalive_interval_secs overrides it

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
      BLAKE3 and optional idempotency_key is a bounded 1..=256-character
      control/whitespace-free token that also rejects `/`, `\` and `|`
    And the compact journal operation id is
      store_pull:<blake3(key\0request_digest)> with no user key or separator
      in the id
    When the same idempotency key/digest replays a completed pull
    Then the recorded StorePullReport is returned with idempotent_replay=true
    And reusing the key for a different request digest fails store.conflict
    And a live in-progress duplicate returns store.busy; a stale in-progress
      record after crash resumes under the same key while staging remains
    And a previous cancelled outcome is replayed typed as store.cancelled
    And a previous failed outcome is reopened under the same key and the pull
      re-executes (staging resume/cleanup applies) instead of replaying the
      recorded error; completed records still replay idempotent_replay=true
      (ADR-086)
    And the outer store.pull capability journal applies the same failed-record
      reopen only for store.pull; failed records for other capabilities keep
      replaying capability.idempotency_replay_failed (ADR-086)
    And executor-local store.pull capability requests derive a deterministic
      operation id from the local request key, closure, digest and ordered
      sources so retries are duplicates under the same key (ADR-086)
    And retries (retry_attempts) use bounded exponential backoff (100 ms
      base doubling to a 1 s cap) for retryable source/capacity errors;
      request_timeout_secs bounds lock waits/requests and path_timeout_secs
      bounds each path operation
    And CLI pull binds Ctrl-C to cooperative cancellation while MCP pulls
      have no external cancel trigger and use a fresh non-cancelled token
    And cancellation between chunks/pages yields store.cancelled and keeps
      staged chunks for resume; cancellation never interrupts mid-import

  Scenario: closure fetch, spooling and digest verification
    Then the client acquires the cross-process root flock under a bounded
      timeout and runs disk preflight on both the Nix-store filesystem and
      the staging/state/temp filesystem with configured min_free_bytes before
      spooling or downloading
    And it selects trusted, locally non-revoked/non-expired-key,
      non-quarantined sources in order and fetches signed closure pages into a
      bounded disk spool
    And the spool enforces cumulative max_closure_spool_bytes (spool plus
      fixed-width offset index) before writing and rechecks staging reserve/
      quota while pages stream
    And it validates every page (structure, signature, source trust, sorted
      unique entries, contiguous offsets, total path limit), recomputes the
      streaming closure digest and checks header/expected digest
    And a bad/corrupt/stale source is quarantined and the next source is tried
    And no path is imported before the complete closure graph is verified
    And a closure digest mismatch fails store.closure.mismatch; a source
      change between pages/requests returns store.closure.stale

  Scenario: disk-backed delta plan and dependency order
    Then the plan reads verified entries from the spool (JSONL entry spool +
      fixed-width index, disk-backed states/ready/dependency/edge structures,
      external edge sorting) and batches Nix path-info classification
    And cumulative plan metadata (state/count/edge/ready) is bounded by
      max_plan_metadata_bytes including a conservative 2x edge-byte peak and
      checked before downloads; SCC adjacency/reverse vectors remain in
      memory for the closure
    And locally valid paths with matching NAR hash/size are counted as
      already present and skipped
    And a locally valid path with a different NAR hash fails
      store.path.conflict before any transfer
    And missing/invalid paths are scheduled after references using
      deterministic Kosaraju SCC condensation; only reference-cycle groups
      fall back to sequential sorted-path execution before parallel
      scheduling resumes for unlocked dependents
    And independent ready paths run concurrently up to max_parallel_paths
      clamped to max_concurrent_transfers
    And synthetic deep-chain, wide-DAG and cyclic closures up to configured
      path limits plan without recursion blowup

  Scenario: disk and staging preflight
    Then missing NAR bytes plus staging overhead (largest parallel missing
      path sizes + 64 MiB) are compared against available bytes on both the
      Nix-store filesystem and the staging/state/temp filesystem, including
      configured min_free_bytes
    And staging quota used+reserved+missing must fit the effective quota;
      staging temp bytes count toward quota/stats and reservations are
      refcounted across operations
    And insufficient space fails store.disk_space or store.staging.quota
      before download; ENOSPC at any stage maps to store.disk_space and keeps
      verified staged chunks

  Scenario: per-path manifest, chunks, resume and fallback
    Given a missing path
    Then under a per-path flock lock the client rechecks local validity
    And it requests the manifest stream with scope core, path, expected NAR
      hash and published closure binding
    And it verifies manifest signature/source trust/metadata/Nix signatures/
      strict CA policy (including raw root-file content digest proof for flat/
      text CA paths) and reconstructed chunk map before using chunks
    And a fallback source must provide its own identically signed
      deterministic content/chunk map or fails store.manifest.mismatch
    And staged chunks are reused; missing chunk indices are fetched in bounded
      parallel batches (max_parallel_chunks, max_chunk_request_entries) and
      every chunk hash/length is verified into persistent staging; corrupt,
      truncated or missing staged chunks are evicted during assembly
    And retryable serving-capacity store.busy/store.rate_limited responses
      retry with bounded exponential backoff instead of failing immediately;
      a path that still fails with capacity busy after the inline retry
      budget is requeued within its path_timeout_secs deadline after sibling
      paths in the same batch finish and release serving capacity; completed
      sibling paths keep their imports and progress, and retries never hold
      serving permits while sleeping, quarantine a merely busy source, or
      starve ready paths
    And a corrupt chunk is removed, source quarantined, and remaining chunks
      are tried from the next source; without one it fails typed
    And reconnect/resume reports only chunks still missing and keeps staged
      progress

  Scenario: NAR assembly, strict validation and single-path import
    Then staged chunks are assembled in order into a temporary NAR and every
      descriptor length/hash and total nar_size plus NAR SHA-256 are verified
    And strict byte-oriented NAR parsing rejects empty/dot/dotdot/slash/NUL
      names and targets, traversal, padding, depth, entry and symlink errors
      before import while accepting valid non-UTF-8 names/targets
    And the shared Nix adapter imports exactly one path with full manifest
      metadata (path, references, deriver, Nix sigs, CA) into the local store;
      deriver metadata remains provenance and need not match optional local Nix
      store DB deriver values
    And the imported path is revalidated and pinned with a temporary GC-root
      lease immediately
    And temp NAR/staging references are released; cancellation never
      interrupts mid-import

  Scenario: final closure verification and report
    Then after all paths, exact local requisites equal the expected closure
      set and each path NAR hash/size, references and CA metadata matches the
      spool (local deriver metadata is provenance and may differ or report
      unknown-deriver)
    And a local path conflict in NAR hash/size, references or CA metadata
      fails store.path.conflict; deriver-only local differences are accepted
    And a persistent GC root is registered under roots/<sha256(root)>.root
      and temporary import pins are released
    And StorePullReport contains root, closure_digest, optional last source
      node id, paths_total/missing/imported/already_present,
      bytes_missing/downloaded, chunks_downloaded/reused, gc_root and
      idempotent_replay
    And reports/events/audit/metrics omit source tickets, credentials and
      secrets; tickets are public addressing metadata carried only in
      explicit closure/evidence references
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
      total_nar_bytes, owner, expires_at?} in published.json with a bounded
      membership index; load/merge/save is serialized under
      locks/published.lock flock and dropped-root reconciliation removes
      stale entries without replacing unrelated publications
    And explicit store serve and internal build/cache publications use
      [store.cleanup].published_root_ttl_secs; accepted build outputs stay
      published until TTL while rejected/unservable outputs release their
      publication
    And precomputed sorted membership pages serve published membership;
      startup and periodic maintenance (cleanup_interval_secs) clean staging/
      temp/stale leases, drop invalid/expired/stale published entries and
      re-verify roots by digest/counts
    And store_serve publishes explicit roots and returns ServedStoreClosure
      entries plus source_ticket when an endpoint is attached
    And the returned source_ticket and StoreClosureRef/pull-permit sources use
      the runtime endpoint's actual bound ticket (including a standalone serving
      range port), never the configured fixed port, and a configured local
      inventory peerEndpoint does not shadow/duplicate the runtime ticket
    And CLI store serve and MCP store_serve probe for a running local daemon
      and route publication through candidate capability store.serve, falling
      back to one-shot publication; a direct one-shot store serve publishes
      then exits while only a one-shot CLI context built through
      Governance::production_with_node_config_and_artifacts mounts the
      node-protocol server while running; a daemon reloads published.json at
      startup and serves it
    And a node without the store.serve capability or an unsigned key cannot
      serve signed pages/manifests (store.unavailable/store.trust.signature)

  Scenario: closure page serving
    Then an authorized peer requests a published root page
    And the server verifies the expected digest binding, serves pages from the
      precomputed sorted publication membership snapshot, revalidates root and
      entry membership pairs, sets serving_node_id before signing the page
      with the local node key
    And an expired/unpublished/stale/changed root fails store.not_found or
      store.closure.stale; expired roots are denied for chunk requests too

  Scenario: manifest serving with bounded cache and stale detection
    Then an authorized path/binding is checked against published membership
      and current local validity
    And the server acquires a temporary export GC-root lease, rejects an
      expected_nar_hash mismatch as store.manifest.stale, builds/reuses a
      signed manifest in a bounded manifest_cache_entries cache keyed by
      metadata hash (invalidated on local change) and streams header/pages
    And chunking uses deterministic FastCDC v1 so manifests for unchanged
      local NARs are reproducible
    And leases/resources are released on stream close/error/drop

  Scenario: chunk serving with verification and backpressure
    Then a chunk request resolves the current signed manifest by scope/path/
      manifest_hash and acquires export semaphore, temporary GC-root lease and
      a shared per-path export cache entry keyed (path, nar_hash, nar_size)
    And the cache keeps one verified full temporary NAR while any manifest/
      chunk stream for that path is open and removes it when the last user
      closes/drops; the NAR is exported/verified and requested indices are
      served in order after re-verifying each chunk hash/length
    And per-peer concurrency/bandwidth, global max_concurrent_exports/rate
      limits, 30-second stream write timeout and stream limits apply;
      temporary files/leases/permits release on close/error/drop
    And serving retains zero persistent chunks for core scope
    And store_path_served events and store_distribution metrics record chunks/
      bytes; denials record bounded store_path_denied events and metrics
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
      persistent import roots; locks/ holds root-<sha256(root)>.lock,
      path-<sha256(path)>.lock and published.lock; published.json holds
      published roots
    And no cache or artifact runtime/directory is required

  Scenario: staging quota, refcount and recovery
    Then acquire_operation checks concurrent transfer cap and reserves
      missing bytes against effective quota (max_bytes and/or disk percent
      with min_free_bytes) fail-closed; staging temp bytes count toward quota
      and stats and reservations are refcounted
    And identical staged chunks are shared/refcounted; put/read verifies
      hash/length and corrupt/truncated/missing files are discarded
    And persisted operation records carry owner/pid/expiry/needs/touched
      metadata; live chunk/ref usage is rebuilt from disk on startup
    And finish_success removes chunks referenced only by the imported path
      and reports reclaimed counts/remaining bytes; finish_failure keeps
      verified partial chunks until staging.ttl_secs
    And persistent startup keeps verified chunks until TTL, removes temp/
      orphan op debris non-destructively by dead pid/TTL and rebuilds the
      index; TTL cleanup expires ops/chunks and empty directories

  Scenario: locks and GC-root safety
    Then root/path/published flock locks are cross-process, retried to a
      bounded timeout (store.busy), crash-released by the kernel and never
      nested; staging .lock also serializes staging state updates
    And export/import leases use nix-store --add-root -r with derivation
      anchor handling so GC cannot collect leased paths; release is
      idempotent and temp links are removed; lease labels include pid
    And persistent roots are kept across restart; stale temporary link cleanup
      handles dead/aged leases by pid/TTL and leaves active leases intact
    And GC on source between closure pages and chunk requests fails closed
      and client retries/falls back; target GC during pull cannot collect
      imported pinned paths

  Scenario: cleanup limits
    Then [store.staging].ttl_secs expires operations/staged chunks,
      cleanup.temp_ttl_secs expires staging temp files and daemon request
      temp files, cleanup.stale_lease_ttl_secs expires temporary GC-root
      leases and cleanup.published_root_ttl_secs drives explicit store serve
      and internal build/cache publication TTLs
    And static serve_paths never expire; accepted build outputs remain
      published until TTL while rejected/unservable outputs release
    And startup/periodic catch-up temp/lease cleanup is bounded, idempotent
      and non-destructive; daemon periodic maintenance uses
      staging.cleanup_interval_secs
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
      (peer caps apply to core store and cache serving)
    And store.serve.enabled requires the store.serve capability
    And enabling store.pull requires [identity] (key_path or node_id) and
      [transport.iroh] enabled=true; builder roles (node.build or
      build.execute), build.execute capability nodes and GitOps pull targets
      require identity and Iroh, and the NixOS module asserts these
      preconditions for store.pull, target pulls, builders and build.execute
      nodes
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
      --node-config state and Ctrl-C cancellation, and emits the report
      schema
    And `nod store serve --root <store-path> [--root ...] [--approval-id ID]
      [--node-config PATH] [--flake PATH]` requires explicit roots (or uses
      configured serve_paths when omitted), routes to a running local daemon
      through candidate capability store.serve when available, otherwise
      falls back to one-shot publication; prints closure digests plus source
      ticket when the endpoint starts
    And a direct one-shot `nod store serve` publishes and exits without
      mounting a long-running server; the one-shot CLI runtime mount is
      provided when built through Governance with node config/artifacts and
      [store.serve].enabled
    And MCP store_serve similarly routes to a running local daemon via
      capability store.serve or uses one-shot fallback
    And `nod store optimize|push` remain CLI-only store operations

  Scenario: events, metrics, audit and errors
    Then store_pull emits operation_started/progress/finished plus
      store_path_pull_progress/completed/failed with safe path-hash/root/
      digest/code/detail fields (no tickets, raw path lists, credentials or
      secrets)
    And when invoked as a capability, store_pull forwards validated
      StorePathProgress through the capability progress callback with
      step=phase, a concise <=256-character bounded message and an optional
      percent (paths when known, else bytes; 0..=100), emitted as
      OperationProgress frames over the node protocol so long pulls keep the
      coordinator connection alive; CLI/MCP results and events are unchanged
    And store_serve emits store_path_publication_changed; serving emits
      store_path_served/denied; source failures emit
      store_path_source_quarantined/fallback
    And served/denied events omit tickets and secrets; denial events are
      bounded to at most one per peer per second and 100 globally
    And daemon JSON metrics include RuntimeMetrics.store_distribution
      counters/gauges (pulls_*, paths_*, bytes_*, chunks_*, served_*,
      denied, publications, quarantines, fallbacks, staging_bytes,
      active_exports) with bounded labels (path hashes, never tickets)
    And stable store.* codes map through NodError::StorePath/contract:
      store.invalid/store.path -> invalid_input; store.trust.*/store.denied ->
      auth; store.unavailable.feature -> unavailable non-retryable;
      store.unavailable -> unavailable retryable; store.timeout -> timeout;
      store.busy -> busy (retryable); store.rate_limited -> rate_limited;
      store.conflict -> conflict; store.staging.quota -> unavailable
      (non-retryable); store.cancelled -> deployment; other store.* ->
      deployment
    And error detail is bounded/control-free and never contains credentials
      or private keys; reports/events/audit/metrics omit tickets, and only
      explicit serve/closure outputs carry source_ticket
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
    And GitOps pull targets require store.pull capability plus identity and
      enabled Iroh transport; the target enforces [store.trust].trusted_nodes,
      pulls through store.pull with root/closure_digest/sources and verifies
      root/digest
    And rollback permits are populated from stored
      GitOpsHostRollout.current_closure_digest/current_store_sources
      provenance; with both present the worker delta-ensures/verifies the
      previous closure before exec.rollback, while old state without
      provenance leaves them empty/skips the optional preflight
    And GitOpsHostRollout.current_closure_digest/current_store_sources are
      persisted, carried across rollout and exposed in sync status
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
    And BuildStepResultAck.retain_outputs keeps accepted outputs' builder
      GC-root leases and serving references active across retained
      RebuildVerify acknowledgements until the final ack; rejected/unservable
      outputs release their publication; output publication TTL comes from
      cleanup.published_root_ttl_secs
    And cached build-output reuse verifies signed BuildOutputEvidence against
      plan trust and local identity, rebuilding legacy unsigned cached records
    And the coordinator verifies closure digest/NAR (remote streaming for
      RebuildVerify without import), materializes delta closures on
      TrustedBuilder/ContentAddressed, and compares canonical digests never
      timestamped manifest hashes
    And local/self target closure verification requires a bound store
      distribution service; an unbound runtime fails capability.precondition
      and a remote self-built target is verified on the target
    And BuildGraph/BuildPlan/BuildLease/BuildStepResult/message schema
      versions are 2, build campaign/builder state schema is 2 and feature
      build-graph-v2 is negotiated/rejected typed without fallback
    And builder role validation requires build.execute, adapters,
      identity/Iroh, store.serve capability and [store.serve].enabled (no
      artifacts requirement)
    And cross-node distributed graph builds with remote builders still require
      [artifacts] enabled for graph documents/opaque adapter content, failing
      typed artifact.unavailable during dispatch/remote transfer before
      lease/transfer otherwise (local-only graph dispatch remains possible);
      closures never require artifacts/cache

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
- Source serving uses a shared per-path export cache keyed
  `(path, nar_hash, nar_size)` that keeps one temporary NAR while any stream
  for that path is open and removes it when the last stream closes. The
  historical benchmark measured per-stream NAR export before this cache was
  added and was not re-run; that cost was measured CPU/disk overhead, not a
  correctness failure. Benchmark evidence is loopback/direct and local
  self-hosted relay, not WAN/public relay.
- Residual limits: per-root published membership entries and manifest chunk
  materialization remain in memory within their configured bounds; SCC
  adjacency/reverse vectors are in memory; publication ownership is
  root-keyed without per-consumer refcounts; some application modules still
  use direct filesystem I/O; MCP pulls have no external cancel trigger;
  retry backoff is fixed exponential (100 ms base, 1 s cap, no jitter or
  source-advertised capacity negotiation); existing rollout state lacks
  provenance until the next successful deployment; unacked retained build
  results persist until final ack/restart validation/state bounds.
- No automatic source rebuild on a missing path; no Nix daemon remote-store
  protocol; no external discovery/availability registry for core; no
  cross-node multi-writer state; cache/artifacts remain optional/disabled by
  default; old nodes/config/state/index are incompatible and fail typed.
  `tests/store_path_cli.rs` covers daemon reload, daemon-routed
  `store.serve`/`store.pull` over real Iroh, replay/leak checks and the
  one-shot CLI protocol mount; live CLI Ctrl-C and MCP live-daemon routing
  have no live end-to-end test.
