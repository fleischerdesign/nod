# Core Store-Path Distribution Operations Guide

This guide covers deploying and operating nod's core path-by-path Nix store
closure distribution (`store-path-v1`, ADR-084). It moves closures between nod
nodes over the existing Iroh endpoint, shared with the optional cache engine
and used by GitOps, pull permits and distributed build. `[cache]` and
`[artifacts]` are not required for closure transfer; both stay disabled by
default.

## What moves and what does not

- **Core store-path distribution** moves Nix store closures path-by-path:
  signed paginated closure graphs identify the closure, signed per-path
  `StorePathManifest`s describe NAR metadata/chunks, and only store paths
  missing locally are requested and imported. There is no whole-closure
  artifact and no closure-wide byte cap; per-path/chunk/closure-path bounds
  are configurable.
- **Generic artifacts** (`[artifacts]`, `iroh-blobs`) are only for opaque
  content such as distributed build graph documents, non-Nix adapter
  payloads and metadata/evidence blobs. `nod cache serve` remains the
  generic artifact-cache allowlist operation.
- **Optional cache engine** (`[cache]`) keeps namespace-scoped Tier 1b/Tier 2
  storage, HTTP compatibility, S3, pins/GC, build-through, signing keys and
  scrub/repair. Its Tier 0 serving and peer protocol now reuse core store-path
  primitives and `store-path-v1` cache scope.
- No SSH, TCP listener, public DHT or new ALPN is added. All peer traffic uses
  the node's existing `nod-node/1` Iroh endpoint (direct/LAN, configured
  relay or optional outbound TLS fallback).

## Required configuration

Node configuration is strict (`deny_unknown_fields`). Core distribution is
configured under `[store]`:

```toml
[identity]
key_path = "/var/lib/nod/private/node.key"
node_id = "<64-lowercase-hex-node-id>"

[transport.iroh]
enabled = true
relay_mode = "direct_only"   # or "configured" with relay_urls

[capabilities]
enabled = ["store.pull", "store.serve", "transport.iroh", "exec.status"]

[store]
# optional custom local store root passed as `--store`
# nix_store_root = "/nix/store"
# optional absolute shared state dir (default <state.root>/shared/store)
# state_dir = "/var/lib/nod/shared/store"

[store.serve]
enabled = true                  # required for core serving + store.serve capability
serve_paths = []                # static roots published at startup
max_concurrent_exports = 4      # 1..=64
max_requests_per_sec = 0        # global; 0 = unlimited
max_bandwidth_bytes_per_sec = 0 # global; 0 = unlimited
manifest_cache_entries = 256    # 1..=4096
# temp_dir = "/var/lib/nod/tmp/store"

[store.trust]
trusted_nodes = ["<source-node-id>"]  # empty denies all pulls
trusted_nix_keys = []                 # "<name>:<base64>", unique names
revoked_nix_keys = []                 # "<name>" or "<name>:<base64>"; wins over trust
require_manifest_signature = true
require_nix_signatures = true         # set false explicitly for unsigned local build outputs
content_addressed_exempt = true

[store.limits]
max_chunk_bytes = 1048576       # <= 1 MiB
max_chunks = 2532409            # effective bound also clamped to max_manifest_bytes / 106
max_manifest_bytes = 268435456
max_nar_bytes = 0               # per-path guardrail only; 0 = unlimited
max_closure_paths = 1000000
max_references_per_path = 100000
max_closure_page_entries = 1024
max_chunk_request_entries = 64
max_closure_spool_bytes = 268435456   # cumulative closure spool + offset index
max_plan_metadata_bytes = 536870912   # cumulative closure plan metadata

[store.transfer]
max_parallel_paths = 2          # 1..=16
max_parallel_chunks = 8         # 1..=64
max_sources = 8                 # 1..=8
request_timeout_secs = 30
path_timeout_secs = 3600
quarantine_secs = 60
retry_attempts = 2

[store.staging]
max_bytes = 0                   # 0 = disk-percent budget only (hard cap when > 0)
max_disk_percent = 50           # 1..=90
min_free_bytes = 1073741824
ttl_secs = 3600
max_concurrent_transfers = 4
cleanup_interval_secs = 30

[store.cleanup]
temp_ttl_secs = 3600
stale_lease_ttl_secs = 86400
published_root_ttl_secs = 86400
```

Enabling `store.pull` requires valid `[identity]` (`key_path` or `node_id`)
and `[transport.iroh] enabled = true`. Builder roles (`node.build` or
`build.execute`), `build.execute` capability nodes and GitOps pull targets
require the same identity/Iroh preconditions; the NixOS module asserts them
for `store.pull`, target pulls, builders and `build.execute` nodes.

Serving authorization is default-deny. A source node only serves core scope to
an authenticated peer explicitly granted in its own config:

```toml
[peers.target-a]
node_id = "<target-node-id>"
endpoint = "nod-iroh:v1:<target-ticket>"   # optional for outbound peer config
store_serve = true                          # grant core store-path serving
max_concurrent_requests = 8                 # 1..=256, applies to core/cache serving
# max_bytes_per_sec = 1048576               # optional bandwidth cap, core and cache serving
```

`[peers.<name>].namespaces` is cache-only; `[store.serve]` no longer carries
`namespaces` or `allow_store_paths`. For cache Tier 0, use cache peer namespace
grants plus `[cache.peer].allow_store_paths` (see
[Operations cache guide](cache.md)).

Removed strict fields are rejected at load from both TOML and the NixOS
module: `[artifacts].nix_store_root`, `max_closure_paths`,
`require_nix_signatures`, `trusted_nix_public_keys`, `serve_store_paths`;
`[store.serve].namespaces` and `allow_store_paths`.

### NixOS module

The module exposes the same options under `options.nod.node.store.*` (for
example `store.serve.enabled`, `servePaths`, `store.trust.trustedNodes`,
`trustedNixKeys`, `revokedNixKeys`, `store.limits.*`, `store.transfer.*`,
`store.staging.*`, `store.cleanup.*`), peer grants under
`nod.node.peers.<name>.storeServe`, and cache-only allowlisting under
`nod.node.cache.peer.allowStorePaths`. `nod.node.build` appends
`build.execute`, `store.serve` and `store.pull` capabilities and asserts
`store.serve.enabled = true`, identity and Iroh transport; it does not require
artifacts. The module likewise asserts identity/Iroh for `store.pull`,
GitOps pull targets and `build.execute` nodes.

```nix
{
  imports = [ inputs.nod.nixosModules.default ];
  nod = {
    enable = true;
    daemon = {
      enable = true;
      package = inputs.nod.packages.${pkgs.stdenv.hostPlatform.system}.default;
      stateDir = "/var/lib/nod";
    };
    node = {
      state.root = "/var/lib/nod";
      capabilities.enabled = [ "transport.iroh" "store.serve" "store.pull" ];
      transport.iroh.enabled = true;
      store = {
        serve = {
          enabled = true;
          servePaths = [ ];
        };
        trust = {
          trustedNodes = [ "<source-node-id>" ];
          requireNixSignatures = false; # only for unsigned local build outputs
        };
      };
      peers.target-a = {
        nodeId = "<64-lowercase-hex-target-id>";
        storeServe = true;
      };
    };
  };
}
```

## Serving a closure

Three ways to publish a closure for core serving:

1. **Static startup roots:** list validated store paths in
   `[store.serve].serve_paths`; the service publishes them during startup
   initialization after scanning/verifying the local closure. They have no
   expiry.
2. **CLI/MCP publication with daemon routing:** `nod store serve --root
   /nix/store/...-closure [--root ...] --node-config /etc/nod/node.toml` (and
   MCP `store_serve`) first probes for a running local daemon. If present, it
   routes publication through the `store.serve` capability so the daemon
   serves immediately; without a daemon it falls back to one-shot publication.
   A direct one-shot invocation validates policy/approval, scans the closure,
   writes to shared `published.json` (TTL from
   `store.cleanup.published_root_ttl_secs`) and prints closure digests plus
   the local source ticket when its Iroh endpoint starts, then returns rather
   than becoming a daemon. On a host with a running `nod-daemon`, set
   `[transport.iroh].standalone_port_range` (bounded `{ start, end }`, at most
   16 inclusive ports disjoint from a non-zero `port`) so the one-shot
   serving endpoint binds the first free range port and advertises that
   actual ticket; without a range it keeps the configured fixed port and
   reports a typed address-in-use error on conflict. A daemon reloads
   `published.json` at startup and on
   periodic maintenance (`store.staging.cleanup_interval_secs`), so a
   one-shot publication written while a daemon is running appears after the
   next maintenance/reload cycle unless routed through the daemon.
3. **Internal/GitOps/build publication:** `store.serve` capability calls,
   executor/builder publication helpers and build output publication register
   roots with their owner/expiry in the same registry. Explicit `store serve`
   and internal build/cache publication TTLs use
   `[store.cleanup].published_root_ttl_secs` (default 86,400 s); accepted
   build outputs stay published until TTL while rejected/unservable outputs
   release their publication; static `serve_paths` never expire.

Publication state is updated under `locks/published.lock` (`flock`) so
concurrent processes merge registrations instead of overwriting them;
dropped-root reconciliation removes stale entries without replacing unrelated
publications. A one-shot CLI context mounts the node-protocol store-path
server while running only when built through
`Governance::production_with_node_config_and_artifacts` and
`[store.serve].enabled`; the direct `store serve` command returns after
reporting.

The serving node advertises `store.serve` capability descriptor version `2`
and must have `[store.serve].enabled = true`, the `store.serve` capability in
`[capabilities].enabled` and a node signing key identity. Its endpoint ticket
is available from `nod --json daemon status` (`node_descriptor.transports`,
entry `transport: "iroh"`, `address: "nod-iroh:v1:..."`). Iroh endpoint
tickets are public addressing metadata (node id plus addresses/relay URL),
not secret keys or credentials; still omit tickets from reports, events,
audit, metrics and logs, and pass them only as explicit serve/closure output
or `nod store pull --source` arguments.

## Pulling a closure

On the target/consumer node:

```bash
nod --json store pull \
  --root /nix/store/...-closure \
  --source <source-node-id>=nod-iroh:v1:<ticket> \
  --closure-digest <64-hex-blake3> \
  --idempotency-key "gitops-deploy:host-a:..." \
  --node-config /etc/nod/node.toml --flake /srv/nod

# optional ordered fallback source(s): repeat --source <node-id>=<ticket> (max 8)
# optional approval: add --approval-id <id> when policy requires it
```

- `--source` is repeatable, ordered `<node-id>=<ticket>`, max 8; duplicate
  node ids are removed keeping the first. Omitted `--closure-digest` is
  allowed for manual pulls; GitOps/permits pin it. `--idempotency-key` is a
  bounded 1..=256-character control/whitespace-free token and rejects `/`,
  `\` and `|`; journal records use a hashed compact operation id.
- The target needs valid `[identity]`, `[transport.iroh] enabled = true`,
  the `store.pull` capability, and the source node id in
  `[store.trust].trusted_nodes`. Local identity lifecycle state is checked
  before use: a revoked source node, non-active enrollment or expired
  key-rotation previous key rejects the source. The target's own
  `[peers.<source>]` grant is not required for pulling; the source must grant
  the target's node id with `store_serve = true`.
- Default `require_nix_signatures = true` requires a trusted Nix signature on
  non-CA paths. Local build outputs are normally unsigned; set
  `require_nix_signatures = false` explicitly (or configure trusted Nix
  signing keys) for those deployments. Manifest/page node signatures and the
  closure digest remain mandatory.
- CA paths are validated strictly: only canonical `text:sha256:`,
  `fixed:sha256:` or `fixed:r:sha256:` fields bound to the store-path
  derivation are accepted; `fixed:r` must match the NAR hash and flat/text CA
  paths need a verified raw root-file content digest before import/trust.
- The pull acquires a cross-process root `flock`, preflights free space against
  `min_free_bytes` on both the Nix-store and staging/state/temp filesystems,
  verifies the signed closure graph into a bounded disk spool, builds the
  delta plan (valid paths skipped; conflicting local NAR fails
  `store.path.conflict`; SCC cycle groups run sequentially before parallel
  scheduling resumes), enforces spool/plan metadata caps before downloads,
  preflights staging quota, fetches manifest/chunk streams only for missing
  paths, verifies every chunk/NAR and strict CA proof, and imports each path
  under a temporary GC-root pin with full metadata, then verifies the complete
  local closure (exact requisites plus path NAR hash/size, references and CA
  metadata; local `deriver` is optional provenance and is not compared against
  Nix store DB metadata) and registers the persistent root under
  `<store-state>/roots/<sha256(root)>.root`.
- Cancellation: CLI pull binds Ctrl-C to cooperative cancellation between
  pages/chunks/paths and never interrupts an import; MCP pulls have no
  external transport cancel trigger and use a fresh non-cancelled token.
  Retries (`retry_attempts`) use bounded exponential backoff (100 ms base
  doubling to a 1 s cap) for retryable source/capacity errors;
  `store.busy`/`store.rate_limited` from serving concurrency caps retries
  inline and, when that budget is exhausted, requeues the affected path
  within `path_timeout_secs` after sibling paths release capacity without
  quarantining the source; `request_timeout_secs` bounds lock waits/requests
  and `path_timeout_secs` bounds each path operation including retries.
- The JSON report carries `root`, `closure_digest`, optional `source_node_id`,
  `paths_total`, `paths_missing`, `paths_imported`, `paths_already_present`,
  `bytes_missing`, `bytes_downloaded`, `chunks_downloaded`, `chunks_reused`,
  `gc_root` and `idempotent_replay`; reports/events/audit/metrics never include
  tickets or secrets.
- Idempotency: a completed key+request digest returns the recorded report with
  `idempotent_replay=true`; a different request with the same key fails
  `store.conflict`; a live duplicate returns `store.busy`; a stale in-progress
  record resumes while verified staged chunks remain; a cancelled record
  replays `store.cancelled` typed; a failed record is reopened under the same
  key and the pull re-executes with existing staging resume/cleanup instead of
  replaying the error for the 24-hour retention window (ADR-086). The outer
  `store.pull` capability journal applies the same failed-record reopen only
  for `store.pull`; failed capability records for other capabilities still
  replay `capability.idempotency_replay_failed`. Executor-local pull requests
  derive deterministic capability operation ids from the request material so
  retries under the same key are journal duplicates. Reopened pulls re-run
  policy/authorization, trust and verification checks.

GitOps, pull permits and distributed build call the same service internally;
the target trust for GitOps pull permits is `[store.trust].trusted_nodes`,
not `[artifacts].trusted_nodes`.

## State layout, GC, staging and cleanup

`<state.root>/shared/store` (mode `2770` dirs / `0660` files; optional
`[store].state_dir`):

| Path | Contents |
|---|---|
| `staging/chunks/<scope>/<2 hex>/<blake3>` | Verified raw NAR chunks, content-addressed and refcounted (`core` scope for core distribution) |
| `staging/ops/<op-id>.json` | Persistent operation records with owner/pid/expiry/needs/touched reservations and chunk references |
| `staging/.lock` | Cross-process `flock` serializing staging state updates |
| `staging/tmp/` | Per-operation NAR assembly/export and closure spool temp files (non-destructive dead-pid/TTL cleanup) |
| `tmp/` | Short-lived request temp for export/assembly (cleaned by daemon maintenance) |
| `leases/` | Temporary export/import GC-root links, labeled with pid (dead/aged links cleaned) |
| `roots/` | Persistent import GC-root links `roots/<sha256(root)>.root` |
| `locks/root-<sha256(root)>.lock`, `locks/path-<sha256(path)>.lock`, `locks/published.lock` | Cross-process `flock` files with bounded wait (`store.busy`) |
| `published.json` | Published-root registry (root, digest, counts, owner, optional expiry), updated under `locks/published.lock` |

- Staging enforces a fail-closed effective quota (`max_bytes` and/or
  `max_disk_percent`, with `min_free_bytes`) and refcounted reservations;
  staging temp bytes count toward quota/stats. It is persistent for core so
  verified partial chunks resume until `staging.ttl_secs`. Persisted
  operation records carry owner/pid/expiry/needs/touched metadata and live
  chunk/ref usage is rebuilt from disk; corrupt/truncated/missing chunks are
  discarded during verification/read/assembly.
- Cleanup TTLs are distinct: `staging.ttl_secs` expires operations and staged
  chunks; `cleanup.temp_ttl_secs` expires staging temp files and daemon request
  temp files; `cleanup.stale_lease_ttl_secs` expires temporary GC-root leases;
  `cleanup.published_root_ttl_secs` drives explicit `store serve` and
  internal build/cache publication TTLs. Static `serve_paths` never expire.
  Accepted build outputs stay published until TTL; rejected/unservable outputs
  release their publication. Startup and daemon periodic maintenance
  (`staging.cleanup_interval_secs`) run non-destructive cleanup by dead pid or
  TTL; persistent roots under `roots/` are kept across restarts and must be
  cleaned manually when no longer needed (they pin closures against Nix GC by
  design).
- Disk preflight checks available space against configured `min_free_bytes`
  on both the Nix-store filesystem and the staging/state/temp filesystem
  before spooling/downloading/assembly/remote verification/serving exports
  (`store.disk_space` if insufficient), and checks the staging quota before
  transfer; `max_closure_spool_bytes` and `max_plan_metadata_bytes` are
  enforced before downloads; ENOSPC leaves verified staged chunks for resume.
- Concurrency: independent ready paths run up to `max_parallel_paths`
  clamped to `staging.max_concurrent_transfers` with bounded per-path chunk
  streams (`max_parallel_chunks`); dependency chains stay ordered and
  deterministic Kosaraju SCC cycle groups run sequentially before parallel
  scheduling resumes. Planning is disk-backed for entries/ready/dependency/
  edges with external edge sorting; SCC adjacency/reverse vectors remain in
  memory within closure limits.
- Serving shares one verified temporary NAR per `(path, nar_hash, nar_size)`
  across overlapping manifest/chunk streams and removes it when the last
  stream closes/drops. Stream writes time out after 30 seconds; expired roots
  are denied for chunks as well as pages/manifests; denial events are bounded
  (1 per peer per second, 100 global) and global rate limits are checked
  before denial/accounting.

## Monitoring, events, metrics and audit

- `nod --json daemon status` includes `metrics.store_distribution` (JSON
  snapshot): `pulls_completed`, `pulls_failed`, `paths_total`,
  `paths_imported`, `paths_already_present`, `bytes_missing`,
  `bytes_downloaded`, `chunks_downloaded`, `chunks_reused`,
  `served_requests`, `served_bytes`, `denied`, `publications`, `quarantines`,
  `fallbacks`, `staging_bytes` and `active_exports`. The Prometheus renderer
  currently renders daemon/cycle/provider/permit/rollout/build sets; the
  store-distribution counters are exposed in the JSON status/metrics
  snapshot.
- Events: `store_path_pull_progress`, `store_path_pull_completed`,
  `store_path_pull_failed`, `store_path_served`, `store_path_denied`,
  `store_path_publication_changed`, `store_path_source_quarantined` and
  `store_path_fallback`. Capability-executed `store.pull` also forwards
  validated progress through the capability callback (`step=phase`, concise
  bounded message, optional path/byte percent) as `OperationProgress` frames
  over the node protocol so long pulls keep the coordinator connection alive;
  Iroh derives a default keepalive of `max(1, idle_timeout_secs / 3)` when
  `keepalive_interval_secs` is unset (explicit override wins). Events use
  root/path SHA-256 hash keys, closure
  digests, bounded codes/reasons and peer node ids; they never contain
  tickets, secrets or raw path lists in metric labels. Denial events are
  bounded to at most one per peer per second and 100 globally; global rate
  limits are checked before denial/accounting.
- Audit: `store_pull`/`store_serve` operations record signed audit entries
  with operation `store`, outcome `completed`/`failed`, duration, actor and
  bounded detail (root/path hash, closure digest, path/byte/chunk counts).
  Policy/approval enforcement is the same catalog/destructive check used by
  other operations; `--approval-id` is supported when policy requires it.
- CLI streaming: `nod store pull|serve --json-stream` emits
  `operation_started`/`operation_progress`/`operation_finished` and the final
  result envelope; `--json` emits one envelope.

## Troubleshooting

| Symptom / code | Likely cause and action |
|---|---|
| `store.trust.node` | Source node id is not in `[store.trust].trusted_nodes`, ticket NodeId does not match the pinned source node id, or the source is rejected by local identity lifecycle state (revoked, non-active enrollment or expired rotation key). Add the exact node id to target trust, check identity/revocation state and use the matching ticket. |
| `store.trust.signature` / `store.trust.nix` / `store.trust.nix.revoked` | Page/manifest signature missing/tampered/wrong signer, non-CA path lacks a trusted Nix signature or is signed by a revoked key, or a CA field/content proof failed. Check node identity/permissions, `[store.trust]` keys, `revoked_nix_keys` and CA fields; policy is fail-closed. |
| `store.invalid` / `store.path` (including CA field errors) | Malformed store path, CA field (only canonical `text:sha256:`, `fixed:sha256:` or `fixed:r:sha256:` bound to the path derivation), request or metadata. `fixed:r` must equal the NAR hash and flat/text CA paths need verified raw root-file content proof. Check request/content and source metadata. |
| `store.denied` / `store.rate_limited` / `store.busy` | Serving peer lacks `[peers.<target>].store_serve = true`, serving/capability disabled, path not in a published root, publication expired, or peer/global concurrency/rate caps reached. Pull retries `store.busy`/`store.rate_limited` with bounded exponential backoff and requeues capacity-busy paths within `path_timeout_secs`; a persistent failure points at sustained caps. Check source config, grants and published roots (`daemon status`/logs/events). |
| `store.not_found` / `store.closure.stale` | Root is unpublished/expired/GC'd/changed since publication, or source closure digest differs. Republish the closure, ensure GC roots exist on the source, retry/fallback source. |
| `store.manifest.stale` / `store.manifest.mismatch` / `store.closure.mismatch` | Source content changed, wrong expected digest/closure binding, or inconsistent fallback manifest (fallback must present an identically signed deterministic content map). Pin the correct `--closure-digest`, verify source path validity, retry another source. |
| `store.path.conflict` | A locally valid path conflicts with the verified closure: a different NAR hash/size (before transfer), or different references/CA metadata at final verification. Deriver-only differences are accepted because local Nix DB deriver metadata is optional provenance. Do not overwrite the local store; clean/inspect the conflicting path and source, or use a consistent build/source. |
| `store.hash_mismatch` / `store.chunk` / `store.protocol` | Corrupt/truncated chunk, invalid request/page/manifest or malformed stream. Bad sources are quarantined and fallback is attempted; inspect network/source integrity and retry. |
| `store.disk_space` / `store.staging.quota` | Insufficient free space on the Nix-store or staging/state/temp filesystem (including configured `min_free_bytes`) or staging quota before/during pull/assembly/serving. Free disk, raise `[store.staging]` budget, or reduce concurrent transfers; retry reuses verified staged chunks. |
| `store.unavailable` / `store.timeout` / `store.unavailable.feature` | Source offline/transport failure/timeout or `store-path-v1` not negotiated (old/new mixed peer). Check Iroh connectivity/relay configuration and upgrade all nodes together. Stream writes also time out after 30 seconds. |
| `store.conflict` | Idempotency key reused with a different pull request digest. Use a fresh key per request or retry the exact same request. |
| `store.limit` | Manifest/chunk/spool/plan metadata bound exceeded (`max_chunks`, `max_manifest_bytes`, `max_closure_spool_bytes`, `max_plan_metadata_bytes`, etc.). Check closure size and configured `[store.limits]`; spool/plan limits are checked before downloads. |
| `artifact.unavailable` during distributed graph build | Cross-node distributed graph builds with remote builders need `[artifacts] enabled = true` for graph documents/opaque adapter content and fail typed during dispatch/graph transfer before lease when disabled (local-only graph dispatch remains possible). Closures still use store-path distribution and do not need artifacts. |
| `store.nix` / `store.import` / `store.store_db` / `store.store_permissions` / `store.gc_root` / `store.io` | Local Nix CLI/DB/permission/GC-root/filesystem failure. Check Nix store writability/database locks/disk and retry after fixing; already imported paths remain valid. |

Error mapping: `store.invalid`/`store.path` are invalid input; `store.trust.*`
and `store.denied` are auth; `store.unavailable.feature` is non-retryable
unavailable; `store.unavailable` is retryable unavailable; `store.timeout`
timeout; `store.busy` busy; `store.rate_limited` rate limited; `store.conflict`
conflict; `store.staging.quota` is non-retryable unavailable;
`store.cancelled` deployment; other `store.*` codes deployment. Branch on
`kind`, `code` and `retryable`, not on message text.

## Migration and upgrade (breaking)

There is no backward-compatible whole-closure artifact or legacy cache peer
path; mixed-version peers fail typed:

1. Finish or abort in-flight distributed build campaigns on the old version
   (build campaign/builder state schema v2 rejects old in-flight state).
2. Stop daemons/CLI workers; upgrade all nodes together and deploy the new
   strict node config/module: move `[artifacts]` Nix fields to `[store]`,
   `[store.trust]`, `[store.serve].serve_paths`; replace old
   `[store.serve]` namespace/allowlist fields with peer `namespaces` grants
   and `[cache.peer].allow_store_paths`; add `[peers.*].store_serve` grants
   where core serving is intended. Configure valid node `[identity]` and
   `[transport.iroh] enabled = true` for `store.pull`, builders,
   `build.execute` nodes and GitOps pull targets; the NixOS module asserts
   these preconditions. Existing pull journal ids used the old readable
   format; new pulls hash the key/digest into compact
   `store_pull:<blake3(key\0digest)>` journal ids.
3. Purge/rebuild cache state when using the cache: cache index schema v2
   rejects old `metadata.redb`/v1 manifests/objects (`cache.index_version`);
   remove old cache state and rebuild/rescan or repush/refetch. Old cache
   objects/manifest format are not migrated. Staging/temp/lease cleanup is
   non-destructive on startup by dead pid/TTL; persistent GC roots remain
   unless explicitly removed.
4. Regenerate GitOps plans and approvals: plan schema v2 changes every plan
   hash (`plan.mismatch` until re-planned/re-approved). Re-issue pull permits
   after updating targets (permit state schema v2; old state rejected
   `gitops.pull_state_invalid`).
5. Verify each node advertises `store.pull`/`store.serve` descriptor version 2
   and negotiates `store-path-v1`, `gitops-permit-v2` and `build-graph-v2`
   with peers before rollouts. Old whole-closure artifact cache blobs and
   allowlist entries can be deleted; generic artifact data, if any, remains
   its own service.
6. For distributed builds, enable `[artifacts]` only for graph
   document/opaque adapter content; builder/GitOps/pull roles themselves no
   longer require artifacts. `nod build`/catalog/MCP operation counts stay
   58/57/29/17; `store_pull`/`store_serve` schemas and CLI flags changed.

## Restart-safe activation during upgrades

When a store-path rollout or pull permit installs a closure containing `nod`,
`switch-to-configuration` stops/restarts `nod-daemon`. On root/systemd hosts
the switch (and rollback) runs in a detached transient unit that owns
`/run/nod/deploy.lock` for the whole operation and writes its exit status to a
durable `/run/nod/activation.json` record; the output logs live next to it.
The NixOS module sets `RuntimeDirectoryPreserve = "yes"` so `/run/nod` and the
record/logs/lock file survive a daemon stop/restart (the `flock` itself is
released on process exit; tmpfs clears at reboot). SIGTERM/SIGINT performs a
bounded 5-second service shutdown: the daemon aborts an active activity at the
deadline, flushes `daemon_stopped`, shuts down workers/transports/store-path,
releases locks and exits 0 without marking a failed rollout or rolling back;
the detached unit continues. `nod daemon drain` still waits for active work.
The calling daemon may disappear without classifying the activation as failed,
and the restarted daemon observes the same record:

- a matching running record is awaited (no second activation);
- a matching succeeded record with consistent profile and
  `/run/current-system` (for a real NixOS `switch`; profile for `boot`) is
  idempotent; a profile/current split is repaired by pinning the profile;
  idempotent/resumed activation releases the lock and runs fresh health probes
  with `baseline = None` (disabled -> `Unverified`, reboot marker ->
  `PendingReboot`, else the real `Healthy`/`Degraded` verdict);
- genuine non-zero switch failures report typed errors and rollback selects
  the previous numeric generation, preserving profile/current consistency; a
  completed rollback is idempotent;
- remote `exec.activate` transport loss/timeouts are reconciled through
  `exec.status` kind `activation` (waiting on the record, checking
  consistency, observing health) instead of triggering a false rollback;
- orphaned `InProgress` capability journal entries are cleared on daemon
  startup so a replayed pull permit can re-run `store.pull`/`exec.activate`
  idempotently;
- failed `store.pull` journal records (inner pull service and outer
  capability journal) are reopened for retry under the same idempotency key
  instead of replaying the recorded failure for 24 hours (ADR-086). Only
  `Failed -> InProgress` is reopened with result/error cleared and retention
  refreshed; completed/cancelled replay, live busy/stale resume and
  fail-closed failed replay for other capabilities are unchanged.

A successful no-change GitOps reconciliation where every host is settled
supersedes a stale terminal `failed`/`aborted` `gitops-rollout.json` with a
fresh `completed` state for the current plan (next authority epoch, preserved
permit sequence watermarks). Previews never write rollout state, and active
incomplete rollouts keep their semantic-resume path. On incomplete-rollout
resume, every saved host freshly observed at its target closure is settled
with target closures, cleared error and fresh health (including the
all-hosts-matching completion path), and fresh verification is forced so
`last_verified_rev` is set immediately once every selected host is healthy
(ADR-087).

Limits: the first upgrade performed by a daemon older than 6.0.2 still runs
that old daemon's waiting logic; the detached flow applies once the 6.0.2
daemon performs/reconciles activations. Detached execution requires root,
systemd and resolvable `systemd-run`, `flock`, `sh` and `nix-env` (the NixOS
module includes `util-linux` in the daemon path); other environments keep the
legacy direct wrapper. Resumed/idempotent activation health is a fresh probe
with `baseline = None` (disabled -> `Unverified`, reboot -> `PendingReboot`,
otherwise real `Healthy`/`Degraded`; no baseline attribution). Activation
records are local `/run/nod` tmpfs files per host (preserved across daemon
stop/restart by `RuntimeDirectoryPreserve = "yes"`, cleared on reboot), not a
distributed transaction log. Long `store.pull` operations emit capability
progress over `OperationProgress` and use the default Iroh keepalive derived
from the idle timeout when `keepalive_interval_secs` is unset; an explicit
keepalive overrides it.

## Limits

- CppNix is not live-tested; Lix 2.95.4 was tested and JSON shape handling
  covers newer Nix formats. CppNix-only fixtures remain a constraint. Cross-node
  distributed graph builds with remote builders still require `[artifacts]`
  enabled for graph documents/opaque adapter content and fail typed
  `artifact.unavailable` during dispatch/graph transfer before lease when
  disabled (local-only graph dispatch remains possible); closures need neither
  artifacts nor cache.
  Rollback permit previous-closure fields are populated from stored
  `GitOpsHostRollout` provenance; old rollout state without provenance leaves
  them empty and skips the optional preflight until the next successful
  deployment records provenance. Mixed-version peers fail typed;
  `[cache]`/`[artifacts]` remain disabled by default.
- The optional >8 GiB heavy VM check (`legacyPackages.<system>.vm-store-path-heavy`)
  is not in default `nix flake check`; it was run manually and passed.
- Serving shares one verified temporary NAR per path across overlapping
  manifest/chunk streams and removes it when the last stream closes/drops.
  The historical benchmark measured per-stream export before this cache was
  added and was not re-run; benchmark coverage is loopback/direct and local
  relay only.
- Residual limits: published membership entries and manifest chunk
  materialization stay in memory within configured bounds; SCC adjacency/
  reverse vectors are in memory; publication ownership is root-keyed with no
  per-consumer refcount, so a root can expire while another consumer still
  expects it until republished; some application modules still perform direct
  filesystem I/O; MCP pulls have no external cancel trigger; retry backoff is
  fixed bounded exponential (100 ms base doubling to a 1 s cap, no jitter or
  source-advertised capacity negotiation); unacked retained build results
  persist until final acknowledgement/restart validation/state bounds.
  `tests/store_path_cli.rs` covers daemon reload, daemon-routed
  `store.serve`/`store.pull` over real Iroh, replay/leak checks and the
  one-shot CLI protocol mount; live CLI Ctrl-C and MCP live-daemon routing
  lack a live end-to-end test.
- No automatic source rebuild on missing path; no Nix daemon remote-store
  protocol; no public discovery/availability registry for core; no
  cross-node multi-writer state; old nodes/config/state/index are
  incompatible and fail typed.
- This guide documents implemented behavior and fail-closed defaults; it is
  not an independent security certification, and follow-up fixes may add or
  tighten configuration options.
