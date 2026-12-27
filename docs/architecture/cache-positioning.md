# Cache Positioning, Comparison and Limits

## What `nod cache` is

`nod cache` is a self-hosted, namespace-scoped Nix binary cache and peer cache
built into the single `nod` node runtime (ADRs 072–074). It combines:

- a content-addressed FastCDC/BLAKE3 chunk store, the shared canonical signed
  `StorePathManifest` (namespace external) and Nix narinfo, an embedded
  rebuildable `redb` index (schema version 2), local sharded storage and
  optional S3-compatible object storage;
- an explicit, opt-in Nix HTTP binary-cache frontend for stock Nix read
  (`substituters`, `nix copy --from`, `nix build`) and write (`nix copy --to`
  PUT staging + atomic narinfo commit) compatibility;
- an Iroh-native peer path (`nod-node/1` `store-path-v1` messages, cache scope,
  shared with core store-path distribution) with no inbound port, explicit peer
  grants, verified streams and fallback source selection;
- storage tiers: Tier 0 on-demand local Nix-store serving (zero extra
  persistent bytes, GC-root leases), Tier 1 bounded ephemeral staging, opt-in
  Tier 1b bounded evictable peer cache (no pins) and Tier 2 retained cache
  nodes/object storage;
- rollout-aware seeding/availability hints, source selection, explicit
  prefetch/fetch and policy-gated `exec.build` build-through;
- integrated governance: namespace trust policy, Nix/manifest signatures,
  conflict guard, proof-of-possession, key rotation/retirement/revocation,
  policy/approvals, audit chain, events, usage accounting and optional S3
  storage with scrub/repair.

It is a capability/role preset on the unified node runtime, not a separate
daemon or binary, and core contains no vendor/platform/SaaS logic.

## Honest comparison

| System | Main model | Where `nod cache` differs | What existing systems still do better / outside nod |
|---|---|---|---|
| Nix HTTP binary cache (stock Nix, `file://`/`http(s)://`/`s3://`) | Nix reads a standard HTTP binary cache; `nix copy --to http(s)://` writes via PUT | nod exposes a compatible opt-in HTTP read/write endpoint plus an additional Iroh-native chunk mesh and fleet/rollout integration sharing one store/index/trust model | Stock Nix HTTP is the baseline protocol; nod does not replace Nix store semantics or invent a Nix-incompatible client protocol. Stock HTTP clients download whole (compressed) NARs and cannot use chunk-level dedup/parallel chunk fetch |
| `nix-serve` / Harmonia-style HTTP store servers | Simple HTTP serving of a Nix store/cache | nod adds write path, namespaces, quotas/GC/pins, signing-key lifecycle, trust/conflict/proof-of-possession, peer tiers, rollout seeding, build-through and audit | Those tools are smaller/simpler to operate for a single read-only HTTP cache node and do not aim at fleet orchestration |
| Attic | Self-hosted Nix binary cache with FastCDC content-defined chunking, chunk-level dedup, additional codecs (e.g. xz), local/S3 backends, SQLite/Postgres metadata, multi-tenant restricted views, three-tier GC, server-side managed signing and optional proof-of-possession; HTTP-only proxy/push model | nod mirrors content-defined chunking, chunk-level dedup, S3/local storage, three-tier GC and signing/PoP, and adds: standard Nix HTTP write path for stock clients, Iroh-native P2P chunk mesh/tiers, zero-storage Tier 0 local-store serving, rollout-aware seeding/prefetch, build-through via `exec.build`, conflict guard and nod policy/audit/capability integration | Attic has broader codec support (e.g. xz), an established multi-tenant hosted-style model and HTTP proxy deployment; nod supports only zstd/none, has no xz/bzip2, and native chunk benefits require nod nodes |
| Cachix-style hosted cache | Hosted binary-cache service with its own push CLI | nod is self-hosted-first, keeps the same local/Iroh tiers and governance without a hosted dependency, and leaves hosted SaaS (multi-tenant portal/auth/billing/UI/DB) to a future separate service consuming generic ports | Hosted services offer managed operations/billing/UI/global delivery that this repository deliberately does not implement |

### Genuine differentiation (not "FastCDC + S3 + GC" alone)

FastCDC, chunk dedup, S3 and GC are established by existing caches. nod's
differentiators are:

1. **Dual frontend, one store**: stock Nix clients can substitute and push over
   the standard HTTP binary-cache protocol (opt-in) while nod nodes use the
   Iroh-native chunk mesh, sharing one manifest/chunk store, index and trust
   model.
2. **Iroh-native peer tiers**: verified streaming, multi-source fetch,
   explicit grants, no inbound port for peer transport, and bounded/opt-in
   tiers (Tier 0 zero-storage serving, Tier 1 staging, optional Tier 1b, Tier 2
   retention) instead of fleet-wide mirroring.
3. **Fleet/rollout awareness**: earlier-wave and previous-generation Tier 0
   peers as zero-storage seed sources, TTL-bound availability hints,
   deterministic source selection with fallbacks, explicit prefetch and
   policy-gated `exec.build` build-through — wired into the same deployment
   engine and coordinator library.
4. **Governance/trust integration**: namespace trust policy, Nix/manifest
   signatures, conflict/reproducibility guard, proof-of-possession, signing-key
   rotation/retirement/revocation, policy/approvals, signed audit chain,
   events and usage accounting.
5. **Namespaces/tenancy and ports from day one**: every object/operation is
   namespace-scoped, security material comes through injectable ports, and
   export/delete/rebuild/usage events exist in core so a hosted service can be
   added later without forking or rewriting cache logic.

## Explicit limits and deferrals

- **Compression:** only `zstd` and `none`; no xz or bzip2. Narinfo always emits
  `Compression` explicitly; clients sending/omitting unsupported compression
  fail closed.
- **HTTP/TLS:** the opt-in HTTP listener is plain HTTP. TLS/mTLS termination is
  not built in; deploy a reverse proxy. It is off by default and is the only
  opt-in inbound TCP listener in nod.
- **No SaaS product:** no hosted multi-tenant API, tenant provisioning, OIDC/
  SAML/MFA, billing/quota portal, UI or database/queues in this repository.
  Namespaces/ports are SaaS-ready for a separate future service.
- **S3 semantics:** optional S3-compatible object backend is verified against
  a deterministic offline test server and a shared storage conformance suite;
  no real cloud S3 tests are in the gate. A namespace index is designed for a
  single writer per namespace (deployment invariant for shared storage) and is
  rebuildable; there is no distributed lock, multi-writer S3 coordination,
  linearizability claim or automated multi-node failover for one namespace.
- **Discovery/transport:** no public discovery, DHT or mDNS; peers and
  availability hints are explicit/configured or coordinator-snapshot-bound.
  Iroh is the only peer transport, no SSH exists, and peer caching benefits
  require nod nodes (stock Nix only sees the HTTP frontend). There is no
  fleet-wide replication and no persistent chunk cache on normal nodes by
  default (Tier 1b is opt-in).
- **Retention:** only Tier 2 or explicit local Nix roots guarantee retention;
  Tier 0/1/1b are best-effort, Tier 1 staging is cleaned after import and
  Tier 1b has hard quotas/no pins.
- **Scrub/repair:** scrub is non-destructive; repair is approval-gated for
  catalog calls and can rewrite manifest objects, remove corrupt variants,
  quarantine corrupt chunks, clean isolated orphans and tombstone unrecoverable
  paths, but does not automatically refetch content (it refetches on demand
  later). `auto_repair` in the periodic schedule is an explicit operator opt-in
  and runs without per-run approval.
- **Verification scope:** tests cover loopback/direct Iroh and a local
  self-hosted relay; no public relays, WAN/SLA benchmarks or OS-level
  NAT-rebinding/CGNAT/IPv6-only harnesses. There is no cargo-fuzz workspace or
  long soak campaign in the normal gate (deterministic property tests and a
  seeded fuzz harness exist).
- **Backup/restore scope:** `cache export` writes a version 1 metadata
  document plus manifest/chunk/variant objects (and Tier 1b objects when
  enabled); there is no automated import command, and index state is rebuilt
  with `cache rebuild-index`.
- **No background rechunk/repack**, no transparency/provenance log beyond
  signed manifests/audit, no automatic background chunk refetch, and no legacy
  format compatibility/migration layer (index schema is version 2 and old v1
  index/manifest objects are rejected, not migrated; purge/rebuild or
  repush/refetch).

See `docs/operations/cache.md` for deployment, firewall, key, backup, scrub,
quota/GC and troubleshooting operations, and
`docs/operations/store-distribution.md` for core store-path distribution
(ADR-084) that shares the manifest/chunk/NAR/staging/GC/trust primitives.
