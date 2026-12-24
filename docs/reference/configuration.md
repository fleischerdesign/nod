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
`[gitops.build].pool` selectors (exact host, `tag:<tag>`, `role:<role>`,
`local`, `target`; remote pool builders must advertise `exec.build` and
export through artifacts plus `store.serve`) > the target's own `exec.build`
when advertised (`allow_self_build`, default true) > local fallback
(`allow_local_fallback`, default true). Pool targets are balanced
deterministically across eligible builders; each group carries ordered
fallback candidates and a failed builder retries only its failed targets on
the next candidate. `max_parallel` (default 4) bounds concurrent builder
groups. A configured builder must be a discovered fleet host advertising
`exec.build`; a bad per-host builder fails only that target, while a bad
explicit `--builder` fails the `nod build` invocation.

Inspection resolves closures without building; `sync status --drift`,
`sync --dry-run`, `sync --plan` and `nod plan` never build or activate.
Preview returns a deterministic `GitOpsPlan` (source revision/pinned
path/digest, normalized scope, targets with declared/current closures,
build groups and candidates, ordered distribution sources and trust
requirements, waves, authority and canonical `plan_hash`); `nod plan` and
`nod sync --plan` human output show build groups/candidates, distribution and
waves, and `--json` emits the full structure. Approvals bind to the GitOps
`plan_hash`, verified before build/activation. A rollout pins one source
snapshot and passes it to builds; remote builders receive the pinned source
path through the artifact plane (check builder `[artifacts] trusted_nodes`
and `store.pull`), and their result is verified against builder identity,
declared output path and signed artifact metadata. Distribution prefers a
direct target `store.pull` from a trusted builder artifact, falls back to
executor pull + serve when the executor trusts the builder and the target
trusts the executor, and fails typed before activation when no trust path
exists. Policies on the executor/target must grant catalog `store_pull` /
`store_serve` (and node `store.pull` / `store.serve`); `[artifacts]
trusted_nodes` on each receiver must list the serving node id.
Pull-executed targets receive signed `GitOpsPermit` messages over the optional
`gitops-permit-v1` feature instead of pushed activation requests; the target
worker runs under the permit signer actor `node:<node-id>` (target policy
example: allow `store_pull`, `exec.activate`/`deploy_apply`,
`exec.rollback`/`rollback_apply`, `exec.health`/`exec.status`/`fleet_status`
for that actor and the coordinator peer). A `dependsOn` host outside the
selected GitOps scope fails plan creation with
`gitops.cross_scope_dependency`; multiple controllers must declare disjoint
scopes.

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
| `[providers]` | optional `reconcile` (bool, default false), `config_dir`, `enabled` entries `{name, command?, settings_file?, capabilities, capability_descriptors}` (unique names/capabilities/descriptors) |
| `[gitops]` | optional coordinator/pull configuration: `remote`/`branch` (default `origin`/`main`), `flake_path`, `interval_secs` (>=15, default 60), `gate_interval_secs` (0 or >=5, default 15), `offline_backoff_secs` (>=1, default 60), `offline_backoff_max_secs` (>=backoff, default 1800), `gone_after_secs` (default 86400), `jitter_percent` (0..=50, default 10), normalized scope selectors `targets`/`all`/`tag`/`role` (`targets=["all"]` normalizes to `all=true`; `all`+`targets` and mixed `"all"` are rejected), `strategy` (`all`\|`canary`\|`batch`), `batch_size` >=1, `concurrency`->=1, `fail_fast`, `auto_rollback` (true), `canary_hold_secs`, `require_canary_healthy`, `allow_downgrade`, `require_signature`, `last_hosts`, `build {pool, allow_self_build=true, allow_local_fallback=true, max_parallel=4}` (pool selectors are exact host, `tag:<tag>`, `role:<role>`, `local`, `target`), `pull {enabled=false, actions=["switch"]}` (actions subset `switch`\|`test`\|`boot`\|`rollback`). A GitOps scope or enabled pull requires `desired.gitops` in `[capabilities].enabled`; enabled pull additionally requires `[authority]`, `[artifacts].enabled = true`, `store.pull`, `exec.health`, `exec.status`, `exec.activate` for any non-rollback action and `exec.rollback` when rollback is allowed; an empty `[gitops]` (neither scope nor pull) is invalid. Coordinator rollout state is persisted at `<state>/shared/gitops-rollout.json`; target pull-permit state at `<state>/private/pull-permits.json`. |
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
`rollout`, `healthChecks`, `hooks`, `daemon`, `node`).
`options.nod.daemon` holds runtime service/process options only (`enable`,
`socket`, `package`, optional `flakePath`, `configFile`, `policyFile`,
`eventNotify`, `stateDir`, `environmentFiles`, `user`/`group`,
`timeoutStopSec`, `extraArgs`). GitOps worker settings live under
`options.nod.node.gitops` (1:1 with `NodeConfig.gitops`), provider loop
reconciliation under `options.nod.node.providers.reconcile`; the module appends
`desired.gitops` to rendered node capabilities when `node.gitops` is set and
never puts GitOps sync flags on the unit ExecStart. It installs:

- `/etc/nod/node.toml` from `options.nod.node` (strict schema), passed with
  `--node-config /etc/nod/node.toml`; runtime-only hosts need no GitOps scope
  and no flake path;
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
  listener serving the standard Nix binary-cache read/write protocol for one
  configured namespace, with basic/netrc, bearer and agent-token auth
  (mode-0600 hashed auth file), body/rate/concurrency limits and explicit
  `listen = "IP:port"`. It is a compatibility surface, not a nod transport;
  TLS/mTLS termination is not built in and is expected at a reverse proxy.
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
  UDP/QUIC to relays/peers, optional inbound UDP for direct paths. The
  transport opens no inbound TCP listener (the opt-in HTTP cache frontend is
  separate).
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
setgid with `0660` files (`state.json`, `sync.lock` for GitOps writers, `runtime.lock` for any daemon runtime, `events.jsonl` plus
`.1..3` rotated at 8 MiB, `providers/`, `coordinator-state.json`, default
`artifacts/` cache and default namespace cache under `cache/`). The cache
root (`[cache].cache_dir`, default `<state.shared>/cache`) holds content-
addressed `chunks/`, `manifests/`, `variants/`, `metadata.redb`, ephemeral
Tier 1 `stage/`, optional Tier 1b `peer-cache/`, public-only key lifecycle
state `keys/<namespace>.json` (`0660`), persistent `gc-roots/`, temporary
`tier0-gc-root-leases/` and scratch `tmp/`/`staging/`; with
`[cache.storage] backend = "s3"` immutable objects live in the bucket while
local state keeps index, staging/temp and keys. Private signing key files referenced by `signing_key_paths`
remain `0600` and are never copied into shared state. Legacy root-level
`state.json`, `sync.lock`, `events.jsonl`, `approvals.json`,
`approvals.lock`, `providers/`, `shared/approvals.json` and
`shared/approvals.lock` are rejected; no legacy migration is performed.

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
  SSH/repl/dashboard tools, no MCP Tasks, no HTTP/SSE transport. Cache
  operations are `cache_serve` (artifact allowlist), `cache_status`,
  `cache_push`, `cache_verify`, `cache_gc`, `cache_pin`, `cache_unpin`,
  `cache_export`, `cache_delete`, `cache_rebuild_index`, `cache_peers`,
  `cache_fetch`, `cache_prefetch`, `cache_keys`, `cache_key_rotate`,
  `cache_key_retire`, `cache_key_revoke`, `cache_scrub` and `cache_repair`;
  all `nod cache ...` CLI leaves delegate to them (no separate `cli_cache`
  capability).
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

## Cache configuration

The strict `[cache]` section is disabled by default and fail-closed: no
listener, isolated chunks, zstd default, required signatures/trust and bounded
storage. Detailed fields:

- **Core**: `enabled` (false), `namespace` (`default`, 1..=64 lowercase/
  digit/`.`/`_`/`-`), `cache_dir` (absolute; default `<state.shared>/cache`),
  `chunk_pool` (`isolated`|`shared`), `compression` (`zstd`|`none`, default
  `zstd`), `compression_level` (1..=22, default 3; must be unset for `none`),
  `default_compression` (`zstd`|`none`, default `zstd`),
  `upload_txn_ttl_secs` (default 3600), `gc_grace_secs` (default 86400).
- **Chunking/quota/limits**: `[cache.chunking] min/avg/max` (default
  64 KiB/256 KiB/1 MiB; FastCDC v1 rules), `[cache.quota] max_bytes` (10 GiB),
  `max_manifests` (100000), `max_chunks` (1000000), `max_pins` (10000),
  `[cache.limits] max_nar_bytes` (8 GiB), `max_chunk_bytes` (1 MiB; the NixOS
  module constrains it to <=1 MiB), `max_chunks` (1000000),
  `max_manifest_bytes` (64 MiB), `max_narinfo_bytes` (1 MiB),
  `max_closure_paths` (100000).
- **HTTP listener** (`[cache.http]`, off by default): `enabled`, explicit
  `listen = "IP:port"` (required when enabled), `read_policy`
  (`public`|`authenticated`, default authenticated; writes always
  authenticated), `auth_file` (absolute mode-0600 JSON v1 with hashed
  `basic`/`bearer` credentials, namespaces and read/write permissions),
  `allow_agent_tokens` (true), `max_body_bytes` (8 GiB),
  `rate_limit_per_sec` (1000, 0 disables), `max_concurrent_requests`
  (1..=1024, default 64), `staging_ttl_secs` (3600), `priority` (30).
- **Trust** (`[cache.trust]`): `trusted_nix_keys`, `trusted_builders`,
  `require_manifest_signature` (true), `require_nix_signatures` (true),
  `allow_unsigned` (false), `conflict_policy` (`reject`|`quarantine`|
  `allow_content_addressed`), `proof_of_possession` (`disabled`|
  `require_on_duplicate`), `require_closure_complete` (true).
- **Upstream HTTP fallback**: `upstream_http_caches` list of `{base_url,
  timeout_secs}` (explicit read-through only; unique base URLs).
- **Peer tiers/staging/fetch/rollout/prefetch**:
  - `[store.serve]`: `enabled` (false), non-empty `namespaces` when enabled,
    optional `allow_store_paths`, `max_concurrent_exports` (1..=64, default
    4), `max_requests_per_sec` (0 unlimited), `max_bandwidth_bytes_per_sec`
    (0 unlimited), `manifest_cache_entries` (1..=4096, default 256), optional
    absolute `temp_dir`.
  - `[cache.stage]`: `max_bytes` (256 MiB), `max_disk_percent` (1..=90),
    `ttl_secs` (3600), `max_concurrent_transfers` (1..=64, default 4),
    `cleanup_interval_secs` (30).
  - `[cache.fetch]`: `max_parallel_chunks` (1..=64, default 8),
    `max_parallel_sources` (1..=16, default 2), `availability_ttl_secs`
    (300), `availability_max_entries` (1..=100000, default 1024),
    `request_timeout_secs` (30), `quarantine_secs` (60).
  - `[cache.peer]`: `enabled` (false), `max_bytes` (1 GiB),
    `max_disk_percent` (1..=90), non-empty `namespaces` when enabled,
    `ttl_secs` (86400), `max_concurrent_requests` (1..=64, default 8),
    `max_requests_per_sec` (0 unlimited), `max_bytes_per_sec` (0 unlimited),
    `max_manifests` (1..=100000, default 4096), `eviction_policy`
    (`lru`|`fifo`, default `lru`; no pins ever).
  - `[cache.seeding]`: `wave_preference` (true), `rollout_wave`,
    `rollback` (false), `max_chunks_per_peer` (1..=100000, default 64),
    `max_parallel_chunks_per_peer` (1..=64, default 4),
    `publish_availability` (true); advisory TTL-bound coordinator/configured
    availability hints never authorize access.
  - `[cache.prefetch]`: `enabled` (false), non-empty `namespaces` when
    enabled, `allow_store` (false), `allow_tier1b` (false; at least one target
    required), `max_paths` (1..=4096, default 256).
  - `[peers.<name>]`: `namespaces` explicit cache grants (empty = default
    deny), optional `max_concurrent_requests` (1..=256) and
    `max_bytes_per_sec` (>0); `expected_capabilities` select advertised tiers
    (`store.serve` Tier 0, `cache.peer` Tier 1b, `cache.serve` Tier 2).
- **Build-through** (`[cache.build_through]`, off by default): `enabled`,
  non-empty `namespaces` and `builders` when enabled; builders
  (`[[cache.build_through.builders]]`) have `node_id`, explicit `endpoint`
  ticket, `capabilities` (default and must include `exec.build` and
  `store.serve`), optional `namespaces` subset, per-builder
  `max_concurrent_builds`/`max_requests_per_sec`/`timeout_secs`; global
  `max_concurrent_builds` (2), `max_requests_per_sec` (0), `timeout_secs`
  (600), `negative_cache_ttl_secs` (60), `negative_cache_max_entries` (256),
  `recursion_budget` (32), `allowed_derivers`/`allowed_store_paths` (empty =
  trust policy only), `min_free_bytes` (0), `sign_outputs` (true). Triggered
  only on an authorized Tier 2 miss with a derivation hint; dispatches
  `exec.build` over Iroh to an explicit trusted builder, verifies builder
  signature/provenance/trust/revocation/closure/chunk/NAR and ingests Tier 2.
- **Signing key lifecycle**: `signing_key_paths` (absolute mode-0600 Nix
  secret key files), `[cache.signing] primary_key`/`overlap_keys` selection;
  public-only state `<cache>/keys/<namespace>.json` (`0660`). Admin
  operations `cache_keys`, `cache_key_rotate`, `cache_key_retire`,
  `cache_key_revoke` (`nod cache keys ...`) are policy/approval/audit/event
  gated; narinfos re-sign on read with active keys, preserve non-revoked
  incoming signatures, retire old server signatures and fail closed on
  revoked keys before serve/import/upstream/build-through.
- **Object storage** (`[cache.storage]`, default `backend = "local"`):
  `s3` selects the S3-compatible backend behind the same `CacheStoragePort`
  conformance contract. `[cache.storage.s3]` is strict: `endpoint`
  (http/https origin), `bucket` (3..=63 lowercase S3-safe), `prefix` (safe
  relative segments), `region` (`us-east-1`), `path_style`,
  exactly one credential pair — absolute 0600 `access_key_id_file` +
  `secret_access_key_file` OR `access_key_id_env` + `secret_access_key_env`
  (never inline; s3 fields must stay default when backend is local) — plus
  `timeout_secs` (30), `connect_timeout_secs` (5), `max_retries` (3),
  `retry_backoff_ms` (200), `multipart_threshold_bytes` (8 MiB),
  `multipart_part_size_bytes` (8 MiB, >=5 MiB) and `read_your_writes` (true).
  Conditional `If-None-Match: *` writes, ETag/size verification, retries,
  multipart retry/abort, bounded HEAD confirmation and typed `cache.s3.*`
  errors apply. Local state keeps only the rebuildable redb index,
  staging/temp and key state; a namespace index is designed for a single
  writer per namespace (deployment invariant for shared storage) and
  rebuildable via `cache rebuild-index` (no distributed lock or multi-writer
  coordination).
- **Scrub/repair** (`[cache.scrub]`): `enabled` (false), `interval_secs`
  (1..=2592000, default 86400), `verify_variants` (true), `auto_repair`
  (false). `cache_scrub`/`nod cache scrub` is read-only non-destructive and
  fails closed on findings; `cache_repair`/`nod cache repair` is destructive,
  policy/approval/audit/event gated, supports `--dry-run`, rewrites manifest
  objects from the index, removes corrupt variants, quarantines corrupt
  chunks, cleans isolated-pool orphans and tombstones unrecoverable paths.

The generated node-config schema is
`docs/reference/schemas/node-config.schema.json`; the NixOS module mirrors all
cache options and enforces namespace/target/S3 assertions (non-empty
peer/prefetch/build-through namespaces, at least one prefetch target, S3
endpoint+bucket and exactly one credential mode, local backend requiring
default S3 fields). Verification checks include `vm-cache` (stock HTTP,
signing rotation/revocation), `vm-cache-peer` (Tier 0/1/2 + HTTP),
`vm-cache-rollout` (seeding/Tier 1b), `vm-cache-build` (build-through over
Iroh) and `vm-cache-fleet` (multi-node direct/relay/prefetch/build-through/
pins/GC/offline/HTTP). Cache TLS termination is not built in, xz/bzip2 codecs
are not supported, S3 uses an offline deterministic test server (no real
cloud tests) and multi-writer S3 coordination is not claimed.

## Verification links

- [Verification matrix](../verification-matrix.md)
- [Iroh performance baseline](../performance/iroh-baseline.md)
- [Cache benchmark baseline](../performance/cache-benchmark.md)
- [NixOS VM verification spec](../spec/nixos-vm-verification.spec.md)
- [Cache engine/HTTP spec](../spec/cache-engine-and-http.spec.md)
- [Cache tiers/peer spec](../spec/cache-peer-serving-and-tiers.spec.md)
- [Cache trust/build-through/keys spec](../spec/cache-trust-build-through-and-keys.spec.md)
- [Cache operations guide](../operations/cache.md)
- [Cache positioning and limits](../architecture/cache-positioning.md)
- [Agent guide](../agent-guide.md)
