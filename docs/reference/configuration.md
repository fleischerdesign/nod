# nod — Configuration and Contract Reference

This reference summarizes the current configuration schemas, on-disk state,
operation surfaces and schema snapshots. The Rust types and generated JSON
Schema snapshots are authoritative; the operational contract for agents is
[`docs/agent-guide.md`](../agent-guide.md).

## Schema snapshots

| File | Source type |
|---|---|
| `docs/reference/schemas/node-config.schema.json` | `nod_domain::node_config::NodeConfig` (strict node TOML) |
| `docs/reference/schemas/node-descriptor.schema.json` | `nod_domain::capability::NodeDescriptor` |
| `docs/reference/schemas/node-capability-descriptor.schema.json` | `nod_domain::capability::CapabilityDescriptor` |
| `docs/reference/schemas/<operation>_{input,output}.json` | catalog operation DTOs and `Envelope<Output>` |
| `docs/reference/schemas/protocol/` | `nod-protocol` message/envelope schemas |

Regenerate after DTO changes with:

```bash
UPDATE_SCHEMAS=1 cargo test --test schema_snapshots
```

The schema snapshot test fails if a committed file differs from the generated
schema.

## Project configuration (`.nod.toml`)

Only `.nod.toml` is discovered, bottom-up from the invocation/flake root. The
TOML schema is strict (`deny_unknown_fields`); legacy `nod.toml`, `[nod]`
sections, SSH fields and snake_case aliases for the camelCase Nix `NodConfig`
are not accepted.

| Section | Fields |
|---|---|
| `[defaults]` | optional `flake` and `policy` paths (relative to the config file directory) |
| `[fleet]` | optional `description`, `build`, `rollout`, `health_checks`, `hooks` defaults |
| `[hosts.<name>]` | optional `peer_endpoint`, `node_id`, `expected_capabilities`, `description`, `roles`, `tags`, `build`, `rollout`, `health_checks`, `hooks` |
| `[providers.<name>]` | required `command`; optional `settings`, `desired`, `apply`, `interval_secs`, `timeout_secs`, `order`, `env`, `policy` |
| `[secrets.backends.<id>]` | optional `detection_paths`, `secret_globs`, `check_command`, `rekey_command`, `env`, `settings` |
| `[runtime]` | optional `flake`, `state_dir`, `log`, `json` |

Granular `build`/`rollout`/`health_checks`/`hooks` keys mirror the NixOS
`options.nod.*` surface (camelCase in flake `config.nod` metadata and
snake_case in `.nod.toml`), including `buildHost`/`substituters`/
`trustedPublicKeys`/`evalFlags`/`showTrace`/`impure`, `rollout.priority`/
`action`/`autoRollback`/`reboot`/`magicRollback`/
`magicRollbackTimeoutSecs`/`dependsOn`, health systemd/TCP/HTTP/custom probes,
and pre/post switch hooks. `roles` is an open list of validated strings;
`dependsOn` is camelCase in `NodConfig` and `depends_on` in the `.nod.toml`
adapter, without aliases.

### Build placement and closure realization

`config.nod.build.buildHost` (flake) and `.nod.toml`
`[hosts.<name>.build].build_host` feed one placement policy used by `nod
build`, `switch`/`test`/`boot`, the TUI switch action, `sync` and the daemon:
`--builder` (where offered) > `.nod.toml` `build_host` > flake `buildHost` >
the target's own `exec.build` when advertised > local. A configured builder
must be a discovered fleet host advertising `exec.build`; a bad per-host
builder fails only that target, while a bad explicit `--builder` fails the
`nod build` invocation. Inspection resolves closures without building;
`sync status --drift` and `sync --dry-run` never build (except `--plan`
realizes the executing host for unit detail); deployment realizes only the
drifted set with one batch per builder group before the first activation.

## Node configuration (`node.toml` / `options.nod.node`)

`nod_domain::node_config::NodeConfig` is strict at every level and shares its
shape with the generated NixOS module configuration (`/etc/nod/node.toml`,
mode `0644`; secrets are never inline). The daemon uses the path passed via
`--node-config` (the module renders `--node-config /etc/nod/node.toml`);
without the flag the daemon uses `NodeConfig::default()`. Embedded CLI wiring
also reads `NOD_NODE_CONFIG` or `/etc/nod/node.toml` when present.

| Section | Key fields and validation |
|---|---|
| root | `labels` (non-empty keys), `tags` (tokens), `roles` (open validated labels) |
| `[identity]` | optional absolute `key_path` (otherwise `<state.root>/private/node.key`, `0600`), optional pinned 64-hex `node_id` |
| `[enrollment]` | optional absolute `token_file` (token read out of band, never inline), `coordinator_node_id` (64-hex), `coordinator_addresses` (non-empty strings), `trust_anchor` (64-hex coordinator pin) |
| `[trust]` | optional `tenant`, `trust_domain`, unique 64-hex `trust_anchors`, optional absolute `revocation_file` |
| `[peers.<name>]` | required `node_id` (64-hex), optional `endpoint` (Iroh ticket/address token), unique `expected_capabilities` (capability ids), `namespaces` (explicit cache namespace grants; empty = default deny), optional `max_concurrent_requests` (1..=256), optional `max_bytes_per_sec` (>0) |
| `[capabilities]` | `enabled` (unique capability ids; empty = none), optional `descriptors` (validated `CapabilityDescriptor`s, no duplicates) |
| `[transport.iroh]` | `enabled` (default false), `relay_mode` (`disabled`\|`direct_only` default\|`configured`\|`default`), `relay_urls` (HTTPS; required with `configured`, rejected otherwise), `relay_tls_roots` (absolute CA file paths; only with `configured`), `discovery.{enabled,urls}`, `bind_addr`, `ipv4`/`ipv6` (at least one), `port` (0 ephemeral), `max_connections`/`max_streams` (>0), `idle_timeout_secs`/`keepalive_interval_secs` (>0), `alpn` (default `nod-node/1`) |
| `[transport.tls_fallback]` | optional `enabled` (default false), `endpoint` (`https://...`, required when enabled), optional `server_name`, `trust_anchor` (CA file path), `timeout_secs` (>0) |
| `[state]` | `root` (absolute, default `/var/lib/nod`), optional absolute `private_dir`, `shared_dir` |
| `[policy]` | `trust_anchors` (unique 64-hex anchors permitted to sign platform policy layers); policy file paths are not node configuration |
| `[providers]` | optional `config_dir`, `enabled` entries `{name, command?, settings_file?, capabilities, capability_descriptors}` (unique names/capabilities/descriptors) |
| `[gitops]` | optional `remote`, `branch`, `interval_secs` (>0), `flake_path` |
| `[coordinator]` | optional `enabled`, `node_id` (required when enabled), `addresses`, `trust_anchor` |
| `[authority]` | optional `kind` (`platform`\|`coordinator`\|`local_gitops`), `coordinator_node_id` (required for coordinator), `tenant` |
| `[lease]` | optional `ttl_secs`, `renew_interval_secs` (>0, renew < ttl) |
| `[exec.command]` | `enabled` (default false), optional `timeout_secs` (>0; executor default 60) |
| `[artifacts]` | `enabled` (default false), `cache_dir`, `nix_store_root`, `max_blob_bytes` (8 GiB), `max_chunk_bytes` (<=1 MiB), `max_chunks` (100000), `max_closure_paths` (100000), `max_parallel_pulls` (1..=64, default 4), `max_manifest_bytes` (64 MiB), `require_manifest_signature` (true), `require_nix_signatures` (true), `trusted_nodes` (64-hex), `trusted_nix_public_keys` (`name:base64`), `serve_store_paths` (validated Nix store paths), optional `http_cache {base_url, timeout_secs}` |
| `[cache]` | `enabled` (false), `namespace` (`default`), `cache_dir`, `chunk_pool` (`isolated`\|`shared`), `compression` (`zstd`\|`none`), `compression_level` (1..=22), `default_compression` (`zstd`\|`none`), `upload_txn_ttl_secs`, `gc_grace_secs`, `stage {max_bytes (256 MiB),max_disk_percent (1..=90),ttl_secs (3600),max_concurrent_transfers (1..=64),cleanup_interval_secs}`, `fetch {max_parallel_chunks (1..=64),max_parallel_sources (1..=16),availability_ttl_secs,availability_max_entries (1..=100000),request_timeout_secs,quarantine_secs}`, `signing_key_paths` (0600 key files), `signing {primary_key,overlap_keys}` (rotation lifecycle selection), `build_through` (see below; off by default), `upstream_http_caches` (explicit read-through fallback URLs), `storage {backend (local\|s3), s3 {endpoint,bucket,prefix,region,path_style,access_key_id_file,secret_access_key_file,access_key_id_env,secret_access_key_env,timeout_secs,connect_timeout_secs,max_retries,retry_backoff_ms,multipart_threshold_bytes,multipart_part_size_bytes,read_your_writes}}` (S3-compatible optional object backend; local default; credentials are file paths or env variable names only), `scrub {enabled=false,interval_secs (1..=2592000, default 86400),verify_variants=true,auto_repair=false}`, `chunking {min,avg,max}` (`fastcdc-v1`), `quota {max_bytes,max_manifests,max_chunks,max_pins}`, `limits {max_nar_bytes,max_chunk_bytes,max_chunks,max_manifest_bytes,max_narinfo_bytes,max_closure_paths}`, `trust {trusted_nix_keys,trusted_builders,require_manifest_signature,require_nix_signatures,allow_unsigned,conflict_policy,proof_of_possession,require_closure_complete}`, `http {enabled=false,listen=IP:port,read_policy (`public`\|`authenticated`),auth_file,allow_agent_tokens,max_body_bytes,rate_limit_per_sec,max_concurrent_requests,staging_ttl_secs,priority}` |
| `[store.serve]` | Tier 0 on-demand local-store peer serving: `enabled` (false), `namespaces` (required non-empty when enabled; explicit cache namespaces), `allow_store_paths` (validated Nix store paths; empty allows any valid local path in an allowed namespace), `max_concurrent_exports` (1..=64, default 4), `max_requests_per_sec` (0 = unlimited), `max_bandwidth_bytes_per_sec` (0 = unlimited), `manifest_cache_entries` (1..=4096, default 256), optional absolute `temp_dir` |
| `[audit.forward]` | optional `peer` (configured `[peers.<name>]` with an endpoint; unset disables), `interval_secs` (default 5), `max_records` (default 64, 1..=1024), `retry_backoff_secs` (default 5), `max_backoff_secs` (default 300, >= initial) |

Node config caveats verified against the current runtime:

- Policy files are selected only by the runtime sources: fixed system
  `/etc/nod/policy.toml` (the NixOS module installs `daemon.policyFile` there
  when set and not already that path), local `--policy`/`NOD_POLICY` >
  `.nod.toml [defaults].policy`, and `node.policy.trust_anchors` verifies
  signed platform policy layers. Node configuration carries only
  `policy.trust_anchors`.

## NixOS module (`modules/nixos/default.nix`)

Exposes `options.nod` (`enable`, `peerEndpoint`, `nodeId`,
`expectedCapabilities`, `roles`, `tags`, `dependsOn`, `description`, `build`,
`rollout`, `healthChecks`, `hooks`, `daemon`, `node`) and
`options.nod.daemon` (endpoint/sync/service options including `policyFile`,
`eventNotify`, `canaryHoldSecs`, `requireCanaryHealthy`, `targets`, `all`,
`tag`, `role`, `stateDir`, `socket`, `environmentFiles`, `user`/`group`,
`timeoutStopSec`, `extraArgs`). It installs:

- `/etc/nod/node.toml` from `options.nod.node` (strict schema), passed with
  `--node-config /etc/nod/node.toml`;
- `/etc/nod/policy.toml` from `daemon.policyFile` (0644) when it is not
  already `/etc/nod/policy.toml`, alongside `--policy` on the daemon;
- one `nod-daemon` systemd unit (`User`/`Group` default `nod`, state dirs
  `0750`/`0700`/`2770`, `UMask 0007`, `RuntimeDirectory=nod`,
  `StateDirectory=nod` when under `/var/lib/`, PATH bash/coreutils/gawk/git/
  nix — no SSH packages);
- `StateDirectoryMode 0750`, tmpfiles for root/private/shared, and the
  `nod` system user/group by default.

## Transport and network

- HTTP binary cache (`[cache.http]`, off by default): opt-in inbound TCP
  listener serving the standard Nix binary-cache read/write protocol with
  basic/netrc, bearer and agent-token auth, body/rate/concurrency limits and
  explicit `listen = "IP:port"`. It is a compatibility surface, not a nod
  transport; TLS termination is expected at a reverse proxy in I10a.
- Peer cache serving (`[store.serve]`) and fetching (`[cache.fetch]`,
  `[peers.<name>].namespaces`) run over the Iroh node protocol only (no new
  listener); explicit namespace grants are required and empty grants deny.
  Tier 0 exports hold temporary GC-root leases under `<cache>/tier0-gc-root-leases`
  and retain no persistent chunk copies; Tier 1 staging is ephemeral under
  `<cache>/stage` with a hard quota, TTL/startup cleanup and purge after
  successful import. Upstream HTTP caches configured in
  `[cache.upstream_http_caches]` are used only as explicit read-through
  fallback sources.
- Iroh (`[transport.iroh]`): UDP-only QUIC endpoint; one per runtime; NodeId
  equals Iroh `EndpointId`; tickets `nod-iroh:v1:<base64url>`; relay modes as
  above; public relays only with `relay_mode = "default"`. Firewall: outbound
  UDP/QUIC to relays/peers, optional inbound UDP for direct paths. No inbound
  TCP listener.
- TLS fallback (`[transport.tls_fallback]`): outbound mTLS/HTTP2 gateway on
  HTTPS, same node protocol, off by default, client certificate derived from
  node key, trust root CA file or compiled Mozilla roots; never SSH and opens
  no listener.
- Out-of-band: runtime installation, enrollment-token delivery, initial
  identity/trust material distribution and rescue of unreachable nodes are
  external; `nod bootstrap`/`nixos-anywhere`/`disko` do not exist.

## State layout

Root `<state-dir>` (default `NOD_STATE_DIR` or `/var/lib/nod`) has mode
`0750`, `private/` `0700` with `0600` files (node key, `identity-state.json`,
`operation-journal.json`, `approvals.json` v3, `agents.json` v1,
`audit.jsonl`/`audit.key`/`audit.head`/`audit.lock`, `authority-state.json`,
`platform-policy.json`), public `audit.pub` (`0644`), and `shared/` `2770`
setgid with `0660` files (`state.json`, `sync.lock`, `events.jsonl` plus
`.1..3` rotated at 8 MiB, `providers/`, `coordinator-state.json`, default
`artifacts/` cache). Legacy root-level `state.json`, `sync.lock`,
`events.jsonl`, `approvals.json`, `approvals.lock`, `providers/`,
`shared/approvals.json` and `shared/approvals.lock` are rejected; no legacy
migration is performed.

## Governance policy

Policy documents are strict TOML version 1 (`default`, `approvers`, ordered
`rules` with `id`, `actors`, `capabilities`, optional `scope {hosts, tags,
roles}`, `effect`, `require_plan`, `max_hosts`, `windows`, `canary_hold_secs`,
`require_canary_healthy`); unknown fields fail. Layers compose as strict
conjunction: mandatory system `/etc/nod/policy.toml`, local
`--policy`/`NOD_POLICY`/`.nod.toml [defaults].policy`, and signed platform
layer (`<state>/private/platform-policy.json`, verified by
`node.policy.trust_anchors`). Actor/principal patterns: `*`, `user:`, `uid:`,
`group:`, `agent:`/`agent:*`, `platform:<tenant>/<subject>`,
`platform:<tenant>/*`, `platform:*`, `node:<hex>`, `node:*`, `role:`. Reload
is atomic and fail-closed for MCP per call and daemon control/SIGHUP; daemon
unattended activities defer with `cycle_deferred` on denial/window/approval/
plan requirements.

Approvals (CLI-only `nod approve`/`nod approvals`, catalog operation
`approval_request` available to MCP) use
`<state>/private/approvals.json` (version 3, `0600`, private store), are
single-use, expiry-bounded (default 900 s, max 604800 s), bound to capability
and plan hash per catalog descriptor, reject self-approval (including same
agent identity) and support platform-signed assertions consumed once. The
daemon stores audit entries as version 5 hash-chained Ed25519-signed JSONL
(`nod audit --verify`) and forwards signed batches to a configured
`[audit.forward].peer`.

## Operation surface

- 51 catalog operations, documented and described by `nod capabilities --json`
  and `docs/reference/schemas/`. MCP exposes 50 tools (all except
  `capabilities_list`), 23 read-only tools under `--read-only`; no shell/exec/
  SSH/repl/dashboard tools, no MCP Tasks, no HTTP/SSE transport.
- CLI-only leaves are classified exhaustively under `cli_*` capabilities
  (`cli_build`, `cli_check`, `cli_exec`, `cli_dashboard`, `cli_inputs`,
  `cli_metadata`, `cli_update`, `cli_generations`, `cli_gc`, `cli_copy`,
  `cli_eval`, `cli_info`, `cli_reboot`, `cli_secret`, `cli_provider`,
  `cli_config`, `cli_store` (including `store push`), `cli_graph`, `cli_export`,
  `cli_init`, `cli_iso`, `cli_watch`) and never appear as MCP tools or catalog
  operations; already-enforced CLI commands are delegated to their catalog/
  control layer without double evaluation.
- `nod exec` runs the optional argv-only `exec.command` capability; it has no
  interactive shell/PTY and no `--sudo` flag.

## Verification links

- [Verification matrix](../verification-matrix.md)
- [Iroh performance baseline](../performance/iroh-baseline.md)
- [NixOS VM verification spec](../spec/nixos-vm-verification.spec.md)
- [Agent guide](../agent-guide.md)

## Cache peer, rollout and prefetch configuration

The strict `[cache]` section also mirrors the I10b2 rollout/peer-cache
controls. Defaults keep all optional caching opt-in and fail-closed:

- `[cache.peer]`: optional Tier 1b bounded, evictable peer cache (`enabled`
  default false; hard `max_bytes`/`max_disk_percent`; explicit `namespaces`;
  `ttl_secs`; per-peer `max_concurrent_requests`, `max_requests_per_sec`,
  `max_bytes_per_sec`; `max_manifests`; deterministic `eviction_policy`
  `lru`/`fifo`; no pins ever). Content only arrives through authorized
  prefetch/admission flows, and serving requires explicit peer namespace grants.
- `[cache.seeding]`: advisory rollout source preference (`wave_preference`
  default true, `rollout_wave`, `rollback`, `max_chunks_per_peer`,
  `max_parallel_chunks_per_peer`, `publish_availability`). Coordinator
  availability hints are TTL-bound and fail-closed (expired/invalid/unknown
  peers ignored; far-future hints clamped); authorization is still checked at
  request time against explicit grants.
- `[cache.prefetch]`: explicit policy-gated `cache_prefetch` operation and
  `nod cache prefetch` CLI (`enabled` default false, allowed `namespaces`,
  `allow_store`/`allow_tier1b`, `max_paths`). Prefetch is audited, emits events
  and usage metering, and never forces fleet-wide replication.

## Build-through and key lifecycle configuration (I10c-1)

- **Build-through** (`[cache.build_through]`, `exec.build`, default disabled):
  `enabled`, allowed `namespaces` (required when enabled), explicit
  `builders` (`[[cache.build_through.builders]]` with `node_id`, explicit
  `endpoint` ticket, `capabilities` that must include `exec.build` and
  `store.serve`, optional `namespaces`, `max_concurrent_builds`,
  `max_requests_per_sec`, `timeout_secs`), global `max_concurrent_builds`
  (default 2), `max_requests_per_sec` (0 unlimited), `timeout_secs` (600),
  `negative_cache_ttl_secs` (60), `negative_cache_max_entries` (256),
  `recursion_budget` (32), explicit `allowed_derivers`/`allowed_store_paths`
  (empty = trust policy only), `min_free_bytes` disk preflight, and
  `sign_outputs` (true). On an authorized Tier 2 `cache.serve`/fetch miss with a
  derivation hint (`cache fetch --deriver`, peer manifest request metadata),
  the node dispatches the existing `exec.build` capability over Iroh to an
  explicitly configured trusted builder (namespace `trusted_builders` is
  enforced when non-empty), fetches the output from the builder's authorized
  Tier 0 view, verifies builder manifest signature/provenance, trust policy,
  revocation, closure completeness, chunk hashes and NAR hash/size, then
  ingests through the same namespace Tier 2 engine. No local implicit build,
  SSH path or fleet-wide replication is introduced; failures are bounded,
  negative-cached, audited and surfaced in `cache status` build-through
  metrics/events.
- **Signing key lifecycle** (`[cache.signing]` plus `signing_key_paths`):
  `primary_key` selects the preferred active key and `overlap_keys` lists
  additional active keys; when unset all loaded keys are initially active.
  Catalog/CLI admin operations `cache_keys` (`nod cache keys status`),
  `cache_key_rotate` (`nod cache keys rotate --new-key ID`, overlap signs with
  old+new), `cache_key_retire` (`nod cache keys retire --key ID`) and
  `cache_key_revoke` (`nod cache keys revoke --key ID [--public-key KEY]
  [--reason WHY]`) are policy/approval/audit/event gated and MCP exposed.
  Lifecycle/revocation state (public data only) is atomically stored at
  `<cache>/keys/<namespace>.json` (0660), reloaded per request; private key
  files remain 0600 and are never logged/exported. Narinfos re-sign on read
  with active keys while preserving non-revoked incoming/client signatures;
  revoked key ids/trusted Nix keys fail closed before serve/import/build-through.

## Object storage, scrub and repair configuration (I10c-2)

- **Storage backend** (`[cache.storage]`, default `backend = "local"`): `s3`
  selects an optional S3-compatible object backend behind the same
  `CacheStoragePort`/object conformance contract. `[cache.storage.s3]` is
  strict and validated: `endpoint` (http/https URL), `bucket`, optional
  `prefix` (safe object-key prefix), `region` (default `us-east-1`),
  `path_style`, exactly one credential pair — either absolute 0600
  `access_key_id_file` + `secret_access_key_file` or
  `access_key_id_env` + `secret_access_key_env` (never inline secrets; S3
  fields must stay default when backend is local) — request/connect timeouts,
  retry count/backoff, multipart threshold/part size (>= 5 MiB) and
  `read_your_writes` (default true). Chunk/manifest/variant objects are
  content-addressed and written with conditional `If-None-Match: *`; ETag/size
  is verified on PUT/HEAD/multipart, bounded retries cover 408/429/5xx and
  transport/timeouts, and `read_your_writes` confirms newly written objects
  with bounded HEAD retries. Errors map to typed `cache.s3.*`/auth/timeout
  codes. The local state root keeps only the rebuildable metadata index,
  staging/temp and key state; immutable objects live in the bucket. A
  namespace index is single-writer at a time and rebuildable from stored
  manifests/chunks via `cache rebuild-index`; multi-writer coordination is not
  claimed.
- **Scrub and repair** (`[cache.scrub]`): daemon periodic scrub is opt-in
  (`enabled` default false, `interval_secs` default 86400 with
  bounds 1..=2592000, `verify_variants` default true, `auto_repair` default
  false). Catalog operations `cache_scrub`
  (read-only, non-destructive integrity scan of manifests, chunks, variants
  and orphan object/index consistency) and `cache_repair` (destructive,
  policy/approval/audit/event gated; `--dry-run` supported) are exposed as
  `nod cache scrub` / `nod cache repair`. Repair rewrites missing/corrupt
  manifest objects from the embedded index, removes corrupt variants
  (regenerated lazily), quarantines/deletes corrupt chunk objects, removes
  orphan objects (isolated pool) and deletes/tombstones paths that cannot be
  recovered; affected paths re-fetch from reachable peers/upstream on demand.
  Metrics (`scrub_runs`, `scrub_issues`, `scrub_repairs`, `scrub_quarantined`),
  `cache_scrub_completed`/`cache_repair_completed` events and audit entries
  surface outcomes. Cache TLS termination remains expected at a reverse proxy;
  xz/bzip2 codecs are not included.

The generated node-config schema is `docs/reference/schemas/node-config.schema.json`;
the NixOS module mirrors these options and enforces the same non-empty
namespace/target assertions. Verification checks are `vm-cache-rollout`,
`vm-cache-build` (real build-through over Iroh), `vm-cache-fleet` (multi-node
direct/relay/prefetch/build-through/pins/GC/offline/HTTP) and `vm-cache` (real
HTTP rotation/revocation), plus `vm-cache-peer` for Tier 0/Tier 1/Tier 2/HTTP.
