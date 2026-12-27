# nod — Generic Opaque Artifacts and `iroh-blobs` Specification

> Gherkin feature specification for ADR-066
> (`../adr/066-artifacts-iroh-blobs-and-nix-store.md`) as amended by ADR-084
> (`../adr/084-store-path-distribution.md`): the artifact plane carries only
> generic opaque content-addressed content (build graph documents, non-Nix
> adapter payloads, metadata/evidence blobs) with signed manifests, BLAKE3
> chunking/verification, `iroh-blobs` serving/pull, `cache_serve` allowlisting
> and `[artifacts]` configuration. Nix store closures are **not** artifacts;
> path-by-path closure transfer, `store.pull`/`store.serve` and Nix trust are
> specified in [store-path-distribution.spec.md](store-path-distribution.spec.md).
> Cache engine/tiers/trust remain in the cache specifications
> ([cache-engine-and-http.spec.md](cache-engine-and-http.spec.md),
> [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md),
> [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)).
> Scenarios are observable against the domain/application artifact services,
> integration tests and VM checks; no external network is required.

---

## Feature: Canonical signed opaque manifests and trust

```gherkin
@artifacts @manifest @adr-066
Feature: Generic artifacts are described by canonical signed opaque manifests

  Scenario: manifest describes content-addressed chunks
    Given an artifact with artifact_id (<=128 bounded token), open kind
      (core default `generic`; other validated ids carried opaquely),
      content_hash/size and contiguous chunks
    When the manifest is validated
    Then chunks have BLAKE3-256 hashes, lengths and offsets forming a
      contiguous index order summing to size_bytes
    And metadata entries are opaque and bounded (<=64 entries, <=128-byte
      keys, <=1024-byte values)
    And limits cap blob size (8 GiB default), chunk bytes (<=1 MiB), chunks
      (100000 default), chunk counts and canonical manifest bytes (64 MiB
      default)
    And the manifest contains no Nix store path, closure, NAR, Nix signature
      or vendor metadata fields
    And secret-like metadata is never included

  Scenario: manifest signing and verification
    Given a serving node keypair
    When a manifest is signed
    Then the signature covers canonical JSON excluding manifest_signature
    And verification requires serving_node_id to match the signer
    And a missing/tampered signature fails with SignatureInvalid / artifact.trust

  Scenario: trust policy on pull
    Then manifest signature is required when require_manifest_signature is
      configured
    And the serving node must be in trusted_nodes (empty denies signed pulls)
    And untrusted serving nodes, corrupt chunks/hashes and disk-space
      failures map to stable artifact.* codes
    And no Nix signature, Nix store path or closure completeness policy is
      interpreted by the generic artifact plane
```

---

## Feature: `iroh-blobs` generic data plane and local cache

```gherkin
@artifacts @blobs @adr-066
Feature: Generic artifacts move over iroh-blobs on the shared node endpoint and a local content-addressed cache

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
    And only explicitly exported generic artifacts and blobs are allowlisted
    And `cache_serve` is the catalog/CLI operation that allowlists cached
      generic artifacts/hashes for serving

  Scenario: transfer resumes and verifies chunks
    Given a partial transfer in the filesystem store
    When the same hash is fetched again
    Then the transfer resumes from cached chunks
    And every chunk is BLAKE3 verified; a mismatch removes the chunk and fails
      with artifact.hash_mismatch
    And parallel pulls are bounded by max_parallel_pulls (1..=64)
    And cancellation/backpressure is honored at safe points/stations
```

---

## Feature: Generic artifact export, pull and optional HTTP source

```gherkin
@artifacts @transfer @adr-066
Feature: Opaque bytes are exported, verified and pulled without Nix semantics

  Scenario: export bytes for generic content
    Given bytes for a build graph document or other opaque payload
    When ArtifactService::export_bytes runs
    Then it stores the bytes chunked in the local content-addressed cache
    And it builds/signs a generic ArtifactManifest and indexes it
    And it allowlists the manifest and chunk blobs for serving
    And no Nix store export/import or closure metadata is produced

  Scenario: pull verifies chunks and the complete payload
    Given a source descriptor and signed manifest or manifest hash
    When the artifact is pulled
    Then the operation journal deduplicates/returns recorded results
    And manifest/trust/signature/serving-node checks run before transfer
    And disk space preflight (`required_import_space`) runs before transfer
      and fails artifact.disk_space without partial data
    And only missing chunks are fetched in parallel and verified
    And the assembled payload's size/content hash are verified and returned
      to the caller (for example a build graph document)
    And store DB/permission/import failures are not part of the generic
      artifact plane

  Scenario: optional HTTP cache source
    Given `artifacts.http_cache.base_url` (http/https) and optional timeout
    Then a read-only HTTP content-addressed source adapter is registered
    And `iroh-blobs` remains the primary generic data plane
    And a missing/unreachable/corrupt source fails typed and falls back only
      when another source is configured by the caller
```

---

## Feature: `cache_serve` and `[artifacts]` configuration

```gherkin
@artifacts @capability @adr-066
Feature: cache_serve exposes cached generic artifacts and artifacts config is opaque-only

  Scenario: cache_serve exposes cached artifacts/blob hashes
    Given `cache_serve` with explicit artifact ids or blob hashes
    Then it rejects an empty list
    And it verifies cached generic manifests/chunks exist, allowlists them and
      returns served artifacts/hashes and the local source ticket
    And it does not interpret Nix store metadata or closures
    And it is policy/approval gated and audited
    And the `cache.serve` capability also gates retained Tier 2 namespace-cache
      peer serving when `[cache]` is enabled (ADR-072/073), while this
      operation remains the generic artifact-cache allowlist path

  Scenario: artifacts configuration is generic only
    Then `[artifacts]` defaults disabled with enabled, cache_dir, max_blob_bytes
      (8 GiB), max_chunk_bytes (<=1 MiB), max_chunks (100000),
      max_parallel_pulls (1..=64, default 4), max_manifest_bytes (64 MiB),
      require_manifest_signature (true), trusted_nodes and optional
      http_cache {base_url, timeout_secs}
    And cache_dir defaults to `<state.root>/shared/artifacts`
    And removed Nix closure fields (nix_store_root, max_closure_paths,
      require_nix_signatures, trusted_nix_public_keys, serve_store_paths) are
      rejected by strict config
    And invalid bounds/trust entries/urls are rejected at config load

  Scenario: store capabilities and closure flags are not artifact operations
    Then `store_pull`/`store_serve` pull/publish Nix store closures path-by-path
      per store-path-distribution.spec.md, not generic closure artifacts
    And `[artifacts].max_blob_bytes` never constrains store-path closure pulls
    And build graph documents use generic artifacts while Nix build outputs
      use BuildContentRef::StoreClosure (ADR-084)
```
