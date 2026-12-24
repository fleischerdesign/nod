# nod — Content-Addressed Artifacts, `iroh-blobs` and Nix Store Transfer Specification

> Gherkin feature specification for ADR-066
> (`../adr/066-artifacts-iroh-blobs-and-nix-store.md`): manifests, chunking/
> verification, trust policy, `iroh-blobs` serving/pull, Nix NAR export/import,
> `store.pull`/`store.serve`/`cache.serve` artifact capabilities and
> `[artifacts]` configuration. Scenarios are observable against
> domain/application artifact services and integration tests with real Nix
> stores; real network is not required. The I10 namespace cache engine, tiers,
> HTTP frontend, peer serving, rollout seeding, build-through, key lifecycle,
> S3 storage and scrub/repair are specified in
> [cache-engine-and-http.spec.md](cache-engine-and-http.spec.md),
> [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md)
> and
> [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)
> (ADR-072–074).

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
    And the `cache.serve` capability also gates retained Tier 2 namespace-cache
      peer serving when `[cache]` is enabled (ADR-072/073), while this
      operation remains the artifact-cache allowlist path

  Scenario: artifacts configuration
    Then `[artifacts]` defaults disabled with bounded limits, signature/trust
      defaults, trusted nodes/Nix public keys, explicit serve_store_paths and
      optional http_cache
    And cache_dir defaults to `<state.root>/shared/artifacts`
    And invalid bounds/trust entries/urls are rejected at config load
```

---

## Feature: Cache extension pointer (I10)

The namespace cache engine and its tiers are a separate active specification
built on this artifact data plane:

- [cache-engine-and-http.spec.md](cache-engine-and-http.spec.md) — ADR-072:
  FastCDC/BLAKE3 two-level chunks, canonical manifests/narinfo, redb index,
  local/S3 storage, namespaces, opt-in Nix HTTP frontend and catalog/CLI.
- [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md)
  — ADR-073: Tier 0/1/1b/2, explicit peer grants, Iroh cache-peer protocol,
  rollout-aware seeding/availability hints, source selection and prefetch.
- [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)
  — ADR-074: trust/signatures/conflict/PoP, policy-gated build-through,
  signing-key rotation/revocation, optional S3 compatibility semantics and
  scrub/repair.

This ADR-066 specification remains the contract for the `iroh-blobs` artifact
data plane, Nix store export/import, `store.pull`/`store.serve`/`cache.serve`
artifact operations and `[artifacts]` configuration.
