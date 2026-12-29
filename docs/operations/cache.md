# Self-Hosted Cache Operations Guide

This guide covers running `nod cache` self-hosted: deployment topologies,
network/firewall requirements, NixOS module usage, key lifecycle, backup and
restore, scrub/repair, quota/GC/pins, monitoring and troubleshooting. It
describes the implementation at the commit where it was written; contracts and
bounds live in ADR-072–074 (amended by ADR-084) and the three cache
specifications under `docs/spec/`. Cache is a capability/role preset on the
single `nod` binary — there is no separate cache service, no license gate, no
phone-home and no SaaS dependency. Cache now shares the `StorePathManifest`,
`store-path-v1` cache-scope wire framing, Nix/NAR/FastCDC/staging/GC
primitives and Nix signature/revocation verifier with core store-path
distribution (see [store-distribution.md](store-distribution.md)); its redb
index schema is version 2 and old v1 index/manifest objects are rejected
without migration.

## Deployment topologies

### Single node

- Set `[cache] enabled = true` (or `nod.node.cache.enabled = true`) and enable
  the cache capabilities you need (`cache.serve`, `cache.status`, `cache.peer`/
  `cache.prefetch` only if used, plus `transport.iroh` for peer operation).
- The same node holds Tier 0 (local Nix store), ephemeral Tier 1 staging,
  optional Tier 1b peer cache and Tier 2 retained cache under
  `<state>/shared/cache` (or `cache_dir`).
- Stock Nix clients need the opt-in HTTP frontend (`[cache.http] enabled =
  true` with an explicit `listen = "IP:port"`); nod nodes can use Iroh directly
  without opening TCP. Keep the HTTP listener bound to loopback/private
  network behind a TLS-terminating reverse proxy.
- Configure `[cache.quota]`, `[cache.scrub]`, signing keys and at least one
  trusted Nix public key/trusted builder if you serve stock Nix. Do not leave
  `allow_unsigned = true` in production.

### Dedicated cache node (Tier 2)

- One node per namespace (or separate nodes with independent namespaces; see
  S3 below for the single-writer discipline) with stable disk/storage,
  `[cache] enabled = true`,
  `cache.serve` enabled and quotas/pins/GC/signing configured.
- Clients use explicit `[peers.<cache>]` entries with the cache NodeId, Iroh
  endpoint ticket, `expected_capabilities = ["cache.serve"]` and
  `namespaces = ["<ns>"]`. Stock Nix clients use the cache node's opt-in HTTP
  endpoint (reverse-proxied TLS).
- Retention is authoritative only here (or in local Nix roots): pins/leases,
  closure-aware GC, quotas, build-through and optional S3 objects live on
  cache nodes. Tier 0/1/1b are best-effort.
- Optional S3-compatible storage: set `[cache.storage] backend = "s3"` and
  `[cache.storage.s3]` with endpoint/bucket/prefix/region/path-style and one
  credential reference mode (0600 files or environment variable names — never
  inline). The local disk still needs index, staging/temp and key state plus
  disk preflight headroom; the namespace index is designed for one writer per
  namespace and is rebuildable from bucket objects. Do not run two nodes as
  writers for the same namespace/prefix (the in-process lock is not a
  distributed lock). There is no multi-writer coordination/linearizability
  guarantee.

### Peer mesh and rollout waves

- Every node that should serve its local `/nix/store` for cache Tier 0 needs
  `[cache] enabled = true`, `transport.iroh.enabled = true`, `store.serve`
  capability and core `[store.serve] enabled = true`; the cache-specific
  store-path allowlist is `[cache.peer] allow_store_paths` (empty allows any
  valid local path in an authorized namespace) and explicit peer namespace
  grants are `[peers.<name>] namespaces = [...]` (no `namespaces` or
  `allow_store_paths` fields under `[store.serve]`). Tier 0 serves verified
  local paths on demand over `store-path-v1` cache scope under a temporary
  GC-root lease with zero persistent chunk copies. Core store-path serving
  uses the same `[store.serve]` config plus peer `store_serve = true` and
  published closure roots (see [store-distribution.md](store-distribution.md)).
- Peers are explicit: `[peers.<name>]` requires `node_id` (64-hex), an
  `endpoint` Iroh ticket and explicit `namespaces`; empty grants are
  default-deny. `expected_capabilities` determine the tiers offered by that
  peer (`store.serve` Tier 0, `cache.peer` Tier 1b, `cache.serve` Tier 2).
  Optional per-peer `max_concurrent_requests` (1..=256) and
  `max_bytes_per_sec` cap core and cache serving load; enabled peer tiers are
  bounded further by `[store.serve] max_concurrent_exports`/rate/bandwidth,
  `[cache.peer]` request-rate/bandwidth caps and `[cache.fetch]` limits.
  `[peers.<name>].store_serve = true` grants core store-path serving
  (independent of cache namespaces). Iroh endpoint tickets are public
  addressing metadata (node id plus addresses/relay), not private keys or
  credentials.
- Tier 1b (optional peer cache) is opt-in on nodes with spare capacity:
  `[cache.peer] enabled = true`, non-empty `namespaces`, hard
  `max_bytes`/`max_disk_percent`, `ttl_secs`, `max_manifests`,
  `eviction_policy = "lru" | "fifo"`, per-peer caps and capability
  `cache.peer`. It has no pins and eviction never affects correctness; content
  enters only through authorized prefetch/admission.
- Rollout-aware seeding: set `[cache.seeding] rollout_wave = N` on each wave
  node (and `wave_preference = true`, default), optionally `rollback = true`
  during a rollback window. Earlier-wave/previous-generation authorized Tier 0
  peers are preferred; Tier 2/upstream are deterministic fallbacks. Nodes
  record local Tier 0 availability after import (best-effort hint-port publish)
  and read TTL-bound hints from configured peers and coordinator snapshots
  (read-only; nodes never rewrite the coordinator snapshot). Hints never
  grant access.
- Coordinator-assisted rollouts: coordinator worker snapshots can carry
  `cache_availability` hints for online registered nodes (TTL clamped to
  3600 s, purged on offline/revocation/expiry). Provision the snapshot through
  the coordinator worker/harness; self-hosted deployments without a coordinator
  use explicit peer configuration and `cache prefetch` instead.
- Prefetch the delta to cache nodes or designated seed nodes before a wave:
  `nod cache prefetch --path <closure path> --target store` (or `--target
  tier1b` on a Tier 1b node). Target nodes fetch their own required closure via
  `nod store pull` (core closures) or `nod cache fetch` (cache sources).
  Nothing mirrors fleet closures automatically.

### Build-through topology

- Cache node: `[cache.build_through] enabled = true` with explicit
  `namespaces`, `[[cache.build_through.builders]]` entries (trusted builder
  `node_id`, explicit Iroh `endpoint` ticket, `capabilities` including
  `exec.build` and `store.serve`), `trusted_builders` in `[cache.trust]` when
  you want an additional namespace allowlist, allowlists/limits/timeouts as
  needed and `sign_outputs = true` if outputs should carry cache signatures.
  The cache node needs Iroh enabled, a node identity keypair and an outbound
  peer client (both from `transport.iroh`).
- Builder node: capabilities `exec.build` and `store.serve`, Iroh endpoint,
  core `[store.serve] enabled = true` (no namespace fields there), and a
  `[peers.<cache>]` entry with `namespaces = ["<cache namespace>"]` and
  `expected_capabilities` including `cache.fetch` (the builder must accept the
  cache node's cache-scope `store-path-v1` Tier 0 manifest/chunk requests).
  Policy must allow the cache node's `node:<hex>` principal to invoke
  `exec.build` and the cache node's policy/trust must accept the builder as
  trusted.
- Trigger only happens on an authorized Tier 2 `cache.serve`/fetch miss that
  carries a derivation hint: `nod cache fetch --path <path> --deriver
  <path>.drv` or peer manifest request metadata. There is no local implicit
  build and no SSH path. Failures are negative-cached for
  `negative_cache_ttl_secs` (bounded entries), rate/concurrency/timeout
  bounded and reported in `cache status` build-through metrics/events.

## Network, firewall and reverse proxy

- **Iroh (default nod transport)**: UDP only. Allow outbound UDP/QUIC to
  configured relay URLs and peer endpoints; inbound UDP is optional and only
  improves direct/holepunching. `[transport.iroh] relay_mode = "direct_only"`
  is the default; `"configured"` uses explicit HTTPS `relay_urls` with
  failover and optional absolute `relay_tls_roots` CA files for self-hosted
  relays; `"disabled"` uses no relay; public n0 relays are used only when
  `relay_mode = "default"` is explicitly set. No public relay is required for
  self-hosted operation; tests use loopback/direct and a local self-hosted
  relay only.
- **No inbound TCP by default**: peer serving and fetching use the existing
  Iroh endpoint (`store-path-v1` cache scope) — no new listener/port. The only
  opt-in inbound TCP listener is `[cache.http]` for stock Nix compatibility.
- **Opt-in HTTP frontend + TLS**: `[cache.http]` is plain HTTP (no built-in TLS
  or mTLS). Bind it to loopback/private network and terminate TLS at a reverse
  proxy; forward `Authorization` headers if using basic/netrc or bearer tokens;
  keep the auth file mode `0600` and hashed (`secret_hash` only). Set
  `read_policy = "authenticated"` unless public reads are intentional; writes
  are always authenticated. Use `max_body_bytes`, `rate_limit_per_sec`,
  `max_concurrent_requests`, `staging_ttl_secs` and reverse-proxy body/timeout
  limits. Do not expose the listener directly to untrusted networks.
- **TLS fallback transport** (`[transport.tls_fallback]`) is an outbound
  mTLS/HTTP2 fallback for the node protocol when UDP/QUIC is blocked; it is not
  used for the HTTP cache frontend and opens no listener.
- **Out-of-band**: node runtime installation, enrollment tokens, initial
  identity/trust distribution and rescue of unreachable nodes remain operator
  actions; SSH is not a nod transport and there is no `nod bootstrap`/
  `nixos-anywhere`/`disko`.

## NixOS module usage

The module (`nod.nixosModules.default`, options under `options.nod`) renders
`/etc/nod/node.toml` and one `nod-daemon` systemd unit with private/shared state
permissions, `UMask 0007`, `RuntimeDirectory=nod`, `StateDirectory`, and a PATH
without SSH packages. Example cache-node configuration:

```nix
{ config, lib, pkgs, inputs, ... }:
{
  imports = [ inputs.nod.nixosModules.default ];

  nod = {
    enable = true;
    roles = [ "cache" ];
    daemon = {
      enable = true;
      package = inputs.nod.packages.${pkgs.stdenv.hostPlatform.system}.default;
      flakePath = "/srv/nod";
      stateDir = "/var/lib/nod";
    };
    node = {
      state.root = "/var/lib/nod";
      capabilities.enabled = [
        "transport.iroh" "store.serve" "cache.serve" "cache.status"
        "cache.peers" "cache.fetch" "cache.push" "cache.verify" "cache.gc"
        "cache.pin" "cache.unpin" "cache.export" "cache.delete"
        "cache.rebuild" "cache.scrub" "cache.repair" "cache.keys"
      ];
      transport.iroh = {
        enabled = true;
        relayMode = "configured";
        relayUrls = [ "https://relay.internal.example" ];
        relayTlsRoots = [ "/etc/nod/relay-ca.pem" ];
      };
      peers.builder = {
        nodeId = "<64-lowercase-hex-builder-node-id>";
        endpoint = "nod-iroh:v1:<ticket>";
        expectedCapabilities = [ "exec.build" "store.serve" ];
        namespaces = [ "default" ];
        maxConcurrentRequests = 4;
        maxBytesPerSec = 1048576;
      };
      cache = {
        enabled = true;
        namespace = "default";
        compression = "zstd";
        defaultCompression = "zstd";
        signingKeyPaths = [ "/var/lib/nod/private/cache-2026.key" ];
        signing.primaryKey = "cache-2026-1";
        quota.maxBytes = 64 * 1024 * 1024 * 1024; # 64 GiB
        http = {
          enabled = true;
          listen = "127.0.0.1:8082";
          readPolicy = "authenticated";
          authFile = "/var/lib/nod/private/cache-auth.json";
        };
        scrub = {
          enabled = true;
          intervalSecs = 86400;
          verifyVariants = true;
          autoRepair = false;
        };
        peer.allowStorePaths = [ ];
      };
      store.serve = {
        enabled = true;
        servePaths = [ ];
        maxConcurrentExports = 4;
      };
    };
  };
}
```

Notes:

- Daemon peer serving requires the matching enabled capabilities
  (`store.serve` Tier 0/core, `cache.serve` Tier 2, `cache.peer` Tier 1b,
  `cache.prefetch` prefetch) in addition to config; the remaining cache
  capabilities advertise/route the catalog operations (and `cache.fetch` etc.
  for capability-based execution). CLI cache admin commands require
  `[cache] enabled = true` and policy authorization; they use the node config
  (`--node-config`/`NOD_NODE_CONFIG`/`/etc/nod/node.toml`).
- Cache manifests are the shared `StorePathManifest` (namespace external);
  index schema v2 rejects old `metadata.redb`/v1 manifests/objects. See
  Migration below.
- NixOS module assertions require non-empty namespaces when enabling peer
  prefetch/Tier 1b/build-through, at least one prefetch target, S3
  endpoint+bucket and exactly one credential mode for `s3`, and default S3
  fields when `backend = "local"`. `nod.node.state.root` must equal
  `nod.daemon.stateDir`.
- Secrets are never inline: signing keys and auth files are absolute private
  paths (0600), S3 credentials are file paths or environment variable names.
  `node.toml` is mode 0644, so never place key material in it.
- The unit runs as the `nod` service user by default; state dirs are `0750`
  root, `0700` private and `2770` shared (setgid), with `0660` shared files.
  Keep private signing keys/auth/S3 credential files `0600` owned by the
  service user.

## Key rotation and revocation runbook

Private signing keys are files referenced by `signing_key_paths` (absolute,
mode `0600`, `<name>:<base64>` Nix secret key). Public-only lifecycle state is
stored per namespace at `<cache>/keys/<namespace>.json` (`0660`, version 1,
atomic replace) and is reloaded per request. Editing node config or adding key
files requires restarting the daemon (the cache runtime is constructed at
startup; `nod daemon reload` reloads integrations/policy only).

Rotation (planned, no downtime for clients that trust both keys):

1. Generate the new Nix signing key with `nix key generate-secret --key-name
   cache-2026-2 > /var/lib/nod/private/cache-2026-2.key && chmod 600
   /var/lib/nod/private/cache-2026-2.key` (or your KMS/HSM workflow via the
   signer port). Derive the public key with `nix key
   convert-secret-to-public`.
2. Add the new public key to every Nix client's `trusted-public-keys` FIRST.
   Clients must trust both old and new keys during overlap.
3. Add the new key file path to `nod.node.cache.signingKeyPaths` (or
   `[cache] signing_key_paths`), keep the old key file listed, and restart the
   daemon so both keys are loaded. Verify `nod cache keys status --node-config
   /etc/nod/node.toml --json` lists both as `loaded`.
4. Start overlap: `nod cache keys rotate --new-key cache-2026-2 --node-config
   /etc/nod/node.toml` (add `--approval-id` if policy requires). The new key is
   primary; active keys remain ordered primary-first, and narinfos re-sign on
   read with all active keys. Verify a fetched narinfo carries `Sig:` lines for
   both keys and `nix store verify --trusted-public-keys ...` succeeds.
5. After every reader trusts the new key and caches/clients no longer depend
   on the old key, retire it: `nod cache keys retire --key cache-2026-1
   --node-config /etc/nod/node.toml`. Primary cannot be retired; old server
   signatures disappear from rewritten narinfos. You may remove the old key
   file from `signing_key_paths` and restart once retirement is complete.

Revocation (compromise/emergency):

- `nod cache keys revoke --key cache-2026-1 [--public-key
  cache-2026-1:<base64>] --reason compromised --node-config
  /etc/nod/node.toml` (add `--approval-id` as required). The key is removed
  from active/retired, a new primary is selected if needed, and the revocation
  is persisted and audited/emitted. Revoked signatures fail closed before
  serve/import/upstream trust/build-through; a revoked key cannot be rotated
  back in. If you pin `--public-key`, it must match the key name and any
  subsequent revocation must not disagree (`cache.keys.revoked_mismatch`).
- Generate/load a replacement key, distribute its public key to clients, and
  rotate to it. Remove the compromised private key file from disk and from
  `signing_key_paths`, then restart.
- Revoking a trusted external Nix key name also removes it from the effective
  trusted set; ensure another trusted key can verify required paths or those
  paths fail closed.
- Back up the private key files (encrypted, out of band) and
  `<cache>/keys/<namespace>.json`; `nod cache keys status` output contains no
  secret material and is safe to share.

## Backup and restore

- **What is authoritative:** content-addressed objects (local `chunks/`,
  shared `StorePathManifest` objects under `manifests/ns-<namespace>/...`,
  `variants/` or the configured S3 bucket prefix) and private signing keys;
  the redb metadata index (schema version 2) is rebuildable. Pins/conflicts/
  tombstones/metrics and public key lifecycle state are separate local/public
  metadata.
- **Export:** `nod cache export --destination /var/backups/nod-cache
  --node-config /etc/nod/node.toml` writes `export.json` (version 1 document
  with namespace record, manifests, chunk metadata, variants, pins, conflicts,
  tombstones and metrics), `manifests/<hash>.json`, `chunks/<encoded>.<codec>`
  and `variants/...`; when Tier 1b is enabled it also exports Tier 1b
  manifests/chunks under `peer-cache/<namespace>/`. Partition export outputs
  by namespace/trust domain. Export does not include private key files or
  auth/S3 credentials. `export.json` is a metadata/backup record; there is no
  automated import command, so pins/conflicts/tombstones/metrics in it must be
  reapplied manually if needed.
- **S3/object-store backup:** use your provider's bucket versioning/
  replication/backup tooling for the configured prefix, and keep the local
  metadata index/key state covered as above. Restoring objects into a bucket or
  a new local cache root with the same content-addressed keys is sufficient to
  rebuild manifest/chunk metadata; trust policy comes from the node config and
  quota/trust updates are applied on startup.
- **Local/object restore and index rebuild:** with the daemon stopped, restore
  the content-addressed object tree in its live layout (`chunks/<scope>/...`,
  shared `StorePathManifest` objects under `manifests/ns-<namespace>/...`,
  `variants/ns-<namespace>/...` or the same keys under the S3 prefix), key
  files (`0600`), `<cache>/keys/<namespace>.json`, node config and
  auth/credential references. Note `cache export` writes a flat backup layout
  (`manifests/<hash>.json`, `chunks/<hash>.<codec>`, `variants/...`) and there
  is no automated import command; rebuild a new cache by repushing/refetching
  paths or by placing exported objects under their live content-addressed keys.
  If `metadata.redb` is missing or corrupt, move it aside (it is rebuildable);
  starting the cache runtime recreates the empty index and namespace record.
  Then run `nod cache rebuild-index --reset --node-config /etc/nod/node.toml`
  to rescan and verify stored manifest/chunk objects (invalid objects are
  counted; objects with wrong canonical hash/namespace/signature are skipped).
  Recreate pins (`cache pin`) and run `cache verify`/`cache scrub`; Tier 1
  `stage/` and scratch `tmp/`/`staging/` are ephemeral and not backed up.
- **Migration from pre-ADR-084 cache state:** the index schema is now version
  2 and manifests are the shared namespace-free `StorePathManifest`; old
  `metadata.redb` v1 state and old v1 manifest objects are rejected
  (`cache.index_version` / strict manifest parse), not migrated. Remove the
  old cache state (or start a fresh cache directory), then rebuild by
  repushing/refetching the needed paths; `cache rebuild-index` only recovers
  valid current-format manifest objects. Old `cache-peer-v1` peers are
  incompatible: upgrade nodes together.
- **Backup checklist:** node config (`node.toml`), private signing key files
  (encrypted/out-of-band), `<cache>/keys/`, `export.json` + exported objects or
  provider-native bucket backup, auth file if HTTP is enabled (hashed secrets),
  S3 credential files/environment configuration, policy files and audit state
  per node. Never paste private keys, plaintext tokens or S3 secrets into
  logs; Iroh tickets are public addressing metadata, not secret credentials.

## Scrub, repair and schedule

- **Manual integrity scan (read-only):** `nod cache scrub [--path PATH ...]
  [--skip-variants] --node-config /etc/nod/node.toml --json`. It verifies
  manifests/canonical hashes/signatures, chunk encoding/raw hashes, NAR
  reconstruction, variants and object/index orphans; it reports issues/orphan
  counts and fails closed (non-zero exit) on findings. Safe to run at any time;
  it acquires the namespace lock per operation.
- **Repair (destructive, approval-gated):** first plan with `nod cache repair
  --dry-run ...`, inspect planned manifest rewrites/variant removals/chunk
  quarantines/orphan deletions/unavailable paths, then execute with policy
  approval (`--approval-id`) where required: `nod cache repair
  --node-config /etc/nod/node.toml`. Repair rewrites missing/corrupt manifest
  objects from verified redb index bytes, removes corrupt variants (regenerated
  lazily), quarantines/deletes corrupt chunk objects, deletes orphan manifest
  objects and isolated-pool orphan chunks, and marks unrecoverable paths
  unavailable via delete+tombstone. It does not refetch content; affected paths
  are recovered on a later fetch from peers/upstream, or repushed. If issues
  remain it returns an error.
- **Periodic schedule:** `[cache.scrub] enabled = true`,
  `interval_secs` (1..=2592000, default 86400), `verify_variants = true`,
  `auto_repair = false`. The daemon runs the scrub task on the interval (and
  stops it on graceful shutdown). `auto_repair = true` runs the repair routine
  automatically from the background task without per-run approval enforcement:
  enable it only when you accept automatic destructive repair within the
  namespace; otherwise keep it false and run approved manual repairs. Config
  changes require a daemon restart.
- **Alerts:** watch `scrub_runs`, `scrub_issues`, `scrub_repairs`,
  `scrub_quarantined`, `verify_failures`, `cache_scrub_completed` and
  `cache_repair_completed` (see Monitoring).

## Quota, GC and pin operations

- **Quotas:** `[cache.quota]` (`max_bytes`, `max_manifests`, `max_chunks`,
  `max_pins`) and `[cache.limits]` are hard fail-closed bounds checked before
  writes. `[cache.limits].max_chunks` defaults to 633,102 (aligned with
  `max_manifest_bytes` / minimum canonical chunk descriptor size); the quota
  `max_chunks` remains 1,000,000. Staging (`[cache.stage]`) and Tier 1b
  (`[cache.peer]`) have their own quotas/eviction. S3 object storage still enforces namespace quotas in
  metadata; `available_bytes` preflight checks the local filesystem (staging/
  temp/state), not bucket capacity. `nod cache status --json` reports
  `used_bytes`, `quota`, `available_bytes`, counts and `metrics`.
- **Fetch source order:** after checking the local Nix store and resuming
  Tier 1 staging, verified chunks in the local namespace Tier 2 index are
  staged first (recorded as a Tier 2 source with no node id), then remote
  peers/upstream are tried in the order earlier-wave/previous-generation Tier
  0, other Tier 0, Tier 1b, Tier 2, explicit upstream HTTP, load-capped peers.
  Quarantined sources are skipped for `quarantine_secs`.
- **Inspect before collecting:** `nod cache gc --dry-run --node-config
  /etc/nod/node.toml --json` returns a plan with retained manifests (reason
  `pin`, `closure`, `grace`, pending uploads), collectable manifests/chunks/
  variants, missing-reference diagnostics and `bytes_reclaimable`. Tune
  `[cache] gc_grace_secs` or `--grace-secs` to protect recently pushed paths;
  GC never deletes unexpired pins/leases, closures of pinned paths or chunks of
  active upload transactions.
- **Execute GC:** `nod cache gc --node-config ...` (destructive approval where
  policy requires) commits metadata before physical deletion
  (commit-before-delete). If physical deletion fails, metadata remains
  committed and the command reports `cache.gc_cleanup`; run `cache repair` or
  `cache rebuild-index`/`cache scrub` to reconcile orphans. GC and deletes are
  audited and emit events.
- **Pins:** `nod cache pin --path /nix/store/... [--no-closure] [--owner
  LABEL] [--kind manual|generation|rollout|desired_state] [--ttl-secs N]`.
  Pins apply only to Tier 2/namespace metadata; the path must exist in the
  namespace. Keep the previous generation pinned for rollback (`--kind
  rollout` or `generation` with a TTL or explicit unpin) until rollout success
  plus grace; unpin with `cache unpin --id UUID...` or `--path`/`--owner`.
  Tier 1b has no pins; staging and Tier 1b are not retention authorities.
- **Delete:** `nod cache delete --path /nix/store/... [--reason R]
  --node-config ...` or `--namespace-delete` removes metadata/physical objects
  and writes tombstones; use for explicit tenant data deletion and compliance
  rather than waiting for GC. Delete affects only the configured namespace's
  cache engine (and clears Tier 1b namespace data when deleting a namespace).
- **Tier 1b/peer-cache operations:** `nod cache prefetch --path PATH
  --target tier1b` fills Tier 1b under hard quota and LRU/FIFO eviction;
  `cache peers --json` exposes `tier1b` quota/used/evictions/quota_rejects/
  hits/misses/active_reads and `load` per peer; `cache peers`/status include
  `fallback_reasons`. `cache delete --namespace-delete` and `cache
  rebuild-index` carry Tier 1b clear/rebuild hooks where enabled.

## Monitoring, metrics and labels

- **Status/peers JSON:** `nod cache status --json` and `nod cache peers --json`
  are the supported observation surfaces (catalog operations `cache_status`/
  `cache_peers`). `cache status` reports namespace/chunk pool/quota/counts
  (manifests, chunks, encoded chunks, variants, pins, active uploads,
  conflicts, used/available bytes), usage `metrics` (requests, uploaded/served/
  dedup bytes, chunks written/dedup, GC runs/reclaimed, conflicts,
  verify_failures, scrub_runs/issues/repairs/quarantined), `http_listen`,
  `tier0`, `staging`, `tier1b`, `seeding` and `build_through`. `cache peers`
  adds configured peer grants/status, active availability records, per-peer
  load (`active_requests`, limits, rate_limited, busy, requests/bytes served,
  failures), quota and metrics.
- **Events and audit:** the daemon event journal receives typed cache events
  (`cache_upload_committed`, `cache_conflict_rejected`, `cache_gc_finished`,
  `cache_pin_changed`, `cache_data_deleted`, `cache_tier0_exported|failed`,
  `cache_stage_evicted`, `cache_peer_denied`, `cache_peer_cache_evicted`,
  `cache_peer_fallback`, `cache_fetch_completed`, `cache_prefetch_completed`,
  `cache_build_through_completed|rejected|failed`, `cache_keys_rotated|retired`,
  `cache_key_revoked`, `cache_scrub_completed`, `cache_repair_completed`), which
  can be consumed via `nod daemon events`/event-notify; cache operations are
  audited as operation `cache` in the signed audit chain (`nod audit --verify`).
  Usage/metering events are emitted through the `CacheUsageSinkPort`; the
  self-hosted runtime binds the no-op sink (a hosted service can bind a sink),
  so rely on events/audit/CLI JSON for self-hosted monitoring. `nod daemon
  metrics --format prometheus` exposes daemon runtime counters
  (cycle/host/provider/gate/event/permit/rollout), not cache counters.
- **Labels/privacy:** event/load/source metrics use safe labels — namespace,
  tier (`tier0`/`tier1`/`tier1b`/`tier2`/`upstream`), peer node id (64-hex),
  fixed fallback-reason labels (`stale_hint`, `quarantined`, `unreachable`,
  `corrupt`, `unauthorized`, `load_capped`, `not_found`), fixed eviction
  reasons and store-path hashes for events; no per-path high-cardinality
  metric labels or tenant secrets. Scrub/verify reports list store paths in
  operator output; treat them as operational metadata. Never log key material,
  tokens or S3 secrets.
- **Suggested alerts:** quota usage approaching max, `conflicts` increasing,
  `verify_failures`/`scrub_issues` > 0, `tier0_failures`/`peer_denied`,
  `corrupt_chunks`/`quarantined_chunks`, `tier1b_quota_rejects`, build-through
  failures/timeouts/negative cache spikes, `cache_stage.quota`/staging cleanup
  evictions, revoked key events, S3 errors, staging/tier1b used vs quota.

## Troubleshooting

| Symptom | Likely cause and action |
|---|---|
| `config` error "cache is disabled" | Set `[cache] enabled = true` in the node config used by the daemon/CLI; restart after config changes. |
| HTTP 401/403 | Check auth file exists mode `0600`, JSON version 1, SHA-256 hashed secrets, namespace list and `read`/`write` permissions; `read_policy`; reverse proxy forwarding `Authorization`; writes always need auth. |
| HTTP 404 on narinfo/NAR | Store path not in the configured namespace, wrong compression/URL, or not yet pushed; check `cache status`, `cache verify`. |
| HTTP 409 "NAR not staged" | Stock Nix PUT narinfo before NAR, staging expired, or hash/conflict; retry Nix's PUT order; check PUT NAR body fully uploaded. |
| HTTP 413/429/503/507 | Exceeded `max_body_bytes` / rate limit / concurrent limit / namespace quota; adjust limits, back off or reclaim quota. |
| `cache.conflict` | Same store path with a different NAR hash. Check build reproducibility/inputs; conflict recorded in `cache status` conflicts/event; do not disable conflict guard casually. |
| `cache.proof_of_possession` | Metadata-only/dedup push lacked proof; use normal streamed push/HTTP PUT or provide proof. |
| `artifact.trust` / `cache.trust.nix` / `cache.closure` | Missing/untrusted manifest or Nix signature, untrusted builder, revoked key or incomplete closure; inspect `cache keys status`, `[cache.trust]` and client trust policy. |
| `artifact.limit` / `artifact.disk_space` | Quota/limit exceeded or disk preflight failed; run GC/delete, raise quota, free disk/local state space (also for S3 staging). |
| `cache.stage.quota` | Staging hard quota reached; reduce concurrent transfers, increase `[cache.stage] max_bytes`/disk, let TTL cleanup run after failures. |
| Peer fetch fails/falls back | Check explicit `[peers.<name>]` grants (namespaces + expected capabilities), NodeId/endpoint ticket, Iroh UDP/relay reachability, remote `store.serve`/`cache.serve` enabled, quarantine backoff (`quarantine_secs`), and `cache peers` load/fallback reasons. |
| `cache.peer_cache.quota` | Tier 1b hard quota/manifest bound cannot fit; eviction is deterministic, no pins; raise `[cache.peer] max_bytes`/`max_manifests` or accept fallback to Tier 2. |
| Build-through fails/not triggered | Requires authorized Tier 2 miss with deriver hint, `[cache.build_through]` enabled/namespace allowed, configured builder and `trusted_builders` when set, builder `exec.build`+`store.serve` capabilities, builder namespace grant to cache node, policy allowing cache node `exec.build`, and enough builder/target disk (`min_free_bytes`). Check negative cache TTL and status metrics/events. |
| Key command errors | Key must be loaded via `signing_key_paths` (0600, valid Nix secret key), not retired/revoked; primary cannot be retired; restart after config changes; check contracts `cache.keys.*`. |
| `cache verify_failed`/`cache.scrub_failed` | Findings reported in report; inspect `cache scrub`, then dry-run/approve `cache repair`; refetch/repush unavailable paths; verify key trust/signature policy. |
| S3 errors (`cache.s3.*`) | Check endpoint origin (no path/query/userinfo), bucket/prefix/region/path_style, exactly one credential mode (0600 files or env vars), retry/timeouts, conditional/ETag/read-your-writes; ensure only one writer per namespace prefix; remember local disk preflight/staging still needed. |
| `cache.index_version`/index corruption | Stop daemon. For old v1 state or old manifest objects, purge the cache state and repush/refetch (no migration); otherwise move aside `metadata.redb`, restore current-format objects/key state/config, start cache runtime to recreate the empty index, and run `cache rebuild-index --reset`. Preserve key files and `keys/` state. |
| `nod cache serve` does nothing for peer clients | That leaf is the ADR-066 generic artifact allowlist (`--artifact-id`/`--hash`), not namespace Tier 2 or core store-path serving; enable `[cache]` + `cache.serve` and grant peers `namespaces`, or use `[store.serve]`/peer `store_serve` for core store paths. |

## Limits and deferrals

- Cache HTTP is a plain listener; TLS/mTLS termination is expected at a
  reverse proxy. No certificate/auth managed by nod for HTTP TLS.
- Only `zstd` and `none` compression are supported; xz and bzip2 are not.
- S3-compatible storage is verified against a deterministic offline test
  server and shared conformance suite, not a real cloud service; single-writer
  per namespace, rebuildable index, no multi-writer S3 coordination or
  linearizability claim.
- No public discovery/DHT/mDNS, no public relay dependency (public n0 relays
  only with explicit `relay_mode = "default"`), no SSH, Iroh is the only peer
  transport, and no fleet-wide replication or persistent chunk cache on normal
  nodes by default.
- No cargo-fuzz workspace or long soak in the normal gate (deterministic
  property tests and a seeded fuzz harness exist), no public-relay/WAN
  benchmarks, no background rechunk/repack, no transparency log and no
  automatic repair refetch.
- No SaaS API/billing/UI/tenant provisioning in core; namespaces and generic
  ports are SaaS-ready for a separate future service.
- Core Nix closure transfer is now store-path distribution (ADR-084); see
  `docs/operations/store-distribution.md` and `docs/spec/store-path-distribution.spec.md`.
- See `docs/architecture/cache-positioning.md` for the comparison with existing
  Nix caches and the full limits list.
