# nod Agent Guide

`nod` is a Universal Nix Orchestration & Deployment Engine. It discovers hosts
from a Nix flake, plans and applies deployments, reconciles declared
integrations through provider adapters, runs a node runtime with optional
GitOps/pull workers, verifies store closures and provides a coordinator worker
library. This guide is the operating contract
for AI agents using the CLI or the MCP server (`nod mcp`). It is
self-contained; the machine contract is schema version 1.

The core knows nothing about any agent vendor or SaaS product. The CLI, the
MCP server, the Unix-socket control server and the node protocol adapters are
thin adapters over the same typed application services. Node-to-node
communication uses the transport-neutral **nod node protocol over Iroh**
(QUIC, NodeId identity, self-hosted or configured relays, direct/LAN
connections) with an optional outbound **TLS gateway fallback**. SSH is not a
nod transport or dependency. The only opt-in inbound TCP listener is the stock-Nix-compatible HTTP binary-cache frontend (`[cache.http]`, disabled by default); everything else opens no inbound TCP listener. Bootstrap,
enrollment-token delivery and operator rescue remain out-of-band.

## Node runtime, capabilities and configuration

One user-facing binary `nod` provides the CLI, `nod mcp`, `nod daemon`, node
runtime capabilities, coordinator observation and optional presets. There are
no separate agent/coordinator binaries and no exclusive node "modes": every
managed node runs the same runtime and differs by explicitly enabled
capabilities plus local preconditions and policy.

A node's capabilities are validated namespaced ids (for example `exec.eval`,
`exec.build`, `exec.activate`, `exec.rollback`, `exec.health`, `exec.probe`,
`exec.status`, `exec.generations`, `exec.store`, `exec.events`, `exec.command`,
`build.execute`, `store.pull`, `store.push`, `store.serve`, `git.sync`, `source.import`,
`provider.run`, `coordinate.plan`, `coordinate.apply`, `coordinate.sync`,
`coordinate.provider`, `peer.connect`, `transport.tls`, `transport.iroh`,
`sign.audit`, `approvals.mediate`, `desired.gitops`, `cache.serve`, `cache.status`,
`cache.push`, `cache.verify`, `cache.gc`, `cache.pin`, `cache.unpin`, `cache.export`,
`cache.delete`, `cache.rebuild`, `cache.fetch`, `cache.peers`, `cache.peer`,
`cache.prefetch`, `cache.keys`, `cache.scrub`, `cache.repair`, plus
plugin/provider ids such as `provider.run.<kind>`). A capability descriptor
declares version, protocol features, requirements (nix, systemd, root,
network, architecture, provider binary/plugin version, open transport and
feature labels), limits, streams/events, stability and metadata. The effective
capability set is **configured enabled capabilities ∩ locally verified
runtime preconditions ∩ local policy allowance**; there is no implicit
all-capable default. Plugin descriptors can be declared in node config
(`capabilities.descriptors`, provider `capability_descriptors`) and provider
manifests (`provider.json`).

Open taxonomies are data or validated ids, not closed lists:

- **Roles, labels, tags** are open metadata and selectors. Roles/tags are
  trimmed, non-empty, bounded, control-character-free; roles are matched
  case-insensitively. Capabilities, not roles, grant or authorize anything.
  **Host availability** (`always-on` default | `intermittent`) is a closed
  host-profile field (`options.nod.availability` or `[hosts.<name>]
  availability`), not a role/tag: it decides whether offline/missing memory is
  pending absence or blocking verification, while observed defects always
  block (ADR-090). `.nod.toml` host overrides apply on sync/reconciler,
  rollback, `sync status --drift` and startup self-check discovery via the
  shared config-applying discovery helper.
- **Secret backends** are open `SecretBackendDescriptor` records (detection
  paths/globs, secret globs, check/rekey argv templates with `{file}`, env
  names, settings). Built-in `sops` and `agenix` descriptors are ordinary
  data; add or override backends in `.nod.toml` `[secrets.backends.<id>]` or
  provider manifest `secret_backends`.
- **Formats/inventory exporters** use open format ids; built-in renderers
  include `mermaid`, `dot`, `json`, `ansible` and `prometheus`.
- **Init templates** accept built-ins `minimal`, `fleet`, `server`, a template
  directory path, or a named template under `$NOD_TEMPLATE_DIR`,
  `$XDG_CONFIG_HOME/nod/templates` or `~/.config/nod/templates`. Scaffold
  output uses the current schema (open `config.nod.roles` lists, `[defaults]`
  /`[fleet]` `.nod.toml`, no legacy `[nod]`/`role = "server"`/SSH).
- **Artifact kinds and transports** are open validated ids. The core artifact
  default/understood kind is `generic`; no closure artifact kind exists in
  core (Nix closures use core store-path distribution). Source transports
  `iroh` and `http` resolve through registered source adapters.
- **Provider optional operations** are a generic advertised list invoked as
  `{op: <operation>, config, ...arguments}`; `adopt` requires the provider to
  advertise `adopt`.
- **Audit operation ids** are open validated strings with typed core
  constructors (`deploy`, `rollback`, `sync`, `provider`, `reconcile`, `agent`,
  `approval`, `store`, `cache`, `cli`, `command`, `policy`, `identity`, `authority`,
  `audit`, `config`); plugins may record any validated id.

`nod iso --format` is a closed format list: strict lowercase `iso`, `raw-efi`
and `qcow2` map to `config.system.build.isoImage`, `config.system.build.raw`
and `config.system.build.qcow` respectively; unsupported values fail with a
typed configuration error listing the supported formats before Nix runs.
When a `raw-efi`/`qcow2` build fails and the host has
`config.nod.deviceImage.enable == false`, the error adds the hint `set
nod.deviceImage.enable = true or provide your own image module`; nod does not
refuse before building and `--format iso`/`isoImage` is unchanged.

**Self-installing device image (ADR-096, layout v1, M2.1).** Enable
`nod.deviceImage.enable = true` on an `x86_64-linux` host to own
`system.build.raw` and `system.build.qcow` (plain definitions; conflicting
definitions fail). Options: `baseName` (default `nod-${hostName}`),
`install.targetDevice` (null = single eligible disk), `install.unattended`
(default false), `install.overwrite` (`empty-only` default; `allow` requires
`unattended = true`), `install.afterInstall` (`reboot`/`poweroff`),
`install.minDiskSizeMiB` (null = payload NAR * 1.3 + ESP + 1 GiB),
`layout.espSizeMiB` (128..4096, default 512), `layout.espLabel` (`NOD-ESP`,
not `ESP`) and `layout.rootLabel` (`nod-root`, not `nod-installer`/`nixos`).
The payload gets mkDefault `/` ext4 and `/boot` vfat by label, systemd-boot on,
GRUB off and EFI variables untouched; assertions require matching filesystems,
`nod.node.identity.nodeId = null`, no secret paths into `/nix/store`, and
`overwrite = "allow"` only with unattended. Each output directory holds
`<baseName>.img`/`.qcow2`, `nod-image.json` (schema `nod-image/v1`, public
`trust` only, no private keys/tokens/ADR-091 authorization keys) and
`SHA256SUMS`.

The minimal installer boots from `/dev/disk/by-label/nod-installer`, runs
`nod-image-install` once after local-fs (interactive tty1 `erase <disk>`
confirmation unless unattended), and reports
`nod-install: result=<installed|already-installed|refused|failed>
reason=<code> stage=<stage>`. Installed-same never writes and powers off;
busy refuses; non-empty requires `overwrite = "allow"`; unattended proceeds
for empty/partial-same (or non-empty with allow). Layout v1 is GPT/EFI
(`nod-esp` ef00 + `nod-root` 8304), offline `nixos-install`, verification,
`installed.json` marker, no rollback, no Disko/ARM/ISO/reproducibility claim.
Only public trust material is in the image; first boot creates
`/var/lib/nod/private/node.key`. Phase 3b/M2.2 implements installer seed
delivery: an optional `/nod-seed/enrollment.token` on the installer medium ESP
(read via an existing ESP mount such as `/boot` or a temporary read-only
mount; schema v1 batch, matching image enrollment pin, unexpired; else
`seed-invalid` before writes) is copied after guard verification and before
the installed marker rename to `/var/lib/nod/private/enrollment.token` (0600
owner `nod`), keeping the medium seed; qcow2 seed delivery is unsupported.
The script has a pure `--plan-only --lsblk-json` mode plus a pure
`--validate-seed` check, and the VM proofs are `tests/nixos/vm-image-install.nix`
(P1 seeded raw medium) and `tests/nixos/vm-enrollment.nix`.

**Device profile module (ADR-097, M2.3).** `nod.deviceProfile` turns one
digest-pinned container image plus settings into a Podman-backed NixOS system
through upstream `virtualisation.oci-containers` and `podman-<name>.service`.
It is a pure NixOS module (no nod tools, off by default, `.nod.toml` cannot
override it). `image.name` is a fully qualified lowercase
`<registry>/<repository>` without tag or digest. Pulled mode requires
`image.digest = "sha256:..."` (hint `skopeo inspect --format '{{.Digest}}'
docker://<name>:<tag>`) and renders `name@digest` with `pull = "missing"`,
never `tag@digest`; archive mode sets an in-store `image.archive`, requires
`image.tag`, and renders `imageFile` with `pull = "never"` and `name:tag`.
`registryAuth` (`registry` defaults to the image registry, `username`,
`passwordFile`) maps to upstream login only for pulled images;
`passwordFile` and `environmentFiles` are absolute runtime path strings (Nix
path literals are rejected and `/nix/store` is refused; they work with any
secret backend and never enter the store or logs). `environment` is
non-secret. Each `containers.<name>` supports `command`, `entrypoint`, `ports`
(IPv4 address default `127.0.0.1`, host default = container port, bridge only,
never edits the firewall), named `volumes` under `stateDir` (default
`/var/lib/nod-profile`, tmpfiles 0755 root directories and 0750 volume
directories owned by `user` or root), numeric `user`, `network`
bridge/host/none, `restart` always/on-failure/never (`Restart=` at
`mkOverride 90`; `always`/`on-failure` retry without giving up with
`RestartSec=2s`, `RestartSteps=6`, `RestartMaxDelaySec=60s`,
`StartLimitIntervalSec=0`) and `resources.memoryMiB` (`--memory=<n>m`) and M2.4
`health { enable = true; http = { path = "/"; port = null; expectedStatus = 200; };
tcpPort = null; startupSecs = 30; startTimeoutSecs = 300; }`. Every
`podman-<name>.service` is added to `nod.healthChecks.systemd.requiredUnits`;
`health.http`/`health.tcpPort` map to `httpProbes`/`tcpPorts` (requiring a
published TCP port or `network = "host"`, refused with `"none"`);
`TimeoutStartSec` is set at `mkOverride 90`; `settleSecs` defaults to the
largest enabled container `startupSecs`; `healthChecks.origins` maps problem
labels to settings for readable findings; `/etc/nod/health.json`
(`nod-health/v1`) is written for daemon + pull-enabled hosts and loaded by the
target worker from the activation closure (missing file = default checks).
With `gitops.pull.local_rollback` (Nix default derived from
`deviceProfile.enable`; runtime default false), a `Degraded` verdict from a
`switch`/`test` activation triggers one automatic rollback to the captured
closure under the deployment lock (`gitops-permit:<id>:local-rollback`),
records a structured outcome/event `pull_local_rollback`/audit `rollback`,
quarantines the failed closure (16, `gitops.pull_closure_quarantined`), and
stores durable `activating → observing → rolling_back → done` state in
`private/pull-local-rollback.json` (schema 1, 0600); `pull-permits.json` stays
v2. `nod sync pull-status` shows `local_rollback` and findings; metrics
`nod_pull_local_rollbacks_total{outcome}` and
`nod_pull_health_verdicts_total{verdict}` carry no host/closure labels.
Evaluation errors carry readable `message`, `setting`, and bounded 16 KiB
`raw_detail` in the envelope; human output prints the setting and points to
`--json` for raw detail. Offline intermittent devices still catch up to head
via ADR-090 (no intermediate activation).
Limits: `x86_64-linux` proof, rootful Podman only, no compose/rootless/Docker,
no IPv6 bind addresses or arbitrary host paths/devices/privileges, no image
pruning, no Podman native `--health-cmd` or container logs, rollback does not
restore application data, no generated forms/UI or existing-repository
overlays (CFG-4/CFG-5; the off-by-default CFG-3 `device-container` template
and intent compiler target hand-written `nod.deviceProfile`), no
reproducibility claim; `vm-device-profile` is the offline two-node proof (TLS
registry, digest pinning, archive mode, secret leak checks),
`vm-device-health-rollback` is the M2.4 health/rollback/offline proof and
`vm-config-intents` proves the greenfield intent build.

**Base/runtime update path and boot assessment (ADR-099, DEC-4).** The
customer-signed NixOS system closure is the only update unit (nod binary,
nixpkgs, kernel, initrd, systemd-boot) and travels through the existing pull
permit, ADR-098 health/local rollback and deployment lock. `nod.bootAssessment`
(`modules/nixos/boot-assessment.nix`, off unless `nod.deviceImage.enable`) sets
upstream `boot.loader.systemd-boot.bootCounting` (`tries` 1..=10 default 3),
kernel parameters `panic=<panicRebootSecs>`/`boot.panic_on_fail`, optional
`watchdog.runtimeSecs` (`systemd.settings.Manager.RuntimeWatchdogSec`),
`rebootAfterBootChange` (default false) and writes
`/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`: `enabled`,
`tries`, `requiredUnits` default `nod-daemon.service`, `settleSecs`,
`rebootAfterBootChange`). Assertions require systemd-boot enabled, GRUB
disabled and nixpkgs with `boot.loader.systemd-boot.bootCounting`. Unit
`nod-boot-check.service` runs before `boot-complete.target`, waits for
`requiredUnits` to stay active with unchanged `NRestarts` for `settleSecs`
(bounded by `timeoutSecs`), and on failure reads the `LoaderBootCountPath`
EFI variable: with tries left it logs `nod-boot: result=failed
reason=<unit> tries_left=<n>` and reboots; exhausted/blessed logs
`nod-boot: result=exhausted` and exits 1 without reboot. On success upstream
`systemd-bless-boot` removes the counter. `nod-boot-recover.service`
(`OnFailure=` of `nod-daemon`) reboots when the profile default loader entry
still has tries left, or when it is exhausted and another non-bad loader entry
exists so systemd-boot can fall back; a blessed entry or exhausted entry with
no fallback does not reboot. Boot success means kernel, initrd, root, stage-2
and required units stay up; network/coordinator/application health stay
ADR-098. `nod.deviceImage` also writes `/etc/nod/device-layout.json`
(`layoutVersion`, `espLabel`, `rootLabel`): a pull permit whose target closure
changes the layout version or labels is refused before activation with
`gitops.pull_layout_incompatible`. On daemon start, when the closure contract
is enabled, the reconciler classifies boot state from `/run/booted-system`,
`/nix/var/nix/profiles/system`, `/boot/loader/entries` (matched to `init=`)
and the EFI variable; a `Fallback` quarantines the failed closure in the
existing `pull-local-rollback.json`, records a `boot_fallback` outcome in
`private/boot-assessment.json` (schema 1, 32 bounded outcomes, 0600, fsync +
`.bak`), emits event `boot_fallback`, audit `rollback` with reason
`boot_fallback`, metric `nod_boot_fallback_total`, and runs `exec.activate
action=boot` on the booted closure to move the profile back. Pull status
gains additive `boot_assessment { state, boot_change_pending, last_outcome }`;
`boot_change_pending` compares booted vs current bootspec kernel/initrd/params
(`PendingReboot`/`/run/reboot-required` unchanged). `rebootAfterBootChange`
records `awaiting_reboot` after a healthy boot-relevant switch, reboots and
records `boot_verified` or fallback. Layout v1 updates in place for life; a
reflash is the last-resort recovery (wipes state/identity). Limits: QEMU
`x86_64-linux`, injected panic, no hardware watchdog/firmware quirks/ESP write
power-loss/broken systemd-boot update proof (M3.2); `vm-base-update` is the
two-VM proof.

Configuration is strict; unknown fields, aliases and legacy names are
rejected:

- **Project config `.nod.toml`**: only `.nod.toml` is discovered bottom-up
  from the flake root/working directory. `[defaults]` accepts `flake` and
  `policy` (relative to the config file); `[fleet]` accepts build/rollout/
  health_checks/hooks defaults; `[hosts.<name>]` accepts `peer_endpoint`,
  `node_id`, `expected_capabilities`, `roles`, `tags`, `availability`
  (`always-on` default or `intermittent`), build/rollout/
  health_checks/hooks; `[integrations.<name>]` declares an integration's
  provider adapter `command`, settings, desired state, apply, interval,
  timeout, order, allowlisted `env`, `env_files`, deletion policy,
  `depends_on` (phased dependencies only: independent integrations cannot
  declare or be depended on, and a dependency cannot run in a later phase),
  `failure_policy` (`abort` default or `continue`) and `runs_on` (hostname
  placement); the retired `[providers.<name>]` section is rejected with an
  error naming `integrations`; `[secrets.backends.<id>]` declares secret
  backend descriptors; `[runtime]` accepts operational defaults. Legacy
  `nod.toml` and `[nod]` or SSH sections are not recognized.
- **Node config TOML (`--node-config PATH`, rendered by the NixOS module as
  `/etc/nod/node.toml`)** sections: `labels`, `tags`, `roles`; `[identity]`
  (`key_path` absolute, pinned `node_id`); `[enrollment]` (`token_file`
  path-only secret, `coordinator_node_id`, `coordinator_addresses`,
  `trust_anchor`, `remote` default false, `display_label`,
  `retry_interval_secs`, `max_backoff_secs`); `[trust]` (`tenant`,
  `trust_domain`, `trust_anchors`,
  optional `revocation_file`); `[[peers]]` entries under `[peers.<name>]`
  (`node_id`, optional `endpoint` ticket, `expected_capabilities`, explicit
  `namespaces` cache grants, `store_serve` core store-path serving grant and
  optional `max_concurrent_requests`/`max_bytes_per_sec` caps applying to
  core and cache serving; empty grants are default-deny);
  `[capabilities]` (`enabled`, optional `descriptors`); `[transport.iroh]`;
  optional `[transport.tls_fallback]`; `[state]` (`root`, optional
  `private_dir`/`shared_dir`); `[policy]` (`trust_anchors` pins
  platform-policy signers; policy file paths are not selected by node
  configuration); `[integrations]` (`reconcile` default false: the daemon
  integration loop; `max_parallel` default 2, range 1..=16: concurrent
  integration workers), `[providers]` (`config_dir`, `enabled` provider adapter
  plugin runners with `name`, `command`, `settings_file`, `capabilities`,
  `capability_descriptors`; the old `providers.reconcile` key is rejected);
  optional `[gitops]` (complete worker/build/pull
  settings with strict scope validation; see the GitOps section below),
  `[coordinator]` (including `[coordinator.enrollment]` `enabled`,
  `pending_ttl_secs`, `max_pending_devices`, `max_tokens`,
  `rate_limit_per_minute`), `[authority]`, `[lease]`; optional `[build]` (distributed
  builder/coordinator config; see the Distributed build section below);
  `[exec.command]` (`enabled`
  default false, `timeout_secs`); `[store]` (core store-path distribution:
  `nix_store_root`, `state_dir`, `[store.serve]` `enabled`/`serve_paths`/
  export/rate/bandwidth/manifest-cache/temp caps, `[store.trust]` trusted/
  revoked nodes and Nix keys/signature policy, `[store.limits]`,
  `[store.transfer]`, `[store.staging]`, `[store.cleanup]`; independent of
  cache/artifacts); `[artifacts]` (generic opaque content only; removed Nix
  closure fields are rejected); `[cache]` (namespace-scoped cache engine,
  disabled by default; `namespace` default `default`, `cache_dir`,
  `chunk_pool` isolated|shared, `compression` zstd|none and level 1..=22,
  `default_compression`, upload TTL/GC grace, `[cache.chunking]`
  min/avg/max, `[cache.quota]` and `[cache.limits]` hard bounds,
  `[cache.trust]` trusted Nix keys/builders, manifest/Nix signature and
  conflict/PoP/closure policy, `[cache.stage]` bounded Tier 1 staging
  quota/TTL/caps, `[cache.fetch]` client source-selection bounds/timeouts/
  quarantine, `[cache.peer]` optional Tier 1b bounded evictable peer cache
  (hard quota, namespaces, rate/concurrency caps, LRU/FIFO, no pins),
  `[cache.seeding]` wave-aware source preference/rollback/availability hints,
  `[cache.prefetch]` explicit policy-gated prefetch targets,
  `[cache.signing]` primary/overlap signing-key selection plus
  `signing_key_paths` (0600 key files), `[cache.build_through]` explicit
  trusted builder `exec.build` policy, `[cache.storage]` optional
  S3-compatible object backend (`[cache.storage.s3]` strict endpoint/bucket/
  prefix/region/path-style/credential file-or-env refs/timeouts/retries/
  multipart/read-your-writes bounds, local default), `[cache.peer]` Tier 1b
  bounded peer cache plus cache-only `allow_store_paths` Tier 0 allowlist,
  `[cache.seeding]`, `[cache.prefetch]`, `[cache.scrub]` opt-in periodic scrub
  schedule/verify-variants/auto-repair, `[cache.http]` opt-in HTTP
  listener/auth/limits, optional server signing key paths and explicit
  upstream HTTP cache URLs for read-through fallback; cache manifests are the
  shared `StorePathManifest`, namespace stays external, and the redb index
  schema is version 2); `[audit.forward]`.
  The source of truth for every field and bound is
  `docs/reference/schemas/node-config.schema.json`; daemon peer serving
  requires the matching enabled capabilities (`store.serve` Tier 0/core
  serving, `cache.serve` Tier 2, `cache.peer` Tier 1b, `cache.prefetch`
  prefetch), while the other cache capabilities advertise/route catalog
  operations and CLI cache commands require `[cache] enabled = true` plus
  policy authorization. Core `[store.serve].enabled` requires the
  `store.serve` capability; enabling `store.pull`, builder roles
  (`node.build`/`build.execute`), `build.execute` nodes and GitOps pull
  targets require node `[identity]` and `[transport.iroh] enabled = true`;
  cache Tier 0 additionally requires `[cache] enabled = true`, peer
  `[peers.<name>].namespaces` grants and `[cache.peer].allow_store_paths`.
  Removed legacy fields (`[artifacts].nix_store_root`/`max_closure_paths`/
  `require_nix_signatures`/`trusted_nix_public_keys`/`serve_store_paths`,
  `[store.serve].namespaces`/`allow_store_paths`) fail strict config load.
- **Trust anchor startup reconciliation**: root-owned configured anchors
  (`[trust].trust_anchors`, peers and enrollment coordinator/`trust_anchor`)
  reconcile into `private/identity-state.json` on daemon startup while
  `trust_version` is 0; adding/removing a node in the config takes effect
  without wiping tenant/trust-domain, enrollments, revocations or version
  counters. Once a signed `TrustUpdate` sets `trust_version > 0`, signed
  anchors own persisted state and startup leaves them unchanged. Empty
  configured anchors do not erase persisted anchors; invalid persisted anchors
  fail startup as a configuration error.
- **NixOS module (`modules/nixos/default.nix`)**: exposes `options.nod`
  (`enable`, `roles` open list, `tags`, `availability` enum
  `always-on|intermittent` default `always-on`, `peerEndpoint`, `nodeId`,
  `expectedCapabilities`, `dependsOn`, `description`, `build`, `rollout`,
  `healthChecks` including M2.4 `settleSecs`/internal `origins`, `hooks`,
  `daemon`, and `node` mirroring the strict node config). `options.nod.daemon` holds runtime service options only (`enable`,
  `socket`, `package`, optional `flakePath`, `configFile`, `policyFile`,
  `eventNotify`, `stateDir`, `environmentFiles`, `user`/`group`,
  `timeoutStopSec`, `extraArgs`); GitOps worker settings live under
  `options.nod.node.gitops` (1:1 with `NodeConfig.gitops`, camelCase),
  distributed builder config under `options.nod.node.build` (distinct from
  the flake per-host `options.nod.build`) and the integration loop under
  `options.nod.node.integrations.reconcile`/`maxParallel`; the fleet module
  exposes `services.nod.integrations` with package providers, `runsOn`,
  `failurePolicy`, PATH wiring and preStart closure checks; the module appends `desired.gitops`
  when `node.gitops` is set, appends `build.execute`/`store.serve`/`store.pull`
  when `node.build` is set and emits no GitOps sync flags on the unit. It
  renders one `nod-daemon` systemd unit with
  `--node-config /etc/nod/node.toml`, optional `--flake`/`--config`/`--policy`/
  `--event-notify`, private/shared state permissions, `UMask 0007`,
  `RuntimeDirectoryPreserve = "yes"` (so `/run/nod` activation records/logs
  and the lock file survive daemon stop/restart), a PATH containing
  bash/coreutils/gawk/git/nix (no SSH packages), installs the node
  config (0644) and system policy (0644 when configured), and creates the
  `nod` service account by default. Non-daemon CLI shells still need `git` on
  PATH; the Git adapter reports a missing `git` executable as a configuration
  error naming PATH/install guidance rather than an internal error (the
  nixfiles NixOS module PATH addition is prepared separately). `node.store.*` carries core store-path
  configuration (`serve`, `trust`, `limits`, `transfer`, `staging`,
  `cleanup`), `node.peers.<name>.storeServe` grants core serving, and
  `node.cache.peer.allowStorePaths` is the cache-only Tier 0 allowlist.
  Runtime-only hosts need no flake path or GitOps scope; assertions cover
  package, state-dir match, GitOps/integration paths, pull authority, builder
  adapter/store-serving plus identity/Iroh requirements (not artifacts),
  `store.pull`/target-pull/`build.execute` identity/Iroh preconditions and
  cache/S3 invariants.

### Transport, network and out-of-band boundaries

- **Iroh** (`[transport.iroh]`): one endpoint per runtime using the node
  Ed25519 key (NodeId == Iroh endpoint id). `enabled` is off by default.
  `relay_mode` is `disabled` | `direct_only` (default) | `configured` |
  `default`; `configured` requires non-empty HTTPS `relay_urls` and supports
  failover and optional absolute `relay_tls_roots` CA files for self-hosted
  relays. `default` explicitly opts into public n0 relays; public relays are
  never used otherwise. Discovery is disabled by default (`discovery.enabled`
  + URLs opt-in). `bind_addr`, `ipv4`/`ipv6` (at least one), `port` (`0` =
  ephemeral), optional `standalone_port_range` / Nix `standalonePortRange`
  (`{ start, end }`, inclusive, `start >= 1`, `end <= 65535`, `start <= end`,
  at most 16 ports, must not include a non-zero `port`), optional
  `max_connections`, `max_streams`, `idle_timeout_secs`,
  `keepalive_interval_secs` and `alpn` (default `nod-node/1`) bound the
  endpoint; when `keepalive_interval_secs` is unset the transport derives a
  default keepalive of `max(1, effective_idle_timeout_secs / 3)` (20 s at the
  60 s default idle timeout), while an explicit `keepalive_interval_secs`
  always overrides it. The daemon owns the stable configured bind
  address/port (`Fixed`) so peers can reach the advertised endpoint; if the
  port is already owned (typically by a local `nod-daemon`), binding fails
  with an actionable address-in-use configuration error naming the configured
  address/port and hinting to use the daemon control/rollout path, stop the
  conflicting process, configure a standalone range, or change
  `transport.iroh.bind_addr`/`port`; it never silently falls back. Standalone
  CLI serving runtimes (artifact/store serving endpoints) bind the first free
  port in `standalone_port_range` ascending when configured (retrying only
  address-in-use; exhaustion is a typed error naming bind IP, range and tried
  ports) and propagate their actual endpoint ticket in-band as
  local/source ticket; without a range they keep the configured fixed port
  (`port = 0` stays ephemeral) and fail with the same address-in-use error on
  conflict. Open only the bounded range UDP ports to fleet peers over the
  mesh. Outbound-only lazy client endpoints (one-shot CLI commands with no
  shared runtime endpoint) bind an ephemeral local UDP port (`0`) while
  preserving the configured bind IP, IP family, relay mode, discovery and node
  identity, because peers are dialed through their advertised `NodeAddr` and
  no inbound listener is attached. Iroh opens **UDP sockets only** (no inbound TCP listener):
  outbound UDP/QUIC to configured relays and peers is required, inbound UDP is
  optional and only improves direct/holepunching, and an outbound-only network
  can work through a configured relay. Relay outage degrades to direct paths
  where reachable or fails/backs off with typed errors/events.
- **Optional TLS fallback** (`[transport.tls_fallback]`, off by default):
  outbound mTLS/HTTP2 gateway on 443 carrying the identical node protocol for
  networks that block UDP/QUIC. Enabling requires an `https://...` `endpoint`;
  optional `server_name`, `trust_anchor` CA file path and `timeout_secs`.
  Strict Iroh-only deployments leave it disabled and cannot traverse networks
  that block UDP/QUIC. It opens no listener and is never SSH.
- **Opt-in HTTP binary cache** (`[cache.http]`, off by default): the only
  inbound TCP listener nod can open, serving one configured namespace as a
  plain-HTTP stock-Nix compatibility surface (TLS/mTLS termination is not
  built in; terminate TLS at a reverse proxy). Enabling `cache.enabled` plus
  `cache.http.enabled` requires an explicit `listen = "IP:port"`; it serves
  `GET/HEAD /nix-cache-info`, `GET/HEAD /<hash>.narinfo` (optional
  `?compression=zstd|none`), `GET/HEAD/Range` on `nar/<file>` (206/416,
  immutable headers) and the Nix PUT staging (`nar/<file>`) + narinfo atomic
  commit write flow (re-verifies hashes/trust/closure/conflict/PoP, signs,
  idempotent retry). Core/cache store-path serving (`[store.serve]` plus
  namespace/peer grants for cache scope) keeps this stock HTTP frontend
  unchanged. Authentication supports netrc/basic, bearer tokens
  from a mode-0600 hashed auth file (`{"version":1,"credentials":[...]}` with
  `name`, `kind` basic|bearer, `secret_hash` sha256:<hex>, `namespaces`,
  `permissions` read|write) and daemon agent tokens (`allow_agent_tokens`
  default true), scoped by namespace and permission; `read_policy` is
  `public` or `authenticated` (default authenticated, writes always
  authenticated). Body size, global rate, concurrency and staging TTL limits
  bound requests; 401/403/409/413/429/503 map to typed failures, admin/unknown
  paths return 404 and secrets are never logged or included in responses.
  Listener state is the local sharded chunk store + redb metadata index under
  `<state.shared>/cache` (rebuildable from manifest/chunk objects).
- **Store-path transport and cache peer tiers** (`[store]`, `[store.serve]`,
  `[peers.<name>].store_serve`/`namespaces`, `[cache.peer].allow_store_paths`):
  core store-path distribution moves closures path-by-path over Iroh
  (`nod-node/1` `store-path-v1` messages with core scope) using signed closure
  pages, signed `StorePathManifest`s, FastCDC/BLAKE3 chunks and shared
  Nix/staging/GC primitives; `[store.serve].enabled` publishes static
  `serve_paths` and explicit roots, and serving requires a peer grant
  `store_serve = true`, a published closure binding and the `store.serve`
  capability. `nod store pull|serve` and GitOps/build use this core path with
  no `[cache]`/`[artifacts]` dependency. Cache Tier 0 uses the same
  `store-path-v1` protocol with cache scope and requires `[cache] enabled`,
  `[store.serve].enabled`, peer namespace grants and cache-only
  `allow_store_paths`; it serves authorized local paths on demand,
  exporting/chunking deterministically under a temporary GC-root lease and
  retaining zero persistent chunk copies. Requests are authorized per
  namespace/scope by explicit grants (default-deny); peer tiers derive from
  configured `expected_capabilities` (`store.serve` Tier 0, `cache.peer` Tier
  1b, `cache.serve` Tier 2). Serving resolution is Tier 2 then local Tier 0
  (dropping duplicate Tier 1b copies) then Tier 1b, and is bounded by
  export/rate/bandwidth/concurrency limits plus bounded manifest metadata.
  Store-path streams share one verified temporary NAR per `(path, nar_hash,
  nar_size)` across overlapping streams and remove it when the last closes;
  writes time out after 30 seconds, active streams keep the Iroh connection
  open despite the idle timer, and stale reused client connections are
  evicted and retried once. Iroh endpoint tickets are public addressing
  metadata (node id plus addresses/relay URL), never private keys or
  credentials; reports/events/audit/metrics/logs still omit them while
  explicit serve/closure outputs and `store pull --source` carry them as
  addressing inputs. Denial events are bounded (1 per peer per second, 100
  global) and global rate limits are checked before denial/accounting.
  Tier 1 staging (`[cache.stage]`) is ephemeral bounded scratch
  under `<cache>/stage` with a hard quota, TTL/startup cleanup and purge after
  successful import; it is not a retention tier. Optional Tier 1b
  (`[cache.peer]`, `cache.peer`) is a default-off, hard-quota, namespace-scoped
  bounded peer cache under `<cache>/peer-cache` with deterministic LRU/FIFO
  eviction, no pins, active-read-safe eviction and corruption quarantine;
  nodes serve it over the same Iroh chunk-mesh protocol only after explicit
  peer grants, and content enters only through authorized prefetch/admission.
  Clients skip verified local paths, resume staged chunks, resolve manifests
  with trust/signature/closure verification and select sources in order:
  earlier-wave or previous-generation authorized Tier 0, other Tier 0, Tier
  1b, Tier 2, explicit upstream HTTP caches (read-through fallback), then
  load-capped peers. TTL-bound availability hints come from configured peers
  and read-only coordinator snapshots; they never authorize access, and after
  import nodes record local Tier 0 availability (best-effort hint-port publish;
  no coordinator snapshot rewrite). Source failures/corruption are quarantined
  with backoff. `nod cache prefetch` (catalog `cache_prefetch`, policy/
  approval/audit/event/usage gated) fills the local store or configured Tier 1b
  peer cache explicitly, never fleet-wide. No mDNS/DHT/public discovery, no
  inbound TCP for peer serving and no fleet-wide mirroring exist.
- **No SSH**: there is no SSH deployer/health/store adapter, no SSH bridge,
  no `ssh_args`, no remote script path, no `nod ssh`/`nod repl`, no
  `nix copy --to ssh://`, no Git-over-SSH inside nod, and no
  `nod bootstrap`/`nixos-anywhere`/`disko` provisioning. Out-of-band install of
  the runtime/NixOS module/image, one-time enrollment-token delivery and
  rescue of an unreachable node are external operator actions; external SSH
  for rescue is allowed but is not a nod adapter.

### State directory layout

One current on-disk layout is supported; legacy pre-layout files at the state
root are rejected.

| Path | Mode | Contents |
|---|---|---|
| `<state-dir>` | `0750` | root (not group-writable) |
| `<state-dir>/private` | `0700` | daemon-private state (`0600` files, atomic rename) |
| `private/node.key` | `0600` | node Ed25519 key (or `identity.key_path`) |
| `private/identity-state.json` | `0600` | enrollment/trust/rotation/revocation state |
| `private/operation-journal.json` | `0600` | bounded operation idempotency journal |
| `private/approvals.json` | `0600` | approvals, pending requests, consumed assertions (v3) |
| `private/agents.json` | `0600` | hashed agent credentials (v1) |
| `private/audit.jsonl`, `audit.key`, `audit.head`, `audit.lock` | `0600` | signed audit chain, key, head anchor, lock |
| `private/authority-state.json` | `0600` | authority epoch, desired-state revision, lease |
| `private/platform-policy.json` | `0600` | signed platform policy layer |
| `private/pull-permits.json` | `0600` | target pull-permit queue, latest/result history, epoch/sequence watermarks (schema v2; embedded authorization stripped in customer-held mode) |
| `private/release-authorizations.json` (+ `.bak`) | `0600` | customer-held release floor, highest binding, last authorization and queued authorization documents (schema v1; `.bak` is never an automatic downgrade) |
| `private/pull-local-rollback.json` | `0600` | device-local rollback in-flight stage/outcomes/quarantine (schema v1, bounded 64/16) |
| `private/boot-assessment.json` | `0600` | boot assessment outcomes/awaiting_reboot (schema v1, bounded 32, `.bak` sibling) |
| `private/build/state.json` | `0600` | builder lease/fencing/nonce/result replay state (schema v2, bounded histories) |
| `private/enrollment-registry.json`, `private/enrollment.lock` | `0600` | coordinator enrollment tokens/uses/devices registry (schema v1) and lock |
| `private/enrollment-pending.json` | `0600` | device frozen pending enrollment flow (schema v1, no token credential) |
| `private/enrollment.token` | `0600` | device/installer enrollment token file (never rendered inline, <=16 KiB, regular file) |
| `<state-dir>/enrollment-status.json` | `0644` | device secret-free enrollment state (`state`, `code`, `label`, node/coordinator ids, pending expiry, last error) |
| `<state-dir>/audit.pub` | `0644` | public audit verification key |
| `<state-dir>/shared` | `2770` (setgid) | group-writable operational shared state (`0660` files) |
| `shared/state.json` | `0660` | reconciler state document (schema v3; internal memory including bounded `verified_history` for `nod sync rollback`) |
| `shared/gitops-rollout.json` | `0660` | persisted GitOps rollout state (schema v3; revision, plan hash, phase/wave, hosts/builds including `current_closure_digest`/`current_store_sources` provenance, permit and integration node states) |
| `shared/runtime.lock` | `0660` | single daemon runtime PID lock (any `nod daemon`) |
| `shared/sync.lock` | `0660` | GitOps writer PID lock (GitOps daemons and one-shot apply/sync) |
| `shared/events.jsonl` (+ `.1..3`) | `0660` | event journal rotated at 8 MiB |
| `shared/integrations/` | `2770` | integration ownership, rollback plan, lock and `<name>.revisions.json` verified declaration history (schema v1, bounded 20) keyed by declaration name (legacy `shared/providers/` files are read and migrated on save) |
| `shared/coordinator-state.json` | `0660` | coordinator observation snapshot |
| `shared/artifacts/` | shared | default generic content-addressed artifact cache (`iroh-blobs` opaque content only) |
| `shared/store/` | `2770` dirs / `0660` files | core store-path distribution state: `staging/chunks/<scope>/<2 hex>/<blake3>`, `staging/ops/` (owner/pid/expiry/needs/touched records), `staging/.lock`, `staging/tmp/`, `tmp/`, pid-labeled temporary `leases/`, persistent `roots/<sha256(root)>.root`, `locks/root-*.lock`/`locks/path-*.lock`/`locks/published.lock` and `published.json`; cleanup is non-destructive by dead pid/TTL (`staging.ttl_secs`, `cleanup.temp_ttl_secs`, `cleanup.stale_lease_ttl_secs`, `cleanup.published_root_ttl_secs`); independent of cache/artifacts (optional `[store].state_dir`) |
| `shared/build-artifacts/{graphs,blobs}` | shared | content-addressed build graph documents and build artifact blobs (generic artifacts) |
| `shared/build-campaigns/` | `2770` dirs / `0660` files | distributed build campaign documents `<campaign-id>.json` (schema version 2) and per-campaign `<campaign-id>.lock` |
| `shared/cache/` | `2770` dirs / `0660` files | default namespace cache: sharded `chunks/`, shared `StorePathManifest` objects `manifests/ns-<namespace>/<2 hex>/<manifest_hash>.json`, lazy `variants/`, `metadata.redb` (schema version 2), ephemeral `stage/` Tier 1 scratch, optional bounded `peer-cache/` Tier 1b (no pins), `keys/<namespace>.json` public key lifecycle/revocation state (0660), `gc-roots/` persistent import GC roots, scratch `tmp/`/`staging/` (cleaned on startup) and `tier0-gc-root-leases/` temporary export roots; with `[cache.storage] backend = "s3"`, immutable chunk/manifest/variant objects live in the configured bucket and local state keeps the rebuildable index, staging/temp and keys |

## Discovery

- `nod capabilities` lists every machine-facing operation.
- `nod capabilities --json` returns the catalog in the standard envelope,
  including each operation's `id`, `title`, `description`, `group`, `effect`,
  `scope`, `idempotency`, `open_world`, `long_running`, `streaming_events`,
  `mcp_exposed`, `required_node_capabilities`, `approval`, derived
  `annotations`, and input/output JSON Schemas (root output schema is
  `Envelope<Output>` with `"type": "object"` alongside the success/error
  branches for MCP `outputSchema` compatibility).
- `nod --help` and `nod <command> --help` show human CLI usage.
- JSON Schemas are generated from the Rust DTOs (JSON Schema 2020-12) and
  committed under `docs/reference/schemas/`; regenerate with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.

The v1 catalog contains **69 operations**: `capabilities_list`, `fleet_status`,
`fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`, `rollback_apply`,
`sync_status`, `pull_status`, `sync_plan`, `sync_apply`, `sync_rollback`, `daemon_status`, `daemon_metrics`,
`daemon_fleet_status`, `daemon_ownership`, `daemon_events`, `daemon_trigger`,
`daemon_pause`, `daemon_resume`, `daemon_reload`, `daemon_drain`,
`coordinator_status`, `coordinator_nodes`, `coordinator_queue`,
`coordinator_leases`, `integration_status`, `integration_plan`,
`integration_apply`, `integration_rollback`, `integration_check`, `audit_list`,
`approval_request`, `store_pull`,
`store_serve`, `cache_serve`, `cache_status`, `cache_push`, `cache_verify`,
`cache_gc`, `cache_pin`, `cache_unpin`, `cache_export`, `cache_delete`,
`cache_rebuild_index`, `cache_peers`, `cache_fetch`, `cache_prefetch`,
`cache_keys`, `cache_key_rotate`, `cache_key_retire`, `cache_key_revoke`,
`cache_scrub`, `cache_repair`, `build_plan`, `build_status`, `build_cancel`,
`build_builders`, `build_queue`, `build_leases`, `enrollment_status`,
`enrollment_tokens`, `enrollment_token_issue`, `enrollment_token_revoke`,
`enrollment_devices`, `enrollment_device_accept`,
`enrollment_device_reject`, `release_authorization_status` and
`release_authorization_verify`. They are also the MCP tool names except
`capabilities_list` and the credential-returning `enrollment_token_issue` (67
MCP tools; 35 read-only with `--read-only`; 18 declare `streaming_events:
true` including `build_plan`). Enabling the off-by-default `[config_layer]`
gate adds the read-only CFG-2 operations `config_check`/`config_explain` and
CFG-4a `config_export` plus the state-changing CLI/catalog-only CFG-3/CFG-4a
operations `config_propose`, `config_init`, `config_commit` and
`config_freeze`, `config_gate` and `config_handover` (78 catalog operations, 70 MCP tools, 38 read-only tools with
`--read-only`; only `config_check`/`config_explain`/`config_export` are MCP
tools); with the gate off those operations and tools are absent and the
counts above are unchanged.
`open_world` is true for operations that may interact with external entities —
node peers, Nix builds or the store, provider APIs or remote daemon endpoints —
and false for purely local metadata, audit, approval-request or coordinator
snapshot operations.

## Configuration layer (`nod config check` / `explain` / `init` / `set|add|override|remove|exclude-module|refresh|retract|propose|adopt|release|detach` / `commit` / `undo` / `export` / `freeze` / `gate`, CFG-2/CFG-3/CFG-4a/CFG-4b/CFG-4c/CFG-4d/CFG-5a/CFG-5b-1)

CFG-2 read-only check/explain, the CFG-3 greenfield intent compiler, the
CFG-4a existing-repository intent compiler, the CFG-4b intent schema v2/loader
v2 slice, the CFG-4c hand boundary/apply gate slice, the CFG-4d repo-own
option preference/in-scope brings slice, the CFG-5a Policy v2/commit
approval/config audit slice and the CFG-5b-1 apply-side Policy v2/apply audit
slice are an experimental surface,
**off by default**, enabled only by strict project configuration in
`.nod.toml`:

```toml
[config_layer]
enabled = true                  # default false
intents_dir = "nod/intents"     # optional; relative, non-empty, no `..`
apply_gate = "off"              # optional: "off" (default) or "required" (CFG-4c)
```

Unknown keys under `[config_layer]` are configuration errors (exit 2).
There is no CLI flag, environment variable, JSON input field, NodeConfig field
or NixOS module option that enables it; `.nod.toml` is the only gate. With the
gate off, `nod config check` and `nod config explain` return
`config.feature_disabled` (exit 2) before any evaluation or write, and the
catalog/MCP surface omits all configuration operations (`config_check`,
`config_explain`, `config_export`, `config_propose`, `config_init`,
`config_commit`, `config_freeze`, `config_gate`, `config_handover`). `nod config` bare and `nod check`
(repository quality gate) are unaffected. CFG-2 check/explain needs no daemon,
node config, intent file or anchor; CFG-3 writes need a greenfield layout-v1
repository (`nod/loader.nix`, `nod/intents/<id>.json`, `.gitkeep`) such as the
`device-container` template (`nod init --template device-container`); CFG-4a
adopts an existing layout-v1 repository whose anchor is hand-placed (see
below).

Commands and catalog operations:

```text
nod config check [--flake PATH] [--base REV] [--on SYSTEM] [--path OPTION]...
                 [--surface ID] [--raw] [--full]
nod config explain <OPTION> [--flake PATH] [--base REV] [--on SYSTEM]
                  [--surface ID] [--raw]
nod config set|add|override <OPTION> <JSON|--str VALUE|--package ATTR...>
                  (--on SYSTEM... | --all | --tag TAG | --role ROLE)
                  --reason TEXT [--id ID] [--order N] [--freeze] [--dry-run]
                  [--flake PATH] [--surface ID]
nod config remove <OPTION> <JSON>... (--on SYSTEM... | --all | --tag TAG | --role ROLE)
                  --freeze --reason TEXT [--keys] [--id ID] [--dry-run]
                  [--flake PATH] [--surface ID]
nod config exclude-module <PATH> [--modules-path]
                  (--on SYSTEM... | --all | --tag TAG | --role ROLE)
                  --reason TEXT [--confirm-fallout] [--id ID] [--dry-run]
                  [--flake PATH] [--surface ID]
nod config refresh <ID>... --reason TEXT [--dry-run] [--flake PATH] [--surface ID]
nod config retract <ID> --reason TEXT [--dry-run] [--flake PATH]
                  [--surface ID]
nod config propose --file FILE [--dry-run] [--flake PATH] [--surface ID]
nod config set|add|override|remove|exclude-module ... --commit [--branch [NAME]]
nod config retract <ID> --reason TEXT --commit [--branch [NAME]]
nod config init [--verify] [--upgrade] [--base REV] [--dry-run] [--flake PATH]
nod config commit [--proposal DIGEST] [--branch [NAME]] [--message TEXT]
                  [--reprove] [--approval ID] [--flake PATH]
nod config undo [REV] --reason TEXT [--dry-run] [--flake PATH]
nod config export [--system SYSTEM] [--intent ID...] [--out PATH] [--force]
                  [--flake PATH]
nod config freeze --reason TEXT [--dry-run] [--flake PATH]
nod config adopt <OPTION> (--on SYSTEM... | --all | --tag TAG | --role ROLE)
                  --reason TEXT [--dry-run] [--commit [--branch [NAME]]]
                  [--flake PATH] [--surface ID]
nod config release <ID>... --patch FILE --reason TEXT [--dry-run] [--commit]
                  [--flake PATH]
nod config detach <ID>... [--patch FILE] --reason TEXT [--dry-run] [--commit]
                  [--flake PATH]
nod config gate --base REV [--revision REV] [--accept-cross-system SYSTEM...]
                  [--accept-drift] [--flake PATH]
```

`--commit [--branch]` on `set|add|override|retract|propose` runs propose then
commit with two independent policy authorizations (`--branch` requires
`--commit`; `--commit` with `--dry-run` is invalid input).

- `config_check` (ReadOnly, no fleet host scope, pure/idempotent, open-world,
  long-running, `streaming_events: false`) compares the base Git commit
  (`--base`, default `HEAD`, resolved as `<rev>^{commit}`; no implicit
  merge-base and no fetch) with the candidate working tree (tracked/staged
  edits only; untracked files counted but never included) on discovered NixOS
  flake systems. A clean tree at the same commit returns `status: no_changes`
  without option evaluation; other base failures are `config.base_unavailable`
  (exit 2), never a checkout fallback.
- `config_explain` (same catalog metadata) explains one exact option path
  (dot-separated CLI segments with optional JSON-quoted segments, or JSON
  `option` segment arrays) or a `ValuePath` below the longest declared prefix
  with `value_paths_allowed = true` (freeform/`attrsOf` leaf). It shows the
  descriptor subset, effective value, definition waterfall (strongest first:
  file/priority/owner/effective/value, with origin availability), reach across
  all discovered systems (`defined_on`, `effective_on`, `not_evaluated`), and
  paired states only when `--base` is supplied. Unknown paths return
  `config.option_not_found` (exit 2) with `{path, system?}` details; there are
  no fuzzy suggestions and `config.ambiguous_option` is reserved and never
  emitted. `--on SYSTEM` filters detailed system reports to one discovered
  system while reach/I2 still evaluates all discovered systems; unknown system
  is `config.system_not_found` (exit 2). With `--base`, a base evaluation
  failure keeps candidate observations visible and marks paired states
  `unprovable(base_evaluation_failed)`.
- Only the NixOS flake surface (`"nixos"`) is implemented in CFG-2. Requesting
  another surface (`--surface home-manager`, etc.) returns
  `config.unsupported_surface` (exit 3); Home Manager, nix-darwin, non-flake
  project expressions, flake outputs/devshells and hidden systems are named as
  coverage limitations (`hidden_systems: "not_discovered"`,
  `hidden_systems_not_discovered`, etc.), never silently treated as covered.
  No systems discovered is `config.no_systems` (exit 2). Every discovered
  system is reported, including systems whose evaluation fails
  (`not_evaluated` with a stable reason).
- Derived states (pure domain from paired observations): `effective_sole`,
  `effective_merged`, `effective_default`, `already_set`, `overrules_hand`
  (`files`, `shadowed_hand`), `shadowed` (`files`, `priority`), `conflicting`,
  `invalid`, `unprovable` (`hand_under_override_unverified`,
  `origin_unavailable`, `base_evaluation_failed`, `option_not_declared`, …).
  Missing origin metadata never guesses files or priorities. Missing base
  view with effective nod-owned definitions is
  `unprovable(hand_under_override_unverified)` rather than proven; the NixOS
  adapter reports `base_view: true` (CFG-3 A7) and disables the loader through
  `extendModules` when the anchor exposes `nod.intents.enable`.
- Proof levels: level 0 schema/syntax + read-only lock preflight; level 1
  structural marker only when the surface reports `structural_marker` and the
  marker option is present (`not_evaluated(no_anchor)` when absent; unreadable
  minimal intent id/scope scan yields `not_evaluated(intent_schema_deferred)`,
  never proven); level 2 paired values/definitions; I2 target-path isolation
  only with explicit `--on` (`not_evaluated(no_explicit_scope)` otherwise);
  I3 closure proof and level 4 full systems are `not_evaluated` with deferred
  reasons and excluded from the overall status in interactive (default) mode;
  `--full` evaluates them for CFG-3.
- No writes or effect authority: CFG-2 never writes/deletes repository files,
  never updates `flake.lock`, moves Git refs/index/worktree, builds, activates,
  writes nod state/cache/audit, or opens a daemon/socket. Every Nix invocation
  passes `--no-update-lock-file`, `--no-write-lock-file`, pure evaluation and
  `allow-import-from-derivation false`; `--impure` and `--accept-flake-config`
  are never passed, and lock failure is reported (`config.lock_unusable` for
  explain; check level-0 `failed`). Bounds: 120 s per query, 600 s total,
  concurrency 2, raw detail cap 16,384 bytes (tail-truncated). Values and raw
  output are redacted before leaving infrastructure (`[secrets.backends.<id>]`
  `secret_globs` plus conservative credential/token/private-key/password/
  URL-userinfo patterns); redaction failure fails closed
  (`config.secret_redaction_failed`, exit 3 for explain; raw omitted with
  `redaction_unavailable` for check). `--raw` is opt-in; raw text is never the
  primary code/state. Option descriptions are untrusted display data.
- Exit codes: `check` 0 for `proven`/`no_changes`, 1 for report
  `failed`/`unprovable`/`not_evaluated` (the success envelope is still printed
  with `ok: true` and `report.status` is the verdict), 2
  invalid/config/not-found/feature-disabled, 3 refused/unsupported
  policy/surface, 4 unavailable/timeout/incompatibility. `explain` exits 0
  when a report is returned (including per-system `unprovable`), 2/3/4 as
  above, 1 when no report can be returned. `--json` emits exactly one envelope
  with `operation` `config_check` or `config_explain`; `--json-stream` is
  rejected with `invalid_input` (exit 2).
- Governance: policy v1 allow/deny applies by capability
  (`config_check`, `config_explain`, `config_propose`) with an empty host
  list (host-scoped rules never match) and decisions stay byte-identical.
  CFG-5a adds **Policy v2** option-path/surface rules: version 2 rules may
  add `surfaces` (1..=64 byte ids/globs) and `option_paths` (dotted patterns
  using `display_dotted` quoting; unquoted `*` matches one segment with
  policy glob semantics, quoted segments are literal, `**` and unquoted `?`
  are rejected). Subjects come from compiled intents and resolved
  `scope.systems` (bounded to 1,024 paths/256 systems, refuse
  `config.policy_subject_too_large`, never truncate) for `config_propose`,
  `config_handover`, `config_freeze` and `config_commit`;
  `config_check`/`explain`/`export`/`gate`/`init` remain capability-only.
  Matching is first-match and effect-dependent: `allow` requires every path
  within some pattern (and every system in scope); `deny`/`require_approval`
  matches any overlapping path (either is a prefix of the other) or any
  system matching scope. Restricted `surfaces`/`option_paths` never match an
  absent subject; `max_hosts` counts subject systems. `config_commit`
  approvals bind the bare 64-hex `ProposalDigest` (catalog approval target
  plan-required; `nod config commit --approval ID`, `nod approve
  --capability config_commit --proposal-digest <hex>` / `--plan-hash`);
  missing approval is `policy.approval_required` (hint to run `config commit
  --approval`), a missing digest under `require_plan` is `plan.required`, and
  evidence intent-set digest mismatch is `config.evidence_mismatch`. Only
  `nod approve` and daemon pending requests create approvals; an approver
  actor with an `agent` identity is refused for every capability with reason
  `agent_not_allowed` (CFG-5b-1 global ban; stored old agent approvals and
  signed ApprovalAssertions with a LocalAgent approver are refused too;
  agents may request and consume approvals). Under a version 2 policy one
  signed audit entry (`operation: config`, `outcome: committed` or `failed`
  when an approval was consumed but commit failed, capability `config_commit`,
  approval id, revision commit id, redacted canonical JSON detail ≤4 KiB) is
  recorded per config commit; a missing/failing audit store adds warning
  `config.audit_unavailable` to the receipt and never rolls back. Intents
  unreadable for a subject fail closed (`config.policy_subject_unavailable`).
  CFG-5b-1 extends Policy v2 to `deploy_apply`: step 1 authorization stays
  unchanged; when a version 2 document is loaded and the plan carries
  `config_gate`, the apply subject is derived from the verified gate record
  (surface, plan target hosts with inventory tags/roles, changed paths delta
  or all revision paths with `subject_basis: revision_full` when the record
  or verified base is unavailable), digest/changed-id mismatches refuse
  `config.evidence_mismatch`, and its permit tightens step 1 (approval OR,
  plan OR, `max_hosts` min, canary constraints). Restricted rules matching
  `deploy_apply` without a subject (including `*`/combined globs) refuse
  `config.policy_subject_unavailable`; `sync_apply` fails closed the same way
  while its gate-required refusal stays `config.apply_gate_path_unsupported`;
  rollback paths are exempt. One deploy approval remains bound to the
  existing `GitOpsPlan.plan_hash` (which covers `config_gate`), and a governed
  apply under v2 writes one signed v5 audit entry (`operation: config`,
  `outcome: applied|failed`, capability `deploy_apply`, host `local`, gate
  revision, approval id, deploy `run_id`, bounded ≤4 KiB redacted canonical
  detail `{gate_digest, plan_hash, base_revision, revision,
  intent_set_digest, changed_ids[≤64], surface, systems[≤64], paths[≤64],
  subject_basis, truncated}`). Structured audit v6, the ADR-091 gate wire
  field, `config_propose`/`handover`/`freeze` approvals, descriptor
  metadata/forms, the `secret` kind and service integration stay deferred
  (CFG-5b-2/5c–5e).

### Greenfield intent compiler (CFG-3)

CFG-3 writes typed intents into greenfield layout-v1 repositories, proves the
change at levels 0–4, and keeps or reverts it. It needs no daemon and writes no
nod state.

- Layout v1: `nod/loader.nix` (canonical loader v1; missing →
  `config.anchor_missing`, modified → `config.loader_unrecognized` /
  `unprovable(loader_modified)`), `nod/intents/<id>.json`,
  `nod/intents/.gitkeep`; writes require `intents_dir = "nod/intents"`
  (`config.layout_unsupported`). Intents are schema v1 (exact fields; literal
  `{kind:"literal",data}` only; explicit non-empty sorted unique
  `scope.systems`; `surface: "nixos"`; reason 1–500 nonblank bytes; optional
  add-only `order` 0..10000; optional `provenance.template`; reserved
  `nod.intents.*` rejected). Default id is deterministic
  `<op>-<slug(path)>-<8 hex>`.
- Operations: `set` plain priority 100 (scalars/records only), `add` `mkOrder`
  default 1500 (order option; list ties sorted by id) or plain definition on
  `attrsOf`, `override` `mkForce` priority 50, `retract` deletes the file.
  `set` on a list/attrs collection or `add` on scalar/record →
  `config.op_mismatch`; one `set`/`override` per (surface,path,system), many
  `add`s (`config.duplicate_claim`).
- Commands (all return `config.feature_disabled` exit 2 before any work when
  `[config_layer] enabled = false`):
  `nod config set|add|override <OPTION> <JSON|--str VALUE> --on SYSTEM...
  --reason TEXT [--id ID] [--order N] [--dry-run] [--flake PATH]
  [--surface ID]`, `nod config retract <ID> --reason TEXT [--dry-run]`, and
  `nod config propose --file FILE [--dry-run]`. JSON file shape:
  `{changes:[{op,path,value?,systems,id?,order?}],reason,dry_run?,surface?}`
  (`deny_unknown_fields`). CLI `set|add|override` accept a JSON literal or
  `--str`; CLI sorts/dedups `--on`; JSON files must already be sorted/unique.
- `config_propose` is catalog operation `config_propose` (StateChanging,
  Idempotent, open-world, long-running, scope `None`, required capability
  `exec.eval`, feature `config_layer`, `mcp_exposed: false`; CLI/catalog only,
  already enforced by the operation). Policy v1 allow/deny uses an empty host
  list (`config_propose` capability); host-scoped rules and
  `require_approval` fail closed before any write; no nod audit record is
  written (Git history plus intent `actor`/`reason` are the trail).
- Refusals before write on pre-write evaluation P: highest priority ≤ 50
  (`set`/`override`) → `config.locked_by_hand`; `< 100` (`set`) →
  `config.shadowed_by_hand`; undeclared path → `config.option_not_found`;
  failed type check → `config.value_type_mismatch`; reserved path →
  `config.reserved_path`; literal value matching secret patterns →
  `config.secret_value_refused`; unstaged edits on a target →
  `config.intent_dirty`; gitignored target → `config.intents_ignored`; non-Git
  or missing repo adapter → `config.repository_unsupported`; symlinks and
  paths outside the repository are refused.
- Write model: `flock` on `<git-common-dir>/nod-config.lock` (0600); atomic
  temp write/fsync/0644/rename; stage exactly touched paths with
  `git update-index --add --remove`; evaluate candidate Q and run the write
  gate; keep when satisfied, otherwise/dry-run restore exact prior bytes and
  index entries. No commit/branch/PR. Concurrent edits to other paths →
  `config.concurrent_modification` (exit 4, retryable); busy lock →
  `config.workspace_locked` (exit 4, retryable); write/restore failures →
  `config.write_failed`/`config.restore_failed` (exit 1; message names exact
  paths/blobs). Literal values enter the preview and the world-readable Nix
  store; use runtime path fields such as `passwordFile` for secrets.
- Outcomes/exit codes: `kept`, `dry_run`, `no_change` exit 0; `reverted` exits
  1 with a success envelope and report; invalid input 2; policy/refusal 3;
  timeout/workspace lock/concurrency 4. Report fields: `outcome`, `changes`
  (id/op/path/systems/file/file_action/digest), `intent_set_digest`,
  `proposal_digest`, `loader`, full `check`, `preview{nix,redacted}`,
  `gate{required,satisfied,blocking}`, `index{staged,restored}`.
- `config_check --full` and `config_propose` proof: level 0 schema/claims/
  loader/lock/admissibility/secret scan; level 1 marker on Q = expected ids
  and `nod.intents.system` = system name, base-view V = `[]`
  (`anchor_system_mismatch`); level 2 paired P/Q/V states and add preservation
  (`add_dropped_base_elements`); I2 target paths unchanged on out-of-scope
  systems (`no_out_of_scope_systems`); I3 three-way B(P)/C(Q)/V attribution
  per out-of-scope system (`source_coupling`, `cross_system_reference`,
  `unchanged`, `closure_evaluation_failed` unprovable; dependency paths not
  computed → `cross_system_dependency_path_unavailable`); level 4 Q toplevel
  `drvPath` for every discovered system plus failed assertions/warnings
  (`assertion_failed` fails, `closure_evaluation_failed` unprovable). Write
  gate requires levels 0–2 proven, I2 proven or vacuous, and level 4 proven on
  in-scope systems; any fail/unprovable/timeout reverts. Out-of-scope I3 is
  reported and not blocking until CFG-4. In-scope option diffs/effects/brings
  were deferred (`option_diff_deferred`); CFG-4d replaces this with
  `option_diff_not_requested` or the opt-in `--brings` report.

### Existing-repository intent compiler (CFG-4a)

CFG-4a reuses layout v1 and loader v1 unchanged and never writes `.nod.toml`
or inserts an anchor. The flake root must equal the Git toplevel. The anchor
is one hand-placed import per builder (`(import <rel>/nod/loader.nix { system
= <name>; })`; literal, builder argument, genAttrs/mapAttrs attr name, or an
output-level `extendModules` mapping) and is valid only from evaluation
(`LoaderInfo` present/version `1` or `2` matching detected loader file/canonical
digest/system name/base-view marker `[]`), producing per-system anchor states
and repository coverage
`unanchored|partial|complete`. Every non-init write requires complete coverage
(`config.anchor_incomplete`, exit 3).

- `nod config init [--verify] [--upgrade] [--base REV] [--dry-run]`: scaffolds
  only `nod/loader.nix` (canonical loader v2; `--upgrade` with equivalence
  gate) and `nod/intents/.gitkeep` (A13 write model) or verifies
  read-only coverage/inert proof (marker `[]` on C and V, drvPath C == V;
  B != C warns `anchor_edit_changed_closure` with both paths). Refusals:
  modified loader `config.loader_unrecognized`, non-intent entries in
  `nod/intents` `config.layout_unsupported`, canonical loader already present
  `no_change`, frozen loader `config.layout_frozen`. Gate compares Q toplevel
  closures/assertions against P; P-vs-Q drvPath differences are reported as
  `source_coupling` warnings and do not block.
- `config_propose` adds coverage on P, clean-tree committability (dirty P
  gives `evidence {recorded:false, committable:false,
  reason:"worktree_dirty_outside_touched"}` and no record), `undo: {commit}`
  exclusive with `changes`, and additive `evidence {recorded, committable,
  reason?}` / `undo_of?` report fields. Kept clean proposals write evidence
  under `<git-common-dir>/nod-config/evidence/` (0700 dir, 0600 atomic file,
  newest 64; digests/tree/paths/gate/reverts/actor/created, no values or
  secrets). Evidence is a cache and is deleted after a successful commit.
- `nod config commit [--proposal DIGEST] [--branch [NAME]] [--message TEXT]
  [--reprove]`: local Git only (no hooks/remote/push). Loads evidence
  (`config.evidence_missing` hint `--reprove` when absent), checks HEAD
  (`config.head_moved` exit 4), index tree == `proven_tree` and touched/no
  outside dirty (`config.commit_tree_mismatch`), creates the commit with
  `git commit-tree` (`-S` only when `commit.gpgSign` is true, identity from
  Git config else `config.git_identity_missing`), updates the ref
  compare-and-set (detached HEAD `config.head_detached`; `--branch` validates
  and defaults to `nod/<12 hex digest>`, create-only `config.branch_exists`),
  then restores touched paths to HEAD (crash after ref update is recognized
  on re-run and restore repeated). `--reprove` with no record runs
  `check --full` plus `write_gate` over the intent diff before committing.
  Trailers: `Nod-Proposal-Digest`, `Nod-Intent-Set-Digest`, `Nod-Operation`,
  `Nod-Actor`, and `Nod-Reverts` for undo; subject ≤72 chars, reason as body;
  message and branch are secret-scanned.
- `nod config undo [REV] --reason TEXT [--dry-run]` (catalog
  `config_propose` with `undo`): commit must have exactly one parent and touch
  only `nod/intents/*` (`config.undo_unsupported`; init/freeze commits use Git
  revert plus check); current touched states must equal commit post-state
  (`config.undo_conflict` naming ids); added → retract, deleted/modified →
  upsert validated parent document, through the normal proposal pipeline.
  Config undo is separate from system-generation rollback.
- `nod config freeze --reason TEXT [--dry-run]`: writes the frozen standalone
  module (`# nod frozen module v1` header, loader call interface preserved,
  one module per intent reverse sorted-id order, no `mkIf enable`, no
  `nod.intents` options — B12 ADR-095 deviation) to `nod/loader.nix` and
  deletes intent files only when every discovered system's drvPath and failed
  assertions at Q equal P; mismatch reverts with `freeze_drv_mismatch` (+
  `source_coupling_suspected` when systems without intents changed).
  Source-coupled repos cannot freeze via nod in 4a. After freeze the exact
  header makes the layout `Frozen`; every write (including init/freeze) fails
  `config.layout_frozen`. `config_export` is read-only, renders the same
  frozen bytes redacted from the snapshot intent set (`--system SYSTEM` or
  discovered systems), and `--out` refuses `nod/` and existing files without
  `--force`.
- Policy v1 applies per capability (`config_init`, `config_commit`,
  `config_freeze`, `config_export`; `config_propose` for undo) with empty host
  list; `require_approval` fails closed for non-commit config operations,
  while CFG-5a (above) makes `config_commit` approvals bound to the proposal
  digest satisfiable and adds Policy v2 subjects and v2 config-commit audit,
  and CFG-5b-1 adds apply-side Policy v2 for `deploy_apply`, one plan-hash
  deploy approval and governed apply audit (v2 is applied only when a
  version 2 document is loaded; v1 behavior is unchanged). Only
  `config_export` is MCP-exposed and read-only; MCP never
  exposes state-changing config writes. The commit is an ordinary commit for
  deploy/GitOps/ADR-091 (CI should run `nod config check --full --base
  <deployed-rev>`; no apply gate in 4a). Limits: freeze fails on
  source-coupled repos; verify warning is not attributed; no
  push/PR/forge/apply gate; crash mid-write leaves staged drafts; only the
  NixOS flake surface is supported; CFG-4b/c/d, CFG-5a and CFG-5b-1 are
  implemented above; CFG-5b-2/5c–5e remain deferred.

### Intent schema v2, loader v2 and CFG-4b (experimental, off by default)

CFG-4b is one loader bump holding four features; the normative contract is
[spec §20](../spec/nix-configuration-layer.spec.md#20-cfg-4b-implementation-contract--intent-schema-v2-and-loader-v2)
(no ADR-100). v1 intents and loader v1 stay byte-identical and readable.
`nod` writes `schema_version: 2` only when a document uses a v2 feature
(`exclude-module`, `module`, `freeze`, `scope.selector`, or
`kind:"package"`); otherwise v1 bytes are unchanged. Loader v2
(`nix/intent-loader/v2.nix`; template copy byte-identical) accepts schema 1
under exact v1 rules and schema 2, keeps the same `nod.intents.*` options
(`loaderVersion` `"2"`) and static dispatch by `scope.systems`, resolves
`package` attrs only from the system's own `pkgs` (`lib.isDerivation`
required, missing/non-derivation throws naming file and attr), and imports
exclusion modules only outside the base view (`specialArgs
nodIntentsBaseView = true`; base view also forces `nod.intents.enable =
false`). Loader file detection recognizes canonical v1 and v2 digests and
requires the evaluated version to match the detected file version.

- **Upgrade:** `nod config init --upgrade [--dry-run]` (`config_init
  {upgrade:true}`) writes only `nod/loader.nix` v2 bytes and gates on B14
  equivalence (every discovered system's toplevel drvPath and failed
  assertions equal P/Q); mismatch reverts with `upgrade_drv_mismatch` (+
  `source_coupling_suspected` when a system has no intents). Modified loader
  → `loader_unrecognized`; frozen → `layout_frozen`; already v2 →
  `no_change`; missing → `anchor_missing`. Fresh `init` writes v2; plain
  `init` on canonical v1 returns `no_change` with warning
  `loader_upgrade_available`. A v1 loader refuses any change that would write
  a v2 document before locking with `config.loader_upgrade_required` (exit 3;
  hint `nod config init --upgrade`). Undo of an upgrade commit is
  `undo_unsupported` like init.
- **Exclusion:** `nod config exclude-module <PATH> [--modules-path] ...`
  (`op:"exclude-module"`, `module:{kind,path}`) supports `repo_path` (path
  segments `[A-Za-z0-9._+-]+` joined by `/`, no `.`/`..`, no leading `/`, ≤255
  bytes, not starting `nod/` (`reserved_path`), tracked in P) and
  `modules_path` (string key relative to `modulesPath`). One exclusion per
  (surface,kind,path,system) (`duplicate_claim`). Pre-write P base view
  requires the module graph and the key (`config.module_graph_unavailable` or
  `config.module_not_imported`, exit 3). Level 2 requires Q
  `graph.disabled=true` and V `false` (`exclusion_ineffective`); I2 checks
  out-of-scope key status P→Q. Fallout reports removed module files (≤256 +
  truncated) and removed option paths present on V absent on Q (≤64 + count);
  non-empty fallout (any removed option or >1 removed module) blocks
  `fallout_unconfirmed` and reverts unless `--confirm-fallout`
  (`confirm_fallout`) is given. Nothing about confirmation is stored in the
  intent.
- **Snapshot override / freeze / remove:** a new `override` on a List/Attrs
  collection requires `freeze` (`config.freeze_ack_required`, exit 3, CLI
  `--freeze`); an existing v1 collection override is grandfathered.
  `freeze{base_digest,removed?}` holds the SHA-256 of canonical compact JSON
  of the base-view value at P; non-JSON gives `snapshot_unrepresentable`,
  differing in-scope digests give `snapshot_base_diverges` (split per
  system). The loader validates the field only; output remains `mkForce data`
  priority 50. `nod config remove <OPTION> <JSON>... --freeze` (`op:"remove"`,
  `elements` for lists, `keys` for attrsets) computes base minus removed
  (list drops every JSON-equal occurrence preserving order; attrset deletes
  keys), returns `snapshot_element_absent` (exit 2) for missing items, and
  stores an `override` with `freeze{base_digest,removed}`. Package lists are
  refused for override/remove (`value_kind_unsupported`, exit 3, deferred).
  `check --full` and proposals recompute snapshots and report
  `snapshot_stale` drift (`added[]`, `dropped_by_base[]`) without blocking
  writes; `check --full` exits 1 when drift is non-empty.
- **Selectors and refresh:** selector flags `--all`, `--tag T`, `--role R`
  (tag+role AND) are exclusive with `--on`. The selector is stored as written
  in `scope.selector` and resolved against fleet inventory from
  `operations::discover_hosts(ctx)` (flake `config.nod` labels + `.nod.toml`
  cascade) via `TargetSelection`; resolved sorted unique systems are stored
  in `scope.systems` and recorded in proposal digest/evidence. Empty result
  `config.selector_empty` (exit 2); discovered system missing from inventory
  `config.selector_inventory_unavailable` (exit 4, retryable); inventory-only
  hosts add coverage limitation `selector_inventory_only_hosts`. Selector ids
  hash `{op,path|module,selector}` without systems. While the resulting set
  has a selector intent, any intent writing `nod.tags`, `nod.roles` or
  `nod.node.roles` is refused `config.selector_circular` (exit 3); touching a
  selector re-resolves on Q and blocks `selector_resolution_unstable` on
  difference. `nod config refresh <ID>... --reason TEXT` (`propose
  {refresh:[ids]}`, exclusive with changes/undo) re-resolves selectors and
  recomputes remove snapshots without changing ids; `refresh_not_applicable`
  (exit 2) when an id has neither. `check --full` reports `selector_drift`
  findings and exits 1 when drift is non-empty; selector intents do not follow
  label changes until refresh.
- **Package values:** `--package ATTR` (repeatable for `add`; one for
  `set`/`override`) or JSON `value:{kind:"package",data:{attr:[…]}|[{attr:[…]}…]}`;
  each attr has 1–16 segments `^[A-Za-z_][A-Za-z0-9_'+-]*$`, none starting
  `__`. Resolved only from the system's own `pkgs` module argument
  (repo-pinned nixpkgs/overlays/config; no flake inputs/fetchers/IFD/code).
  Admission: missing attr `config.package_not_found` (exit 2); drvPath
  throws/non-derivation `package_unavailable` (exit 3); then `type.check` on
  resolved derivation(s). Level 2 compares drvPaths via
  `SurfaceQuery::PackageValue` without building (`.drv` only): scalar
  equality; lists every expected present plus V multiset contained in Q
  (`package_mismatch`, `package_not_derivation`). Preview/frozen render
  `pkgs."seg"."seg"`; frozen package modules request `pkgs`.
- **Frozen/export:** header stays `# nod frozen module v1` with the same call
  interface; exclusions render `disabledModules = [ (../. + "/<p>") ]`
  (`repo_path`) or `[ "<p>" ]` (`modules_path`); package values render
  `pkgs."seg"` under `({ lib, pkgs, ... }: …)`; selector intents render whose
  stored systems (snapshot semantics; preview adds a second selector comment
  line). Export and freeze share the renderer.
- **Errors/exit codes:** new exit 2: `snapshot_element_absent`,
  `selector_empty`, `refresh_not_applicable`, `package_not_found`; exit 3:
  `loader_upgrade_required`, `freeze_ack_required`, `snapshot_base_diverges`,
  `snapshot_unrepresentable`, `selector_circular`, `module_not_imported`,
  `module_graph_unavailable`, `package_unavailable`; exit 4 retryable:
  `selector_inventory_unavailable`. New proof reasons: `exclusion_ineffective`,
  `module_graph_unavailable`, `fallout_unconfirmed`,
  `selector_resolution_unstable`, `snapshot_stale`, `selector_drift`,
  `package_mismatch`, `package_not_derivation`, `upgrade_drv_mismatch`.
  Catalog ids/counts are unchanged; policy v1 is unchanged and has no
  exclude-module distinction (no audit record yet). Limits: upgrade refuses
  source-coupled repositories; exclusion requires `evalModules.graph`;
  lazy-trees path-key identity is untested; exclusion by module key, package
  refs into flake inputs/outputs, package-list override/remove, name-glob/
  group/include-exclude selectors, secret/block/template/default kinds,
  HM/darwin, push/PR/forge remain deferred; CFG-4c and CFG-4d are
  implemented off by default above.

## Output contract

Every `--json` command writes exactly one envelope to stdout:

```json
{
  "schema_version": 1,
  "ok": true,
  "operation": "fleet_status",
  "data": { "hosts": [] }
}
```

```json
{
  "schema_version": 1,
  "ok": false,
  "operation": "deploy_apply",
  "error": {
    "kind": "busy",
    "code": "host.busy",
    "message": "deployment lock is held on web-01",
    "retryable": true,
    "hint": null,
    "details": { "host": "web-01" },
    "setting": null,
    "raw_detail": null
  }
}
```

`ErrorBody` has `kind`, `code`, `message`, `retryable`, optional `hint`,
optional `details`, and M2.4 `setting` (normalized `nod.…` path extracted by
the pure evaluation-error classifier from `Failed assertions:` lines and
upstream option errors) and `raw_detail` (last 16 KiB of raw Nix output for
evaluation errors). Human CLI output prints the readable message, the setting
and a pointer to `--json` for raw detail. `code` defaults to the kind string; specific codes include
`daemon.unavailable`, `daemon.starting`, `daemon.busy`, `daemon.paused`,
`daemon.draining`, `daemon.version_mismatch`, `daemon.protocol_error`,
`daemon.cursor_expired`, `daemon.subscription_lagged`, `control.unauthorized`,
`auth.invalid_token`, `auth.owner_mismatch`, `auth.unavailable`,
`auth.unauthorized`, `audit.unavailable`, `audit.forward_invalid`,
`audit.forward_rejected`, `mcp.read_only`, `host.busy`, `scope.required`,
`scope.unknown_host`, `ownership.scope_mismatch`, `ownership.overlap`,
`policy.denied`, `policy.window_closed`, `policy.max_hosts`,
`policy.approval_required`, `policy.approval_invalid`, `policy.replay`,
`policy.platform_invalid`, `policy.platform_expired`, `policy.stale_version`,
`authority.stale_epoch`, `authority.stale_version`, `authority.lease_conflict`,
`authority.lease_not_found`, `plan.required`, `plan.mismatch`,
`plan.unsupported`, `capability.unavailable`, `capability.version_mismatch`,
`capability.precondition`, `capability.trust`, `transport.unavailable`,
`transport.protocol`, `gitops.cross_scope_dependency`, `gitops.plan_changed`,
`gitops.rollout_state_invalid`, `gitops.pull_state_invalid`,
`gitops.local_rollback_state_invalid`, `gitops.pull_closure_quarantined`,
`gitops.boot_assessment_state_invalid`, `gitops.pull_layout_incompatible`,
`gitops.pull_not_configured`, `gitops.pull_closure_unavailable`,
`gitops.pull_health_failed`, `gitops.pull_failed`,
`gitops.pull_coordinator_missing`, `gitops.permit_invalid`,
`gitops.permit_signature`, `gitops.permit_expired`, `gitops.permit_binding`,
`gitops.permit_signer`, `gitops.permit_signer_unavailable`,
`gitops.permit_target_mismatch`, `gitops.permit_duplicate`,
`gitops.permit_stale_epoch`, `gitops.permit_stale_sequence`,
`gitops.permit_action_not_allowed` and `gitops.permit_rejected`.
Customer-held deployment failures use stable `authorization.*` codes:
`authorization.missing`, `authorization.invalid`,
`authorization.unsupported_version`, `authorization.unsupported_algorithm`,
`authorization.signature_count`, `authorization.signature_invalid`,
`authorization.signer_unauthorized`, `authorization.binding_mismatch`,
`authorization.target_mismatch`, `authorization.closure_mismatch`,
`authorization.digest_mismatch`, `authorization.action_not_allowed`,
`authorization.expired`, `authorization.not_yet_valid`,
`authorization.validity_exceeded`, `authorization.release_downgrade`,
`authorization.release_conflict`, `authorization.rollback_refused`,
`authorization.remote_path_closed` and `authorization.state_invalid`
(`gitops.local_rollback_failed` remains for local rollback failure).
Distributed build failures use stable `build.*` codes
(`build.graph_invalid`, `build.adapter_unsupported`, `build.not_distributable`,
`build.verification_unsupported`, `build.feature_unsupported`,
`build.no_eligible_builder`, `build.plan_mismatch`, `build.input_unavailable`,
`build.input_untrusted`, `build.output_mismatch`, `build.output_conflict`,
`build.output_corrupt`, `build.verification_failed`, `build.execution_failed`,
`build.disk_full`, `build.lease_expired`, `build.lease_conflict`,
`build.stale_fencing`, `build.slot_exhausted`, `build.quota_exceeded`,
`build.cancelled`, `build.timeout`, `build.builder_untrusted`,
`build.builder_offline`, `build.state_inconsistent`, `build.resume_mismatch`,
`build.authority_lost`, `build.policy_denied`, `build.approval_required`).
Store-path distribution failures use stable `store.*` codes:
`store.invalid`, `store.path`, `store.limit`, `store.trust.node`,
`store.trust.signature`, `store.trust.nix`, `store.trust.nix.revoked`,
`store.denied`, `store.not_found`, `store.closure`, `store.closure.mismatch`,
`store.closure.stale`, `store.manifest.stale`, `store.manifest.mismatch`,
`store.hash_mismatch`, `store.chunk`, `store.path.conflict`,
`store.disk_space`, `store.staging.quota`, `store.cancelled`, `store.timeout`,
`store.busy`, `store.unavailable`, `store.unavailable.feature`,
`store.protocol`, `store.rate_limited`, `store.conflict`, `store.nix`,
`store.import`, `store.store_db`, `store.store_permissions`, `store.gc_root`
and `store.io` (`store.invalid`/`store.path` invalid input; `store.trust.*`/
`store.denied` auth; `store.unavailable.feature` and `store.staging.quota`
non-retryable unavailable; `store.unavailable`/`timeout`/`busy`/
`rate_limited` retryable; `store.conflict` conflict; `store.cancelled`
deployment; other `store.*` deployment).

`daemon.subscription_lagged` is the error form of a lagged follow-stream
close, not a unary operation error. Invalid input failures use kind
`invalid_input` and its default code `invalid_input` (exit 2).

Error kinds are `invalid_input`, `config`, `evaluation`, `deployment`,
`health_check`, `auth`, `secret`, `refused`, `provider`, `rate_limited`,
`unavailable`, `busy`, `not_found`, `protocol`, `capability`, `transport`,
`conflict`, `timeout` and `internal`.

Policy and plan refusals (`policy.*`, `plan.*`, `ownership.*`, `authority.*`)
and all `gitops.*` refusals have kind `refused` and exit code 3. `policy.window_closed` is retryable and
carries `details.next_open` as an RFC 3339 timestamp. `policy.approval_invalid`
carries `details.reason` (`not_found`, `used`, `expired`, `capability_mismatch`,
`plan_mismatch`, `not_approver`, `self_approval`, `unsupported_capability`,
`plan_required`, `plan_unsupported`, `invalid_ttl`, `pending_limit`,
`policy_required`, `invalid_input`, `unavailable`, `io`, or platform assertion
reasons such as `expired`, `not_yet_valid`, `unknown_anchor`,
`invalid_signature`, `requester_mismatch`, `wrong_tenant`,
`wrong_trust_domain`, `self_approval`). Human output for a closed window also
includes `next_open`. Approval publications may return
`policy.approval_required`, `plan.required`, `plan.unsupported` or
`plan.mismatch` as applicable.

### Exit codes

| Code | Meaning | Kinds |
|---|---|---|
| 0 | Success | — |
| 1 | Operation failure | `evaluation`, `deployment`, `health_check`, `auth`, `secret`, `provider`, `rate_limited`, `internal` |
| 2 | Invalid input or configuration | `invalid_input`, `config`, `not_found` |
| 3 | Refused before acting | `refused` |
| 4 | Unavailable, busy or incompatible | `unavailable`, `busy`, `protocol`, `capability`, `transport`, `conflict`, `timeout` |

Retryability is carried in `error.retryable` (`rate_limited`, `unavailable`,
`busy`, `health_check`, `conflict`, `timeout`, `policy.window_closed` and
transport failures; `auth` is not). Branch on `kind`, `code` and `retryable`,
not on message text.

### Streams and flags

- stdout carries only the result. Logs always go to stderr.
- `--json` prints one envelope on stdout for success and failure; the exit
  code is still set. Without `--json`, human output goes to stdout and errors
  to stderr.
- `--json-stream` prints NDJSON for the eighteen streaming operations
  (`fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`,
  `rollback_apply`, `sync_plan`, `sync_apply`, `sync_rollback`, `integration_plan`,
  `integration_apply`, `store_pull`, `store_serve`, `cache_push`, `cache_verify`,
  `cache_gc`, `cache_fetch`, `cache_prefetch`, `build_plan`) and for the
  CLI-only `nod daemon events --follow` mode; `daemon_events` itself has
  `streaming_events: false` and MCP never follows. Event lines are
  `{"type":"event","record":<EventRecord>}` and normally the final line is
  `{"type":"result", ...envelope fields...}`. With `nod daemon events
  --follow`, `--json` and `--tail`/`--limit` are rejected as `invalid_input`;
  a `shutdown` close exits 0 without a final result line, while a `lagged`
  close emits a final result error line (`daemon.subscription_lagged`, exit 4).
- `--log-format text|json` selects the stderr log format; `--color
  auto|always|never` selects the color policy; `-v`/`-q` control verbosity.
- Global `--policy PATH` (env `NOD_POLICY`) selects the local governance
  policy file; it overrides `.nod.toml` `[defaults].policy`. The mandatory
  system policy is `/etc/nod/policy.toml` when present. `NOD_STATE_DIR`
  overrides the default state root (`/var/lib/nod`).
- Broken pipes end the process cleanly.

All public timestamps are RFC 3339 UTC strings (JSON Schema `format:
date-time`). Audit entries (signed v5) carry `at`, `host`, `operation` (open
validated id such as `deploy`, `rollback`, `sync`, `provider`, `reconcile`,
`agent`, `approval`, `store`, `cli`, `command`, `policy`, `identity`,
`authority` or a plugin id), `outcome`, and optional `revision`, `duration_ms`,
`detail`, `actor` (`uid`, `user`, `groups`, optional `agent`), `actor_chain`,
`correlation_id`, `executor`, `capability`, `plan_hash`, `approval_id` and
`run_id`. Daemon-signed entries also carry `version` (5), `seq`, `prev_hash`,
`hash`, `signature` and `key_id`. Entries are Ed25519-signed and hash-chained
in `<state-dir>/private/audit.jsonl`; `nod audit --verify` requires the local
daemon.

## Scope rules

Most fleet operations take a target scope:

```json
{ "target": null, "tag": null, "role": null, "all": false }
```

`target` is a host name or glob; `tag` and `role` filter; selecting every host
requires `all: true`. Roles are open validated metadata labels (not a fixed
enum); `--role` matches any role in a host's role list, case-insensitively.
Capabilities, not roles, decide what a node may execute or authorize. Scope
kinds:

| Scope | Rule |
|---|---|
| `none` | No target selection; passing a scope is rejected |
| `optional` | Empty scope is allowed and means all (for `fleet_status`, `sync_status`) |
| `required` | An explicit selection is mandatory; the operation never guesses a fleet default |
| `single_host` | Exactly one host must be selected (`rollback_apply`) |

Validation is central and shared by CLI and MCP. Missing scope returns
`scope.required` (`invalid_input`, exit 2); an unknown host returns
`scope.unknown_host` (`not_found`, exit 2). Required-scope operations such as
`fleet_plan`, `fleet_diff`, `fleet_drift`, `deploy_apply`, `sync_plan` and
`sync_apply` never default to all hosts.

## Governance policy, actors and reload

Every catalog operation, CLI-only leaf and remote peer request is authorized
against the effective policy set after resolving hosts and before any build or
mutation.

**Policy documents.** A policy is strict TOML with version 1 or 2, a
`default` effect (`allow`, `deny` or `require_approval`), `approvers` patterns
and ordered `rules`. Rules are first-match in file order; no match uses the
document default. A rule matches actor/principal patterns, capability globs
and an optional scope (`hosts` globs, `tags`, `roles`); every resolved host
must match every specified scope dimension, and a restricted scope never
matches an empty host set. Rule fields are `id`, `actors`, `capabilities`,
optional `scope`, `effect`, `require_plan`, `max_hosts`, `windows`,
`canary_hold_secs`, `require_canary_healthy`, plus version 2 optional
`surfaces` and `option_paths` (see configuration-layer governance above:
present-but-empty lists rejected, ≤64 patterns/rule, 1..=32 segments and
≤256 bytes per option-path pattern, and a rule using them must match a
`CONFIG_SUBJECT_CAPABILITIES` capability). Version 1 rejects `surfaces`/
`option_paths`; older binaries reject version 2. Windows use `days`
(`Mon`..`Sun`), `start`/`end` (`HH:MM`, same-day, end after start) and an IANA
`timezone`. A closed window returns `policy.window_closed` with `next_open`;
exceeding `max_hosts` returns `policy.max_hosts`. Unknown fields and malformed
rules/windows fail at load time. Policy v2 config subjects evaluate
effect-dependent path/system matching (allow: every path within a pattern and
all systems in scope; deny/require_approval: any overlapping path or any
system in scope) with resolved intents and `scope.systems`, never typed
words; absent subjects never match restricted dimensions. `SignedPolicyLayer`
signing bytes and `policy_digest` stay unchanged for v1 documents (new fields
skip serialization when empty).

**Actor and principal patterns.** Supported patterns are `*`, `user:<name>`,
`uid:<n>`, `group:<name>`, `agent:<name>`, `agent:*`, `platform:<tenant>/<subject>`,
`platform:<tenant>/*`, `platform:*`, `node:<64-hex>`, `node:*` and
`role:<role>`. Local actors carry OS uid/user/groups and, when authenticated
with an agent token, `agent`. Agents on the same OS user are distinct
identities for self-approval/distinctness.

**Policy layers.** The effective `PolicySet` composes:

1. **System baseline** — `/etc/nod/policy.toml` when present (the NixOS module
   installs `daemon.policyFile` there; mode 0644).
2. **Local policy** — `--policy`/`NOD_POLICY` > `.nod.toml [defaults].policy`
   (relative to the config file). A local path identical to the system file
   (canonical or byte-identical copy) is deduplicated. `nod mcp --flake PATH`
   discovers `.nod.toml` from the resolved flake root.
3. **Signed platform layer** — `SignedPolicyLayer` verified against
   `node.policy.trust_anchors` (or trust anchors), tenant/trust-domain,
   expiry/clock skew and monotonically increasing version/fresh nonce; stored
   privately (`<state-dir>/private/platform-policy.json`, version 1, 0600).
   Stale/expired/invalid layers fail closed.

Evaluation is a strict conjunction: every matching document must allow; a hard
deny wins in document order (system first); if windows are the only refusal,
the latest `next_open` across closed windows is returned; constraints combine
as tightenings (`max_hosts` minimum, canary hold maximum, `require_plan` and
`require_canary_healthy` OR). With no policy loaded, local operations are
allowed with no plan/approval requirement, but node/platform/peer principals
are denied by default. Peer/platform access requires an explicit matching
policy grant in every matching document; policy defaults alone never grant it.

**Approvals.** Destructive operations accept plan binding and approvals:

- `deploy_apply`, `sync_apply`, `sync_rollback` and `integration_apply` take
  optional `plan_hash` and `approval_id`; `rollback_apply` and
  `integration_rollback` take only `approval_id`. `nod sync rollback --dry-run`
  returns the rollback plan hash for this binding. `config_commit` (CFG-5a)
  takes `approval_id` (`--approval ID`) and binds its approval `plan_hash`
  to the bare 64-hex `ProposalDigest` (required plan binding; no `sha256:`
  prefix).
- `fleet_plan` returns `plan_hash` and the full `gitops_plan`; `sync_plan`
  returns `plan_hash` and `gitops_plan` on the report; `integration_plan` returns
  `plan_hash`. The GitOps `plan_hash` is a deterministic `sha256:<hex>` over
  canonical JSON of source/revision, scope, targets/closures, ordered build
  candidates/groups, distribution order/trust, waves and authority — volatile
  timestamps and durations are excluded, unordered hosts are sorted while
  candidate/wave order is preserved. Plan verification runs before approval
  consumption and before any build, transfer or mutation.
- Missing required plan is `plan.required`; a mismatched plan is
  `plan.mismatch`; a rollback under `require_plan` is `plan.unsupported`.
- A policy `require_approval` without an approval id is
  `policy.approval_required`.

Approvals are daemon-mediated and CLI-only operator actions:

```text
nod approve --capability <id> --plan-hash <hash> [--ttl 15m] [--request ID] [--socket PATH] [--state-dir PATH]
nod approve --capability config_commit --proposal-digest <64-hex> [...]
nod approvals [--socket PATH] [--state-dir PATH]
```

`--ttl` accepts `<n>s|m|h|d`, default 900 s, valid 1..=604800 s. `approve`
requires a loaded policy whose `approvers` match the current actor; plan
binding comes from the catalog descriptor (`deploy_apply`, `sync_apply`,
`sync_rollback`, `integration_apply` and `config_commit` require a plan
hash; `rollback_apply`, `integration_rollback` forbid one; open/plugin ids
accept optional plan hash). `--proposal-digest <hex>` is a `conflicts_with =
"plan_hash"` alias that writes the same field for `config_commit`; the value
must be the bare 64-hex proposal digest. An approver actor carrying an `agent`
identity is refused for every capability with reason `agent_not_allowed`
(direct create, pending-request approval or stored old approval; signed
ApprovalAssertions with a LocalAgent approver are refused
`policy.approval_invalid` reason `agent_not_allowed`; agents may request
approvals and consume approvals issued to them). One deploy approval stays
bound to `GitOpsPlan.plan_hash` (which covers `config_gate`); a governed
`deploy_apply` under Policy v2 writes one signed v5 `config` audit entry
with capability `deploy_apply`. `--request ID` approves
a pending request created through the `approval_request` catalog operation
(MCP tool; no dedicated CLI leaf), checking approver policy, pending/unexpired
state, scope match and distinct identity. An approval is single-use, bound to its capability and
plan hash, expires, and rejects self-approval. Pending requests are bounded
(20 per actor, 200 per store). The daemon stores approvals, requests and
consumed platform-signed approval assertions in
`<state-dir>/private/approvals.json` (format version 3, mode 0600, atomic
replace). Without a mandatory system policy the embedded CLI may fall back to
the same private layout with `--state-dir`; with a system policy an unavailable
daemon fails closed (`daemon.unavailable`). Legacy shared-file approval files
(`approvals.json` at the state root) are rejected. Platform-signed approval
assertions are verified against trust anchors, scope/plan, expiry, allowed
approver policy and distinct requester and consumed once in the same private
store. `config_commit` under a version 2 policy records one signed audit
entry (`operation: config`, `outcome: committed|failed`, capability
`config_commit`, optional `approval_id`, revision commit id, bounded redacted
canonical JSON detail) and reports `config.audit_unavailable` as a receipt
warning if the audit write fails (no rollback); v1/no-policy commits record
no config audit entry. Governed `deploy_apply` under v2 records one signed
v5 `config` audit entry (`capability: deploy_apply`, `outcome: applied` or
`failed`, gate revision, approval id and deploy `run_id`) through the same
audit store after `preflight_audit`.

**Policy reload.** Policy reload is atomic and fail-closed. `nod mcp` reloads
the effective policy per tool call (an invalid policy fails the call before
the operation). The daemon reloads on control `reload` or SIGHUP: the complete
set (system + local + platform layer) is re-read and verified and swapped into
the live policy slot only on success; a failure emits `daemon_reload_failed`
and keeps the last known-good policy. The daemon evaluates policy for
unattended sweeps/integration runs with its service actor and an empty host list
(host-scoped rules do not match); a deny, closed window, approval or plan
requirement is a deferral (`cycle_deferred { reason, until }`) rescheduled to
`next_open` or the normal interval.

**Agent credentials.** CLI-only `nod agent` commands administer per-agent
tokens over the local daemon socket:

```text
nod agent add <name> [--owner USER] [--socket PATH]
nod agent list [--socket PATH]
nod agent revoke <name|id> [--socket PATH]
nod agent rotate <name> [--socket PATH]
```

Names match `[a-z0-9][a-z0-9._-]{0,63}`; tokens have the form
`nod_<uuid>_<base64url>` and only a `sha256:` hash is persisted at
`<state-dir>/private/agents.json` (version 1, mode 0600); plaintext is shown
once. Rotation invalidates the old token immediately, revocation invalidates
until re-add. Present the token in `NOD_AGENT_TOKEN` for CLI/MCP commands; the
client resolves it through the daemon `auth.resolve` method and policy sees an
actor with `agent == <name>`. Owner binding rejects another OS user
(`auth.owner_mismatch`); invalid/revoked tokens fail `auth.invalid_token`; an
unavailable daemon fails `auth.unavailable` closed. Agent control methods
(`agent.add/list/revoke/rotate`) map to the `agents_manage` policy capability
for non-root/non-daemon peers; mutating ones (`add`/`revoke`/`rotate`) are
audited as `agent`.

**Signed audit and forwarding.** The daemon audit log is an Ed25519-signed
SHA-256 hash chain in `<state-dir>/private/audit.jsonl` with a 0600 signing key
`<state-dir>/private/audit.key`, a signed head anchor
`<state-dir>/private/audit.head`, and a published public key
`<state-dir>/audit.pub` (0644). `nod audit --verify` verifies sequence,
`prev_hash` chain, hashes, Ed25519 signatures and the head anchor (detects
tampering/truncation). CLI-only mutating commands are audited as `cli`.
Node config `[audit.forward]` enables signed audit forwarding to a configured
`[peers.<name>]` target over Iroh: `peer` (unset disables forwarding; requires
`transport.iroh.enabled`, a node keypair and a peer endpoint ticket),
`interval_secs` (default 5), `max_records` (default 64, range 1..=1024),
`retry_backoff_secs` (default 5) and `max_backoff_secs` (default 300, at least
the initial backoff). Forwarding retries the same unacknowledged batch with
bounded backoff, buffers signed records while the peer is offline (bounded
outbox), verifies contiguous sequences/signatures on receipt and attempts one
final flush on daemon shutdown. The NixOS module exposes the same settings
under `options.nod.node.audit.forward`.

**State layout.** See the state table above. Legacy root-level `state.json`,
`sync.lock`, `events.jsonl`, `approvals.json`, `approvals.lock`, `providers/`
or `shared/approvals.json`/`shared/approvals.lock` are rejected at layout
preparation. Legacy `shared/providers/` integration state is read and migrated on next save. `state.json` is internal reconciler memory, not the public
observation contract; deleting it costs one drift check, while deleting
`shared/integrations/<name>.revisions.json` removes verified rollback history
and falls back to a recorded inverse plan only for pre-B2 state. `nod sync
rollback` converges hosts and rollout-coupled integrations to the previous
verified revision, pops newer `verified_history` entries on verified success,
and does not move the local checkout (the next normal cycle still follows the
remote head).

## Safe workflow

1. **Observe**: `fleet_status`, `sync_status`, `integration_status`,
   `daemon_status`, `daemon_metrics`, `daemon_ownership`, `audit_list`,
   `coordinator_status`, `build_status`, `build_builders`, `build_queue`,
   `build_leases`, `release_authorization_status`.
2. **Plan, diff or drift** (read-only, no activation):
   `fleet_plan`, `fleet_diff`, `fleet_drift`, `pull_status` (`nod sync
   pull-status`), `release_authorization_verify`, `sync_plan` (`nod sync --once --dry-run` / `--plan`),
   `integration_plan` (`nod integration plan <name>`), `integration_check`
   (`nod integration check [name]`, offline handshake/desired/env check),
   `build_plan` (`nod build --plan`).
3. **Apply** only after the preview matches intent:
   `deploy_apply` (`nod switch|test|boot`), `rollback_apply` (`nod rollback`),
   `sync_apply` (`nod sync --once`), `sync_rollback`
   (`nod sync rollback [TARGET...]`, preview with `--dry-run`), `integration_apply`
   (`nod integration apply <name>`), `integration_rollback`
   (`nod integration rollback <name>`), `approval_request` (request an
   approval), `build_cancel` (`nod build
   --cancel --campaign ID`, destructive, approval-bound when policy requires).

Effects are explicit: `read_only`, `state_changing` or `destructive`;
idempotency is `pure`, `idempotent` or `non_idempotent`. `rollback_apply`
streams `deployment_started` with action `rollback`, which is internal and
event-only; CLI `--action` accepts only `switch`, `test` or `boot`. Plan and
apply are separate operations; do not treat a plan as a deployment. A
concurrent deployment on the same host fails fast with `host.busy` (retryable,
exit 4) because activations are serialized by the target-side lock
`/run/nod/deploy.lock`. Health verification during a deployment reports
`Unverified` rather than a false verdict.

Activation/rollback are restart-safe on root/systemd hosts (ADR-085): the
switch runs in a detached transient unit that owns `/run/nod/deploy.lock` and
writes its exit status to a durable `/run/nod/activation.json` record. The
NixOS unit sets `RuntimeDirectoryPreserve = "yes"` (ADR-087) so `/run/nod`
(record, started/done/log files and lock file) survives daemon stop/restart;
the `flock` itself is released when its holder exits. A daemon
stopped/restarted by its own upgrade is not treated as a failed activation; a
restarted daemon waits for or reconciles the record (matching running/succeeded
records are idempotent, genuine non-zero exits fail typed and roll back to the
previous numeric generation with consistent profile/`/run/current-system`
links). Resumed/idempotent activation releases the deployment lock, runs fresh
health probes with `baseline = None` (disabled probes -> `Unverified`, reboot
marker -> `PendingReboot`, otherwise the real verdict; existing problems are
`Degraded` because no baseline survived), while normal activation keeps
baseline comparison. SIGTERM/SIGINT requests a bounded service shutdown
(ADR-087): the daemon waits at most the 5-second grace for the active
activity, then aborts it, emits/flushes `daemon_stopped`, closes workers/
transports/store-path, releases locks and exits 0 without marking a failed
rollout or rolling back; the detached activation unit continues independently.
`nod daemon drain` still waits indefinitely for the active activity.
`exec.status` kind `activation` exposes the local record and link consistency;
remote `exec.activate` transport loss/timeout is reconciled through it instead
of being marked failed while activation succeeded. Orphaned `InProgress`
capability journal entries are dropped when a new daemon starts under the
runtime lock so permit replay can re-run idempotently. Failed `store.pull`
journal records (inner pull service and outer capability journal) are reopened
for retry under the same idempotency key (ADR-086): only `Failed ->
InProgress` is reopened with result/error cleared and retention refreshed;
completed/cancelled replay, live busy and stale resume are preserved, failed
records for other capabilities still replay
`capability.idempotency_replay_failed`, and re-execution still runs
policy/authorization and trust verification. Remote `store.pull` forwards
bounded progress through the capability progress callback (`OperationProgress`
frames) and Iroh derives a default keepalive when unset so long pulls do not
idle-close the coordinator stream (ADR-087).

Build placement is shared by `nod build`, `switch`/`test`/`boot`, TUI
switch, `sync` and the daemon: `--builder` (where offered) > `.nod.toml`
`build_host` > flake `config.nod.build.buildHost` > `[gitops.build].pool`
selectors (exact host, `tag:<tag>`, `role:<role>`, `local`, `target`;
eligible pool builders advertise `exec.build` and `store.serve` with
`[store.serve].enabled = true`, node identity and enabled Iroh transport;
artifacts/cache are not required) > the target's own `exec.build` when
advertised (`allow_self_build`, default true) > local fallback
(`allow_local_fallback`, default true). Pool assignment is deterministic
balanced round-robin over sorted targets; each group carries ordered
fallback candidates and a failed builder retries only failed targets on the
next candidate. `max_parallel` (default 4) bounds concurrent builder groups.
A bad per-host builder fails only that target; a bad explicit `--builder`
fails `nod build`. With `[gitops.build].distributed = "auto"|"required"`, the
GitOps plan/hash and apply path additionally embed and execute per-target
distributed build plans/campaigns as described in the Distributed build
section below; `off` keeps the G2 single-builder closure path unchanged.

Inspection, `sync status --drift`, `sync --plan`/`--dry-run` and `nod plan`
resolve declared closures without building or activating. Preview returns a
deterministic `GitOpsPlan` with source snapshot (remote/branch/revision and
pinned source path/digest), normalized scope, per-target declared/current
closures, build groups and candidates, distribution sources/trust
requirements, rollout waves, authority and canonical `sha256:` `plan_hash`;
human output prints build groups/candidates, distribution and waves, and
`--json` emits the full plan. Approval `plan_hash` binds to this plan and is
verified before any build or activation. A rollout pins one source snapshot;
remote builders receive the pinned source closure through core store serving
and `store.pull` (builder trusts the executor via
`[store.trust].trusted_nodes`, executor grants
`[peers.<builder>].store_serve = true`), and results return a signed
`StoreClosureRef` verified against builder identity, declared output path,
closure signer and closure digest. Distribution happens before activation: a
target trusting the builder node id pulls the builder store closure directly
via `store.pull` (closure digest pinned); otherwise an executor trusting the
builder pulls it and serves it to a target trusting the executor; optional
trusted earlier-wave store sources may be tried as deterministic fallback; with
no trust path the target fails typed without activation. Store policy on the
executor/target must grant the catalog capabilities
`store_pull`/`store_serve` (alongside node capabilities
`store.pull`/`store.serve`), `[store.trust].trusted_nodes` must include the
serving node ids, and each server grants `[peers.<receiver>].store_serve =
true`; cache/artifacts stay disabled for closure transfer.
Deployment realizes only the drifted set (one batch per builder group) before
the first activation. Resolution/build/placement/distribution failures end
`Failed` without rollback; `--fail-fast` aborts before the first activation
on any pre-deployment failure.

Each GitOps rollout persists `<state-dir>/shared/gitops-rollout.json`
(schema version 3, revision, plan hash, scope, authority epoch, phase/wave,
build groups/results, per-host state/closures including
`current_closure_digest`/`current_store_sources` provenance exposed in sync
status, rollout-coupled integration node states and last error).`sync status`
shows integration nodes and the bounded `verified_history`; `nod sync rollback`
converges to the previous verified revision with plan/approval/audit, while a
failed abort rollout auto-rolls back applied integration nodes to their
previous verified declarations in reverse topological order when
`auto_rollback` is enabled. An interrupted rollout resumes after a daemon restart only when the
recomputed plan matches the saved plan snapshot semantically: completed hosts
are skipped, successful build results are reused and the authority epoch and
per-target permit sequence watermarks carry forward. On resume, every saved
host freshly observed with its current closure equal to the target is settled
(`deployed`, or preserved `unchanged`) with target closures, cleared
details and fresh health—including when no changed hosts remain—and resume
forces fresh fleet verification so `last_verified_rev` is set immediately once
all always-on and present intermittent hosts are healthy, with absent
intermittent hosts excused (ADR-087/090). Verification and rollback
verification follow the availability rule: an `always-on` host offline
(regardless of `gone_after_secs`), missing memory, misconfigured or
stale/unhealthy blocks; an `intermittent` host offline/missing is pending and
non-blocking, but misconfigured or a reachable host with a missing/stale/
unhealthy verdict blocks. A cycle is `applied` when the fleet is settled
(answered hosts succeeded, absent intermittent hosts pending, no always-on
unreachability or observed defect). `gone_after_secs` is only a `nod sync
status` label and probe-memory threshold, never a waiver. When the revision is
unchanged, `last_verified_rev == head` and a completed rollout exists for
`head`, a late returning intermittent host is caught up to head's declarations
without new before/after-host integration phases, a new rollout state, plan
hash or authority epoch: the completed record stays completed and only the
returning host's entry (and pull sequence watermark when the host already has
a matching saved entry) is updated; a no-entry/mismatched catch-up pull target
persists no watermark, so one later normal rollout can hit
`gitops.permit_stale_sequence` and its failed rollout state carries the
watermark into the following retry. A failed catch-up re-establishes the
durable in-progress retry marker after backoff so the next cycle retries; an
unsettled catch-up preserves that marker and makes no applied/verified claim.
Verified history is never rewound on late success or failure and always-on
hosts are not rolled back. `nod sync status` shows per-host availability and
pending/absent vs blocking/failed state (`SyncHostStatus`/`HostStateEntry`
carry defaulted `availability`/`pending` fields). `SyncHostStatus.detail`
carries the reachability reason when a host did not answer or could not be
inspected (`Unreachable`/`Misconfigured` detail, or `deferred: ...` for a
deferred probe), distinct from `error` for a declared-closure failure; the
human `--drift` output renders it under the host and JSON keeps the field
defaulted for older payloads. A changed source/plan
emits `RolloutReset` with `gitops.plan_changed`, marks the saved rollout
`aborted` and refuses to mix revisions; corrupt/inconsistent state emits
`gitops.rollout_state_invalid`, resets the store and continues. A successful
no-change reconciliation where every host is settled supersedes a stale
terminal `failed`/`aborted` rollout with a fresh completed state for the
current plan (next authority epoch, preserved permit sequence watermarks);
incomplete rollouts keep semantic resume, active/unsettled cycles never
overwrite state, and previews write nothing. `dependsOn`
targets outside the selected scope fail plan creation with
`gitops.cross_scope_dependency`. Multiple GitOps workers are allowed when
their scopes are disjoint; a scope of `[self]` is the pull-based
self-reconciler.

Pull-executed targets (`[gitops.pull] enabled = true`, `[authority]`
configured, `desired.gitops`, Iroh/identity, `store.pull`, `exec.activate`
when any non-rollback action is allowed, `exec.rollback` when rollback is
allowed, `exec.health`, `exec.status`; artifacts are not required) receive
signed `GitOpsPermit` messages over the optional `gitops-permit-v2` protocol
feature rather than pushed activation requests. A permit binds permit id, plan
hash, revision, target host, action, expected closure store path,
`expected_closure_digest` (required for activation, optional for rollback),
ordered `store_sources` (max 8; `StoreClosureSource {node_id, source_ticket}`,
required for activation), authority epoch (> 0), per-target sequence (> 0),
tenant/trust-domain, validity window (coordinator default TTL 300 s), nonce,
signer and signature; `GitOpsPermitAck` confirms queueing or rejection, not
execution. Sessions that did not negotiate `gitops-permit-v2` reject permits
with `capability.version_mismatch`. The target verifies signature,
tenant/trust-domain, authority signer, authenticated peer, target binding,
action subset, duplicate id, epoch/sequence monotonicity, expiry and nonce
replay, persists the private queue at
`<state-dir>/private/pull-permits.json` (schema version 2, 0600; bounded
executed ids 512/results 256) and runs accepted permits in sequence through the
local capability handler with actor `node:<signer>`, plan hash and authority
epoch. The worker checks source trust (`[store.trust].trusted_nodes`), pulls
and verifies the expected closure through `store.pull` (policy denial fails
immediately; other source failures fall through ordered sources; failed
`store.pull` journal records are reopened for retry under the same
deterministic key per ADR-086), activates
under `/run/nod/deploy.lock`
(skipping activation when the current closure already matches for
switch/boot), verifies health and records results/events/audit; a daemon
restart during permit execution clears orphaned `InProgress` capability
journal entries and replays the pending permit safely against the durable
activation/rollback record under the deploy lock (no duplicate activation or
mixed generation); rollback
permits execute local rollback and are populated from stored host provenance
(`current_closure_digest`/`current_store_sources`). When a rollback permit
carries closure, digest and store sources the worker delta-pulls/verifies the
previous closure before `exec.rollback`
(`gitops.pull_closure_unavailable` on failure without touching the current
generation); old rollout state without provenance leaves them empty and skips
this optional preflight until the next successful deployment. Recorded
terminal stages are `authorization`, `policy`, `pull`,
`activation`, `health`, `rollback` and `completed` (successful
activation/verification completes as `completed`, successful rollback records
`rollback`).
The coordinator sends a permit and polls target `exec.status`
(`gitops_pull` and, for `switch`, `current_closure`) plus `exec.health`
(default 500 ms interval, 120 s timeout) until healthy or timeout/failure;
pre-activation failures never roll back, activation/health failures send a
rollback permit when auto-rollback is enabled, and an offline target fails
without silent success and retries on a later cycle with the next
epoch/sequence. Target policy must grant the permit signer actor
`node:<control-node-id>` the capabilities the worker/polling uses (for
example `store.pull`/`store_pull`, `exec.activate`/`deploy_apply`,
`exec.rollback`/`rollback_apply`, `exec.health`, `exec.status`,
`exec.probe`, `fleet_status`; capability aliases are matched by policy
evaluation). `nod sync pull-status` / catalog `pull_status` reads the local
target queue/latest result, including M2.4 `local_rollback`, quarantine and
readable `findings` and additive M2.4/ADR-099 `boot_assessment`
(`state`, `boot_change_pending`, `last_outcome`); an explicit rollback permit for an already-running
closure completes as a no-op. Minimal target allow rule (default deny):

```toml
version = 1
default = "deny"

[[rules]]
id = "gitops-controller"
actors = ["node:<control-node-id>"]
capabilities = [
  "store.pull", "store_pull",
  "exec.activate", "deploy_apply",
  "exec.rollback", "rollback_apply",
  "exec.health", "exec.status", "exec.probe", "fleet_status",
]
effect = "allow"
```

### Customer-held deployment authority (`authority.kind = "customer_held"`, ADR-091, unreleased)

Customer-held mode adds a customer-signed `ReleaseAuthorization` document to
each coordinator-scheduled `GitOpsPermit`. The target still verifies the
permit (ADR-079), then requires authorization presence, exactly one Ed25519
signature from the configured `authorization.authorization_keys` (2..=16
distinct public keys), tenant/trust-domain binding, validity within
`max_validity_days` (default 30), a unique target entry matching local host,
closure, BLAKE3 closure digest and action (`switch`/`test`/`boot` only), and
release ordering against `<state>/private/release-authorizations.json` schema
v1 (`highest_release`, `highest_release_binding`, `last_authorization`,
bounded `queued`). Lower releases fail `authorization.release_downgrade`;
equal release with a different binding fails
`authorization.release_conflict`; equal binding is accepted for retry/catch-up.
Accepted authorization state is persisted before the stripped permit queue in
`pull-permits.json` schema v2; the worker re-attaches the queued authorization,
rechecks expiry, key removal, downgrade and rollback before activation, and
prunes stale queue entries. No rollback permit is accepted or sent; a failing
`Degraded` activation rolls back locally under `gitops.pull.local_rollback`
(default true) without coordinator contact, recording the normal failed
result/local-rollback outcome and status/audit.

The optional `release-authorization-v1` feature gates permits carrying the
field (old non-customer-held permits omit it and keep their v2 bytes); missing
feature/authorization fails closed (`capability.version_mismatch` or
`authorization.missing`) before queueing. `authority.coordinator_node_id` is
accepted as a delivery/scheduling peer without becoming a trust anchor, is
never an authorization key/trust anchor/peer/identity, and is refused for
enrollment, policy/trust/revocation, rotation, build, store-serving, config
and other closed paths. The closed remote-path gate runs before policy on
every inbound message: only permit `switch`/`test`/`boot`, the five read-only
capabilities (`exec.status`, `exec.health`, `exec.probe`, `exec.generations`,
`exec.events`, still requiring explicit policy grant), authorization-key-signed
policy/trust/revocation documents and recorded desired-state/leases are
allowed; all other capabilities, build leases/messages, store serving,
configuration/enrollment/rotation/heartbeat/audit/subscription/unknown
messages fail with `authorization.remote_path_closed` or protocol error and
stream closure. Desired state/leases never trigger activation. Existing modes
and state are unchanged; switching off/on keeps the persisted release floor.

Strict node config/module validation rejects overlaps, pull-disabled,
coordinator-scope, rollback-action, integrations, builder/store-serve,
policy-anchor and invalid validity combinations (`nod.node.authority` adds
`kind = "customer_held"`, `authorizationKeys`, `maxValidityDays`;
`nod.node.gitops.releaseAuthorizationsDir` is coordinator-only). Local signing
is CLI-only and never MCP: `nod authority keygen --key-out PATH
--public-key-out PATH [--label TEXT]`, `nod authority sign --statement PATH
--key PATH --builder-key HEX... --release N [--valid-days 30]
[--expected-offline-days N] [--authorization-id ID] [--out PATH] [--yes]
[--json]` (verifies the pinned trusted-builder signed statement, shows only
its summary/targets/digests/checks/undo, requires confirmation) and
`nod authority statement-sign --draft PATH --key PATH --out PATH` (test/
operator helper). Private key files are 0600 JSON (`nod-authorization-key/v1`,
refuse overwrite and group/other-readable load), never appear in output,
audit, state or MCP. Read-only catalog operations `release_authorization_status`
(`nod authority status`) and `release_authorization_verify` (`nod authority
verify --document PATH`) validate local key set/binding/order without
mutation; public keys only. Stable errors use the `authorization.*` namespace
(`missing`, `invalid`, `unsupported_version`, `unsupported_algorithm`,
`signature_count`, `signature_invalid`, `signer_unauthorized`,
`binding_mismatch`, `target_mismatch`, `closure_mismatch`,
`digest_mismatch`, `action_not_allowed`, `expired`, `not_yet_valid`,
`validity_exceeded`, `release_downgrade`, `release_conflict`,
`rollback_refused`, `remote_path_closed`, `state_invalid`) mapped to error
kind `refused`/exit 3. Metrics `nod_release_authorizations_total{result}` and
`nod_release_authorization_highest_release`; events
`release_authorization_accepted`/`release_authorization_rejected`; audit
operation `authorization`. The normative contract is
`docs/spec/customer-held-deployment-authority.spec.md`.

Remote execution is capability-routed, not SSH: local node capabilities
(`exec.eval`, `exec.build`, `exec.activate`, `exec.rollback`, `exec.health`,
`exec.probe`, `exec.status`, `exec.generations`, `exec.store`, `exec.events`,
`git.sync`, `source.import`, `provider.run`, `store.pull`, `store.serve`,
`cache.serve`, `cache.status`, `cache.push`, `cache.verify`, `cache.gc`,
`cache.pin`, `cache.unpin`, `cache.fetch`, `cache.peers`, `cache.peer`, `cache.prefetch`, `cache.keys`, `cache.scrub`, `cache.repair`, optional
`exec.command`) execute on the node over the signed
node protocol; missing capabilities/versions/transports fail with typed
capability/transport errors and never fall back to a weaker executor. Core
store operations (`store.pull`/`store.serve`) require nix, network and Iroh
readiness and never depend on `[artifacts]`/`[cache]`.

Canary rollouts (`--strategy canary`) support `--canary-hold-secs SECS` and
`--require-canary-healthy` on `switch`, `test`, `boot`, `sync` and `daemon`
(module options `canaryHoldSecs`, `requireCanaryHealthy`). Policy canary
constraints combine as a minimum hold (`max`) and an additive health
requirement (`||`). After a successful first canary wave, the gate sleeps the
hold when non-zero, re-observes health, emits one `gate_evaluated { gate:
"canary", passed, detail }` and, when the health requirement is on, accepts
only `Healthy`. A failed gate aborts promotion, sets `aborted: true` and
`abort_reason: "canary gate failed: ..."`, and leaves the canary deployed (no
automatic rollback). `deploy_apply` returns a deployment error with the output
in details; sync marks the cycle failed and reports remaining changed hosts as
`Skipped` with detail `not promoted: ...`. `abort_reason` is `null` in JSON
when absent.

`sync_status` accepts `{ "offline": true }` to skip the remote head check;
`remote_revision` and `behind` are then `null`.

`nod exec [TARGET/GLOB] [--tag] [--role] [--all] [--concurrency] [--fail-fast]
[--approval-id] -- <argv...>` invokes the optional `exec.command` capability:
argv-only (no shell/PTY), disabled unless `[exec.command] enabled = true`,
policy/approval gated and audited; it is CLI-only and never an MCP tool.

## Store-path distribution

Core store-path distribution (`store-path-v1`, ADR-084) moves Nix store
closures path-by-path over the existing Iroh endpoint with signed closure
pages, signed per-path `StorePathManifest`s and verified FastCDC/BLAKE3 NAR
chunks. It is the only closure transfer mechanism for deployments, GitOps,
pull permits and distributed build; `[cache]` and `[artifacts]` are not
required (and are off by default). Generic artifacts are only for opaque
content (distributed build graph documents, non-Nix adapter payloads).

Configuration is strict under `[store]` (or `nod.node.store.*` in the NixOS
module): `nix_store_root`, optional absolute `state_dir` (default
`<state.root>/shared/store`), `[store.serve]` (`enabled`, static
`serve_paths`, `max_concurrent_exports`, request rate/bandwidth caps,
`manifest_cache_entries`, optional absolute `temp_dir`), `[store.trust]`
(`trusted_nodes` default empty denies all pulls, `trusted_nix_keys`,
`revoked_nix_keys`, `require_manifest_signature`, `require_nix_signatures`,
`content_addressed_exempt`), `[store.limits]` (`max_chunks` default
2,532,409 with effective bound min(max_chunks, max_manifest_bytes / 106),
`max_closure_spool_bytes` 256 MiB, `max_plan_metadata_bytes` 512 MiB and
per-path/chunk/page bounds; `max_nar_bytes` is a per-path guardrail, never a
closure total cap), `[store.transfer]`, `[store.staging]` and
`[store.cleanup]`. Enabling `store.pull`, builder roles
(`node.build`/`build.execute`), `build.execute` nodes and GitOps pull
targets requires node identity and enabled Iroh transport (module-asserted).
Serving authorization is default-deny: the source config must grant the
target `[peers.<name>].store_serve = true`; per-peer concurrency/bandwidth
caps apply to core and cache serving. Old `[artifacts]` Nix fields
(`nix_store_root`, `max_closure_paths`, `require_nix_signatures`,
`trusted_nix_public_keys`, `serve_store_paths`) and old `[store.serve]`
`namespaces`/`allow_store_paths` fields are rejected; cache Tier 0 uses peer
`namespaces` grants and `[cache.peer].allow_store_paths`. Cleanup TTLs are
distinct: `staging.ttl_secs` expires operations/chunks, `cleanup.temp_ttl_secs`
expires staging/daemon temp, `cleanup.stale_lease_ttl_secs` expires GC-root
leases and `cleanup.published_root_ttl_secs` drives explicit `store serve` and
internal build/cache publications (static `serve_paths` never expire; accepted
build outputs stay until TTL while rejected/unservable outputs release).

```toml
# serving node (also enable the store.serve capability)
[store.serve]
enabled = true
serve_paths = []               # static roots published at startup
[peers.target]
node_id = "<target-node-id>"
store_serve = true             # grant this target permission to pull

# target/pulling node
[store.trust]
trusted_nodes = ["<source-node-id>"]
```

Catalog operations are `store_pull` and `store_serve` (policy/approval/audited
as operation `store`, streaming, idempotent, open-world):

```text
nod store pull --root /nix/store/...-closure \
  --source <source-node-id>=<ticket> [--source <fallback-node-id>=<ticket>] \
  [--closure-digest <64-hex-blake3>] [--idempotency-key KEY] \
  [--approval-id ID] [--node-config PATH] [--flake PATH]

nod store serve --root /nix/store/...-closure [--root ...] \
  [--approval-id ID] [--node-config PATH] [--flake PATH]
```

`--source` is repeatable, ordered `<node-id>=<ticket>` (max 8; duplicate nodes
removed keeping first); sources must be listed in `[store.trust].trusted_nodes`,
pass local identity lifecycle checks (revoked/non-active enrollment/expired
rotation key rejects source) and match the ticket/handshake NodeId. Tickets
are public addressing metadata (node id plus addresses/relay URL), not private
keys; reports/events/audit/metrics/logs omit them, and explicit serve/closure
outputs or `--source` carry them only as addressing inputs.
`--idempotency-key` is a bounded 1..=256-character control/whitespace-free
token rejecting `/`, `\` and `|`; journal ids use
`store_pull:<blake3(key\0digest)>`. A completed key+digest replays the
recorded report with `idempotent_replay=true`; a cancelled record replays
`store.cancelled`; a live duplicate returns `store.busy`; a stale in-progress
record resumes; a failed record is reopened and retried under the same key
(ADR-086), with only failed `store.pull` records retryable at the outer
capability journal (other failed capabilities replay
`capability.idempotency_replay_failed`; executor-local pull requests derive
deterministic capability operation ids so retries are duplicates). CLI pull
binds Ctrl-C cancellation
between pages/chunks/paths (never mid-import); MCP pulls have no external
cancel trigger; retries use bounded exponential backoff (100 ms base, 1 s cap),
and serving-capacity `store.busy`/`store.rate_limited` requeues a path within
its `path_timeout_secs` deadline after sibling paths release capacity.
When executed as a capability, `store.pull` forwards validated
`StorePathProgress` through the capability progress callback (`step=phase`,
concise bounded message, optional path/byte percent 0..=100) as
`OperationProgress` frames so the coordinator connection stays active during
long pulls; CLI/MCP events and schemas are unchanged.

`nod store serve` and MCP `store_serve` probe for a running local daemon and
route publication through capability `store.serve` when present, otherwise
falling back to one-shot publication; a one-shot CLI context mounts the
node-protocol server while running only when built through Governance with
node config/artifacts and `[store.serve].enabled`, while a direct one-shot
invocation publishes and returns after reporting. Running daemons reload
`published.json` at startup and periodic maintenance, serialize publication
updates under `locks/published.lock` and serve precomputed sorted membership
pages. Pulls acquire a cross-process root lock, preflight `min_free_bytes` on
both the Nix-store and staging/state/temp filesystems, verify the signed
closure into a bounded spool (`max_closure_spool_bytes`), build the disk-backed
delta plan within `max_plan_metadata_bytes` (batched path-info classification;
deterministic Kosaraju SCC cycle groups run sequentially before parallel
scheduling resumes), skip locally valid matching paths, fetch only missing
paths, verify every signature/strict-CA/chunk/NAR/digest and register a
persistent GC root under `shared/store/roots/`. Final local closure
verification compares exact requisites and each path's NAR hash/size,
references and CA metadata; deriver remains in manifests/closure entries/digests
as provenance and is not compared against optional local Nix DB deriver values
(`unknown-deriver` or a different recorded deriver is accepted). Real NAR
hash/size or reference/CA mismatches remain `store.path.conflict`. CA fields must be canonical
`text:sha256:`, `fixed:sha256:` or `fixed:r:sha256:` bound to the store-path
derivation; `fixed:r` must equal the NAR hash and flat/text CA paths require a
verified raw root-file content digest. NAR validation is byte-oriented
(valid non-UTF-8 names/targets accepted; empty/`.`/`..`/slash/NUL entries
rejected; store-path names reject leading `.` and whole `.`/`..` but allow
interior `..`). State cleanup is non-destructive by dead pid/TTL; disk
exhaustion/ENOSPC maps to `store.disk_space`, metadata/spool/plan bounds to
`store.limit`.

Errors use stable `store.*` codes (for example `store.trust.node`,
`store.trust.signature`, `store.trust.nix`, `store.trust.nix.revoked`,
`store.denied`, `store.path.conflict`, `store.disk_space`,
`store.staging.quota`, `store.limit`, `store.closure.mismatch`,
`store.closure.stale`, `store.unavailable.feature`). State layout and
migration are in `docs/operations/store-distribution.md`; peers on mixed
versions fail typed (no whole-closure artifact or legacy cache-peer fallback).
Limits: CppNix is not live-tested (Lix 2.95.4 is tested; JSON shapes for newer
Nix formats are handled), the >8 GiB `vm-store-path-heavy` check is
optional/tagged under `legacyPackages` and not in the default flake gate,
`[cache]`/`[artifacts]` stay disabled by default, cross-node distributed graph
documents/opaque adapter content still require `[artifacts]` and fail typed
`artifact.unavailable` during remote dispatch/graph transfer before lease when
disabled (local-only dispatch remains possible). Serving uses the shared
per-path export cache; historical benchmark figures measured per-stream export
before it existed and were not re-benchmarked. Residual limits: membership
entries, manifest materialization, SCC adjacency/reverse vectors remain in
memory within configured bounds; publication ownership is root-keyed without
per-consumer refcount; some application modules still do direct filesystem
I/O; rollout state without stored provenance skips optional rollback preflight
until the next successful deployment; unacked retained build results persist
until final ack/restart validation/state bounds; `tests/store_path_cli.rs`
covers daemon reload, daemon-routed serve/pull over real Iroh, replay/leak
checks and the one-shot CLI mount, but live CLI Ctrl-C and MCP live-daemon
routing lack live end-to-end tests; no independent security certification is
claimed (this documents implemented behavior; follow-up fixes may adjust
details).

## Cache operations

The namespace cache is a capability/role preset on the same node runtime
(ADRs 072–074, amended by ADR-084), not a separate service. Cache CLI leaves
require a node config with `[cache] enabled = true` (`--node-config` >
`NOD_NODE_CONFIG` > `/etc/nod/node.toml`); `nod cache serve` remains the
generic artifact-cache allowlist leaf (ADR-066), not the namespace peer
server. Cache manifests are the shared `StorePathManifest` (namespace
external); the redb index schema is version 2 and old index/manifest objects
are rejected without migration. Catalog operations are the
single contract (schemas in `docs/reference/schemas/`; policy-governed and
audited as operation `cache`; mutating operations enforce approvals where
policy requires):

| CLI leaf | Catalog operation | Notes |
|---|---|---|
| `cache status` | `cache_status` | read-only; namespace manifests/chunks/variants/pins/uploads/conflicts/metrics + tier0/staging/tier1b/seeding/build-through status |
| `cache push --path PATH... [--closure]` | `cache_push` | local store paths/closures into namespace cache; NAR/hash/trust/conflict/PoP/signing checks |
| `cache fetch --path PATH [--deriver DRV] [--no-closure]` | `cache_fetch` | verify/fetch/import path/closure from authorized peers/upstream; `--deriver` enables policy-gated build-through on a Tier 2 miss |
| `cache prefetch --path PATH... [--target store|tier1b] [--no-closure]` | `cache_prefetch` | explicit policy-gated warmup; `store` imports locally, `tier1b` fills bounded peer cache without importing |
| `cache verify [--path PATH...] [--skip-variants]` | `cache_verify` | read-only manifest/chunk/NAR/variant verification; non-zero on issues |
| `cache scrub [--path PATH...] [--skip-variants]` | `cache_scrub` | read-only non-destructive integrity/orphan scan; non-zero on issues |
| `cache repair [--path ...] [--dry-run] [--approval-id ID]` | `cache_repair` | destructive recovery (manifest object rewrite, variant/chunk quarantine, orphan cleanup, tombstone unavailable paths) |
| `cache gc [--dry-run] [--grace-secs N] [--approval-id ID]` | `cache_gc` | closure-aware pin/lease/grace GC; dry-run plan; commit-before-delete |
| `cache pin --path PATH [--no-closure] [--owner O] [--kind manual|generation|rollout|desired_state] [--ttl-secs N] [--approval-id ID]` | `cache_pin` | pins are Tier 2/namespace-only; expiry is fail-closed |
| `cache unpin [--id UUID...] [--path PATH] [--owner O] [--approval-id ID]` | `cache_unpin` | requires id, path or owner |
| `cache export --destination DIR [--approval-id ID]` | `cache_export` | version 1 export document + manifest/chunk/variant objects (plus Tier 1b peer-cache export when enabled) |
| `cache delete [--path PATH...] [--namespace-delete] [--reason R] [--approval-id ID]` | `cache_delete` | tombstones + physical cleanup; whole namespace deletion when requested |
| `cache rebuild-index [--reset] [--approval-id ID]` | `cache_rebuild_index` | rebuild redb metadata from stored objects (reset first when asked) |
| `cache peers [--namespace NAME]` | `cache_peers` | read-only trust grants, TTL hints, tier/staging/load/quota metrics |
| `cache keys [status]` | `cache_keys` | read-only public key lifecycle/revocation report (no secret material) |
| `cache keys rotate --new-key ID` / `retire --key ID` / `revoke --key ID [--public-key KEY] [--reason R]` | `cache_key_rotate` / `cache_key_retire` / `cache_key_revoke` | policy/approval/audit/event-gated key lifecycle |
| `cache serve --artifact-id ID... / --hash HEX...` | `cache_serve` | artifact-cache allowlist (ADR-066); separate from namespace Tier 2 peer serving |

Common flags: `--namespace NAME`, `--approval-id ID`, `--flake PATH`,
`--node-config PATH`. JSON streaming applies to `cache_push`, `cache_verify`,
`cache_gc`, `cache_fetch` and `cache_prefetch`; the other cache operations are
non-streaming. Capabilities (`required_node_capabilities` for routing; also
enable daemon peer serving): `cache.serve` (Tier 2 serving + artifact
`cache_serve`), `cache.status`, `cache.push`, `cache.verify`, `cache.gc`,
`cache.pin`, `cache.unpin`, `cache.export`, `cache.delete`, `cache.rebuild`,
`cache.fetch`, `cache.peers`, `cache.peer` (Tier 1b role), `cache.prefetch`,
`cache.keys`, `cache.scrub`, `cache.repair` and `store.serve` (Tier 0).

**Tiers and invariants.** Tier 0 serves local `/nix/store` paths on demand
with a temporary GC-root lease and zero persistent chunks (never duplicate a
path that is locally present); Tier 1 is ephemeral bounded staging under
`<cache>/stage` whose bytes return to zero after import (except chunks still
referenced by another pending operation); Tier 1b is the opt-in, hard-quota,
LRU/FIFO, no-pin, active-read-safe peer cache under
`<cache>/peer-cache`; Tier 2 is the retained namespace cache/object storage
with pins/GC/quota/signing/HTTP/build-through. Peer requests require explicit
`[peers.<name>].namespaces` grants and manifest binding (no hash-only oracle),
all received bytes/signatures/closure are re-verified, serving/fetch work is
bounded, and only Tier 2 or local Nix roots guarantee retention. No
fleet-wide replication, public discovery/DHT/mDNS, peer HTTP listener or SSH
exists.

**Strict cache configuration summary** (full bounds/defaults in
`docs/reference/schemas/node-config.schema.json` and
`docs/reference/configuration.md`):

- Core `[cache]`: `enabled=false`, `namespace=default`, `cache_dir`,
  `chunk_pool=isolated|shared`, `compression=zstd|none`,
  `compression_level` 1..=22, `default_compression`, `upload_txn_ttl_secs`,
  `gc_grace_secs`, `[cache.chunking]` (FastCDC v1), `[cache.quota]`,
  `[cache.limits]`, `[cache.trust]`, `[cache.http]`, `upstream_http_caches`;
  manifests use shared `StorePathManifest` (namespace external) and index
  schema version 2.
- Tiers/peers: core `[store.serve]` under `[store]` (enabled/serve_paths/caps;
  no namespaces/allow_store_paths), `[cache.stage]`, `[cache.fetch]`,
  `[cache.peer]` (including cache-only `allow_store_paths`),
  `[cache.seeding]`, `[cache.prefetch]`,
  `[peers.<name>].namespaces/store_serve/max_concurrent_requests/max_bytes_per_sec`.
- Lifecycle/build-through/storage/scrub: `signing_key_paths`,
  `[cache.signing]` (`primary_key`/`overlap_keys`), `[cache.build_through]`
  (enabled default false; explicit `namespaces`, `[[cache.build_through.builders]]`
  with `node_id`/`endpoint`/`capabilities` requiring `exec.build` and
  `store.serve`, global/per-builder concurrency/rate/timeout, negative cache,
  recursion budget, allowlists, disk preflight, `sign_outputs`),
  `[cache.storage]` (`backend=local|s3`; strict `[cache.storage.s3]` endpoint,
  bucket, prefix, region, path_style, exactly one credential file-pair or
  env-pair reference mode, timeouts/retries/multipart/read_your_writes; no
  inline secrets), `[cache.scrub]` (`enabled=false`, `interval_secs` 1..=2592000
  default 86400, `verify_variants=true`, `auto_repair=false`). The NixOS module
  mirrors these options and assertions.

**Keys, build-through, storage and scrub behavior.** Key files are `0600`
Nix secret keys loaded through the generic signer port; public-only state is
`<cache>/keys/<namespace>.json` (`0660`, atomic). Rotation overlap re-signs
narinfos on read with old+new active keys, retirement removes old server
signatures, and revocation fails closed before serve/import/upstream/
build-through; private keys never appear in config/report/log/event/audit.
Build-through triggers only on an authorized Tier 2 miss with a derivation
hint (`cache fetch --deriver` or peer manifest metadata), dispatches the
existing `exec.build` capability over Iroh to an explicit trusted builder,
fetches the builder's authorized Tier 0 output, verifies signature/provenance/
trust/revocation/closure/chunks/NAR/conflict and ingests into Tier 2; no local
implicit build or SSH exists. S3 objects are content-addressed under the same
storage port with conditional writes, ETag/size checks, retries, multipart and
optional read-your-writes confirmation; local state keeps only the
rebuildable index, staging/temp and keys; a namespace index is designed for a
single writer per namespace (deployment invariant for shared storage) and is
rebuildable (`cache rebuild-index`), with no distributed lock or multi-writer
coordination claimed. Scrub is non-destructive; repair is destructive/approval-gated and
tombstones unrecoverable paths; neither automatically refetches content.

**Observability and troubleshooting.** `cache status`/`cache peers` JSON
surfaces quota/used bytes, manifest/chunk/variant/pin/upload/conflict counts,
usage metrics (`requests`, uploaded/served/dedup bytes, chunks, GC,
verify_failures, scrub_*), tier0/staging/tier1b/seeding metrics (including
per-peer load and `fallback_reasons`) and build-through status/metrics.
Cache events (`cache_upload_committed`, `cache_conflict_rejected`,
`cache_gc_finished`, `cache_pin_changed`, `cache_data_deleted`,
`cache_tier0_exported|failed`, `cache_stage_evicted`, `cache_peer_denied`,
`cache_peer_cache_evicted`, `cache_peer_fallback`, `cache_fetch_completed`,
`cache_prefetch_completed`, `cache_build_through_completed|rejected|failed`,
`cache_keys_rotated|retired`, `cache_key_revoked`,
`cache_scrub_completed`, `cache_repair_completed`) appear in the daemon event
journal and may be observed with `nod daemon events` or `--json-stream`.
Common failures: disabled cache (`config` error — set `[cache] enabled`);
`cache.namespace` (unconfigured namespace); `cache.conflict` (same path
different NAR under reject policy); `cache.proof_of_possession` (missing proof
on duplicate metadata-only push); `artifact.trust`/`cache.trust.nix`/
`cache.closure` (manifest/Nix signature/trust/revocation/closure failure);
`artifact.limit`/`artifact.disk_space`
(quota/limit/disk preflight); `cache.verify_failed`/`cache.scrub_failed`/
`cache.repair_failed` (findings remain); `cache.stage.quota`/
`cache.peer_cache.quota` (hard tier quota; evict or raise quota);
`cache.peer.unavailable`/`cache.peer.truncated`/`cache.upstream.*`/fallback
reasons (peer/source unavailable, corrupt, quarantined or unauthorized — check
grants, endpoints, relay connectivity and `available`/load status);
`cache.build_through.*` (policy/trusted builder/negative cache/recursion/
disk); `cache.keys.*` (unknown/retired/revoked/primary key conflicts);
`cache.s3.*` (conditional/ETag/read-your-writes/auth/unavailable storage
errors). Operators should run `cache verify`/`cache scrub`, inspect
`cache status`/`cache peers`, check policy/approval/audit entries and read
`docs/operations/cache.md` and `docs/operations/store-distribution.md`;
never log or paste private key or credential values. Cache index schema v2
rejects old `metadata.redb`/v1 manifest objects (purge/rebuild or
repush/refetch; no migration). Explicit limits: zstd/none only (no xz/bzip2),
plain opt-in HTTP
listener with TLS at a reverse proxy, no built-in multi-writer S3, offline S3
test server only (no real cloud tests), no public discovery/relays required,
no SSH, no fleet-wide replication, no cargo-fuzz/soak workspace and no
automatic background rechunk/refetch.

## Distributed build

Distributed build evaluates one pinned source into a deterministic,
build-system-agnostic `BuildGraph` and spreads its independent steps across a
configured builder pool using signed leases/fencing, core store-path closure
transfer (plus generic artifacts for graph documents/opaque adapter content),
policy/trust/verification and crash-safe campaign state. The Nix adapter is
first; the SPI also has a non-Nix test adapter proving the boundary.
One atomic step is built by one builder at a time (no per-step splitting across
machines), there is no Nix remote-store wire protocol, no straggler
speculation, and no consensus/leader election. A campaign has one coordinator
authority; builders enforce local slots/quotas.

**Configuration.** `[build]` is a strict node-config section (top-level
`[lease]` remains the desired-state authority lease config):

- `adapters` (open ids such as `nix`; empty disables distributed build and
  keeps the existing path; unknown runtime adapters fail closed; max 64 unique
  ids);
- `slots` (1..=1024, default 1), `lease_ttl_secs` (1..=604800, default 60),
  `lease_renew_interval_secs` (default 20, >0 and < TTL), `max_parallel`
  (1..=1024, default 4), `max_retries` (0..=64, default 2),
  `step_timeout_secs` (1..=604800, default 1800), `min_free_bytes` (default
  256 MiB, <=2^60), `campaign_retention_secs` (1..=31536000, default 604800;
  on new campaign creation, terminal campaigns whose
  `updated_at.or(started_at)` is strictly older than this window are pruned
  fail-closed under per-campaign locks; active/recent/boundary/missing/future/
  locked campaigns and the campaign id being created are retained; no pruning
  on resume/load, status reads or every tick, and no periodic background
  pruner);
- `pull_mode` (default false; outbound builder claim loop),
  `default_verification` (`trusted-builder` default | `content-addressed` |
  `rebuild-verify`), `batching { enabled = false, max_steps_per_batch = 16,
  max_total_slots = 8 }` (bounds 1..=1024);
- `coordinator_quotas` (explicit coordinator key -> 1..=1024 slot grant, max
  1024 entries), `platforms` (open labels, max 16 unique; remote candidates
  must declare platforms explicitly), `features` (open labels, max 64 unique),
  `adapter_settings` (open bounded metadata max 64 entries; secret-like keys
  rejected; Nix uses `rebuild_verify_names` for explicit RebuildVerify opt-in).

A builder node (`build.execute` in `capabilities.enabled` or `pull_mode`) must
also configure `build.execute`, node identity + enabled Iroh transport, a
non-empty `adapters`, `store.serve` capability and
`[store.serve].enabled = true`; validation fails closed otherwise.
`[artifacts]` is not required for closure transfer; cross-node graph
documents/opaque adapter content still require it and fail typed
`artifact.unavailable` during remote dispatch/graph transfer before lease when
disabled (local-only dispatch remains possible). Coordinator-only nodes need
no builder capability.
`[gitops.build]` adds `distributed = "off"` (`off|auto|required`) and
`verification = "trusted-builder"` (`trusted-builder|content-addressed|
rebuild-verify`); non-default verification with `distributed = "off"` is
rejected, `auto`/`required` require non-empty `[build].adapters` and a runtime
adapter registry, and `auto` fallback is limited to trusted-builder
verification (never silently downgraded). The NixOS module renders
`options.nod.node.build` (camelCase mirror; distinct from the per-host flake
`options.nod.build`) and `nod.node.gitops.build.distributed`/`verification`;
setting `node.build` appends `build.execute`, `store.serve` and `store.pull`
and asserts non-empty adapters and store serving (not artifacts).

**State.** Coordinator campaigns and locks live in
`<state>/shared/build-campaigns/<campaign-id>.json` and `<id>.lock` (0660,
schema version 2, atomic, per-campaign exclusive lock). Builder lease/fencing/nonce/
result state lives in `<state>/private/build/state.json` (0600, schema version 2,
bounded lease/nonce/result history), persisted write-ahead before ack/build
with rollback on save failure. Content-addressed build graphs/blobs live in
`<state>/shared/build-artifacts/{graphs,blobs}`. Corrupt/unknown/wrong-schema
state fails typed (`build.state_inconsistent`); changed plan/source/
verification on resume fails `build.resume_mismatch`. Campaign GC-root leases
are released on completion/failure/cancel, best-effort with logged failures.
`BuildStepResultAck.retain_outputs` keeps accepted outputs' builder GC-root
leases and serving references active across retained `RebuildVerify`
acknowledgements until the final ack; rejected/unservable outputs release
publication (TTL from `[store.cleanup].published_root_ttl_secs`). Cached output
reuse verifies signed `BuildOutputEvidence` against plan trust and local
identity and rebuilds legacy unsigned records. Local/self target closure
verification requires a bound store-distribution service; unbound runtimes
fail `capability.precondition`, and remote self-built targets are verified on
the target.
When a new campaign is created (`start_campaign`, not resume/load, status read
or tick), the coordinator prunes persisted terminal campaigns
(`completed`/`failed`/`cancelled`) whose `updated_at.or(started_at)` is
strictly older than `[build].campaign_retention_secs` under per-campaign locks
where configured; active phases, recent/at-boundary terminal campaigns,
missing/future timestamps, the campaign id being created and busy-locked
campaigns are retained fail-closed; already-deleted documents are ignored;
the public prune call returns the deleted count and cleanup errors are logged
via `warn` without blocking creation. There is no periodic background pruner.

**CLI, catalog and MCP.** `nod build` accepts `--distributed`, `--plan`,
`--status`, `--cancel`, `--campaign ID`, `--node-config PATH`,
`--verification MODE`, `--adapter ID`, repeatable `--pool SELECTOR`,
`--approval-id ID` and `--reason TEXT` (plus existing target selection and
global flags):

- `nod build --plan` / catalog `build_plan`: deterministic plan preview
  (source pin, adapter, graph summary/steps, verification, pool/candidates,
  limits, graph digest, `plan_hash`) without building or activating. In
  `auto` mode it may select a deterministic fallback marker before build; with
  `--distributed --plan` mode is `required` and non-distributable graphs fail
  typed.
- `nod build --distributed`: runs a coordinator campaign under CLI-only
  `cli_build` policy (mode `required`; campaign id defaults to the derived
  plan id). Requires a bound adapter registry, node keypair, build artifact/
  transport/state adapters and `[build].adapters` or `--adapter`.
- `nod build --status` / `build_status`: read persisted campaign summaries
  (all campaigns, or one `--campaign` ID with the full campaign state).
- `nod build --cancel --campaign ID` / `build_cancel`: destructive,
  approval-bound when policy requires (approval binds the campaign
  `plan_hash`), broadcasts signed cancels and releases GC roots; `--reason`
  is bounded and secret-free.
- Catalog/MCP read-only inspection: `build_plan`, `build_status`,
  `build_builders`, `build_queue`, `build_leases` (no duplicate CLI leaf for
  the last three; `build_builders`/`build_queue`/`build_leases` are MCP-only
  read-only tools). `build_cancel` is destructive/open approval. Catalog is
  69 operations, 67 MCP tools, 35 read-only tools, 18 streaming operations
  (`build_plan`, `sync_rollback`) by default; enabling `[config_layer]` adds
  the read-only CFG-2 operations `config_check`/`config_explain`, read-only
  CFG-4a `config_export` and the CLI/catalog-only CFG-3/CFG-4a
  `config_propose`/`config_init`/`config_commit`/`config_freeze` (76
  operations, 70 MCP tools, 38 read-only). `--node-config` binds the configured
  `state.root` for
  build/store/artifact CLI paths rather than relying on the ambient default
  state.

Plan `plan_hash` is canonical `sha256:<hex>` over deterministic fields only
(source pin, adapter/version/descriptor schema, graph digest, target refs,
verification mode, normalized pool selectors, ordered candidates, trust,
authority, limits, bounded metadata), excluding timestamps, measured
durations, live load, cache hits and dynamic leases/assignments. Any
source/graph/adapter/policy/pool/trust/verification change changes the hash;
GitOps approval binds the composite GitOps plan hash including embedded
per-target build plans. Planning/preview never invokes an executor/verifier.

**Protocol and workers.** The optional `nod-node/1` feature
`build-graph-v2` is advertised alongside `store-path-v1`/`gitops-permit-v2`;
`capabilities-v1` remains the only required feature. Messages are canonical
signed JSON with tenant/trust-domain, nonce, expiry and clock-skew checks,
distinct from legacy `build_request`/`build_result`: `build_lease`
(`BuildLease`), `build_lease_ack`, `build_claim`, `build_progress` (heartbeat
and lease renewal), `build_cancel`, `build_step_result` and
`build_step_result_ack`. Peers that did not negotiate `build-graph-v2` are
refused with typed `capability.version_mismatch` and no silent downgrade.
Large graphs/evidence/logs are referenced by digest: graph documents and
opaque adapter content through generic artifacts, native Nix closures through
`StoreClosureRef`. Remote transport is Iroh only (optional outbound TLS
fallback), no SSH or new inbound listener; `pull_mode` builders claim work
outbound.

Builder workers advertise `build.execute`, admit leases under local
slots/quotas/policy, persist write-ahead state, execute one step (or a bounded
batch) through the adapter executor, publish signed per-output store closures/
`BuildContentRef` evidence (generic artifacts only for opaque content) and
idempotently resend unacknowledged signed results after restart while retaining
outputs until the final `retain_outputs=false` acknowledgement. Cached output
reuse verifies signed evidence against plan trust/local identity rather than
trusting unsigned legacy records.
Coordinator campaigns deterministically select ready candidates by adapter/
platform/feature/isolation/network/slot support and trust, batch small ready
steps by requirement group within `[build.batching]` and `max_parallel`,
prefer candidates with free capacity, skip verified cached outputs, retry
rejected/failed/offline steps on untried candidates within retry budget,
resume matching incomplete campaigns, and reject duplicate/stale/fencing-
mismatched results. Authority takeover increments epoch and invalidates old
leases/fencing tokens.

**Verification modes.** Policy may strengthen a mode, never weaken it;
unsupported adapter/step/mode combinations fail typed
(`build.verification_unsupported`/`build.verification_failed`):

1. `trusted-builder`: builder node ids must be explicitly trusted
   (`[store.trust].trusted_nodes` / plan trust policy; local executor when
   `trust_local`), with verified lease/fencing/provenance/evidence/closure
   signatures and declared output paths/identities. Untrusted builders are
   rejected before dispatch.
2. `content-addressed`: the adapter supplies an expected content identity per
   output (FOD content hashes on Lix; CA derivations are unsupported on
   Lix 2.95.x and rejected typed) and the coordinator verifies the published
   store closure NAR/closure identity (or generic artifact content identity for
   opaque adapters); allowed untrusted verified builders only under this
   mode/rebuild mode with explicit trust-policy opt-in.
3. `rebuild-verify`: explicit adapter/step metadata only (Nix fixed outputs
   are `ContentAddressed`; normal derivations only when named in
   `[build.adapter_settings].rebuild_verify_names`; never inferred from
   derivation JSON). The coordinator needs at least two distinct eligible
   builders per step, runs the second attempt alone excluding the first/earlier
   builders, streams/verifies the second remote closure digest/NAR without
   importing it (never reusing a same-path local store entry), and compares
   canonical NAR/content digests (`sha256:<hex>`, never timestamped generic
   transfer/manifest hashes) for exact output-set and digest equality.
   Mismatch/tamper/missing metadata/missing second builder fails typed,
   quarantines outputs and never activates; the only intentional duplicate
   execution is this second rebuild.

**Federation and shared builders.** Deployment scopes/rollout authority stay
disjoint (G3 rules unchanged); a builder pool may be shared across independent
coordinators only through explicit builder config/policy:
`[build].coordinator_quotas` keys are `node:<hex>`, `authority:<id>`,
authority id or coordinator hex; when grants are configured, an unlisted
coordinator is rejected `build.quota_exceeded`. Admission is local and
authoritative in order: signature/peer/trust/fencing checks, optional
allowlist/policy, disk preflight (`build.disk_full`), duplicate/replay state
check, global slots (`build.slot_exhausted`), per-coordinator quota
(`build.quota_exceeded`), then a one-slot fairness reservation for an idle
granted coordinator when at least two grants and enough global slots exist
(without consensus/global scheduler). Write-ahead persistence precedes ack.
Each coordinator has its own campaign state/authority; shared capacity never
grants rollout authority. Policy hooks use open actions `build.plan`,
`build.lease`, `build.claim`, `build.execute`, `build.verify`, `build.result`,
`build.cancel`, `build.status`; policy capability mappings are explicit and
approvals bind plan hash. Catalog capability mappings include
`build.execute`, `build.plan`, `build.status`, `build.cancel`.

**Observability and errors.** Events cover plan preview/fallback, campaign
planned/started/resumed/completed/failed/cancelled, lease issued/accepted/
rejected/expired/cancelled, step queued/ready/assigned/running/cached/verified/
failed/retried/completed, verification failure, policy denial and revocation.
Signed audit entries use operation `build` with bounded detail; usage counters
track bytes in/out, output size/count, wall time, attempts and cache hits per
campaign/step/builder/lease/attempt; daemon JSON/Prometheus exposes
`nod_build_*` counters and gauges plus `RuntimeSnapshot.build`/`workers.build`.
Errors use stable `build.*` codes: `graph_invalid` (invalid_input, exit 2);
`plan_mismatch`/`resume_mismatch`/`state_inconsistent`/`lease_expired`/
`lease_conflict`/`stale_fencing`/`output_conflict` (conflict, exit 4);
`adapter_unsupported`/`not_distributable`/`verification_unsupported`/
`feature_unsupported`/`no_eligible_builder`/`policy_denied`/
`approval_required`/`cancelled` (refused, exit 3); `input_untrusted`/
`builder_untrusted`/`authority_lost` (auth, exit 1); `input_unavailable`/
`builder_offline`/`slot_exhausted`/`quota_exceeded`/`disk_full` (unavailable,
exit 4); `timeout` (timeout, exit 4); remaining execution/verification/output
failures map to deployment (exit 1). Unknown `build.*` codes fail closed.

Minimal builder config example (replace node ids/paths with your own; no
secrets):

```toml
[capabilities]
enabled = ["build.execute", "store.serve", "store.pull", "transport.iroh"]

[store]
# core store-path distribution; caveat: cross-node graph-document/opaque
# adapter transport still needs a separate [artifacts] enabled = true block
[store.serve]
enabled = true
serve_paths = []
[store.trust]
trusted_nodes = ["<coordinator-node-id>"]  # builder trusts coordinator pulls
require_nix_signatures = false  # only for unsigned local build outputs
# the builder serves outputs to the coordinator: grant it on this node
[peers.coordinator]
node_id = "<64-lowercase-hex-coordinator-node-id>"
store_serve = true

[build]
adapters = ["nix"]
slots = 2
max_parallel = 4
default_verification = "trusted-builder"
platforms = ["x86_64-linux"]
features = ["kvm"]
[build.coordinator_quotas]
"node:<coordinator-node-id>" = 2
```

Limits: no per-step splitting across machines, no Nix remote-store wire
protocol, no speculative duplicate execution, no consensus/leader election or
shared rollout authority, Lix CA/dynamic/impure derivations unsupported
(CppNix remains a CI constraint), campaign GC-root release best-effort,
unacked retained results persist until final ack/restart validation/state
bounds, campaign retention pruning only on new campaign creation (terminal
campaigns older than `campaign_retention_secs` pruned under per-campaign
locks; active/recent/boundary/missing/future/locked retained fail-closed; no
periodic background pruner), and `rebuild-verify` requires an explicit
adapter marker plus two independent eligible builders. Verification
evidence and numbers: D4 tests (`build_hardening`, `build_adapter_agnosticism`,
`build_protocol_hardening`, domain properties), VM checks
`vm-gitops-distributed`/`vm-gitops-federation` in `nix flake check`, and
`docs/performance/distributed-build-benchmark.md` (single-host loopback
baseline, not WAN/real-build throughput).

## Integrations, providers and settings

An **integration** is the user-facing declared instance (adapter + settings +
desired state + policy + schedule + credentials); a **provider** is the
executable adapter/plugin speaking the JSON-Lines protocol with `Handshake`
and `provider.json` (`Manifest`). Declarations live under `integrations`
(`[integrations.<name>]` / `services.nod.integrations.<name>`); old
`[providers.<name>]`/`providers` declarations are rejected naming
`integrations`. Protocol v2 declares `kinds` (`{id, description?,
attributes_schema?}`, schema default `{}`; empty means open provider) instead
of `capabilities`. Provider settings are validated by the core against the
handshake `settings_schema` (JSON Schema 2020-12) before observe/plan/apply; a
missing/null/empty schema allows any settings. Failures are provider errors
with a path such as `settings/baseUrl`. `nod provider schema <command>` prints
the schema and `nod provider test` validates settings, strict manifest/handshake
equality and protocol conformance. Manifest agreement checks name, protocol,
kinds (id, description and canonical schema), operations, required permissions
and ownership with no capability-equality exception; runtime kind enforcement
uses the handshake. The core validates desired documents against the kind
schemas before observe/plan (duplicate keys, resource/absent contradictions,
undeclared kinds, path-qualified attribute errors; derived resources after
`{member}` expansion). `Change.expected` carries the observed resource for
update/delete; providers check current state before mutating and report a
per-change `conflict` error when it changed; apply results and adopted entries
carry `kind` and are matched by `(kind, id)`. Integrations accept `env_files`
for allowlisted provider-child credentials (values parsed from KEY=VALUE files
with comments/quotes, falling back to the core environment; missing declared
names fail before spawn naming the variable, values never logged). Ownership
records, rollback plans and locks are keyed by declaration name under
`shared/integrations/` with legacy `shared/providers/` read/migration.
`failure_policy` controls rollout-coupled node failures (`abort` fails the
rollout, `continue` records the failure visibly and lets hosts proceed);
`runs_on` limits daemon/sync scheduling to the named host; GitOps rollout
plans carry sorted integration nodes and the daemon runs up to
`[integrations].max_parallel` workers concurrently against the last verified
revision snapshot (local digest `local:<sha256 prefix>` without GitOps).
Successful verified applied runs record bounded declaration history at
`shared/integrations/<name>.revisions.json` (schema v1, limit 20, no secret
values). `nod integration rollback NAME` converges on the newest non-active
verified declaration with current env-file contents, that snapshot's protect
and max_deletions policy unchanged, updates ownership/plan, and truncates
history on verified success; refusal/failure leaves history unchanged and is
a typed error. Without revision history, the pre-B2 inverse-plan fallback
still runs (protect preserved, deletion cap relaxed because it undoes an
applied inverse). Rollout abort failures auto-roll back nodes applied in the
run in reverse topological order when `auto_rollback` is enabled. The NixOS
module resolves package providers through `meta.mainProgram`, appends them to
the daemon PATH, and interpolates file-backed desired/environmentFiles into
`preStart` so they remain in the unit closure.
`provider.json` may also carry `secret_backends` descriptors and
`capability_descriptors` for node capabilities.

The generic HTTP provider is packaged as `nod-provider-http`
(`providers/http/`, manifest name `http`, protocol 2, kinds `[]` (open),
ownership `marker`). Its settings require `baseUrl` and a `resources` map (each kind
configures list/create/update/delete methods and paths, plus optional
`idField`, `listField`, `ownedField`, `ownedValue` and `includeIdInBody`),
with optional `tokenEnv` and literal `headers`. Unconfigured `ownedField`
means every observed resource is `owned: false`; `ownedField`/`ownedValue`
mark ownership. HTTP 401/403 maps to `auth`, 429 to `rate-limited` (numeric
`Retry-After` becomes `retry_after_secs`), 5xx/transport/invalid JSON to
`transient`, other non-2xx to `config`, and malformed response shape to
`protocol`. Apply reports per-change `error` objects with the retry hint and
deduplicated `auth`/`rate-limited` conditions; `Condition` has only `kind` and
`message`, while `ProviderError` carries `retry_after_secs`.

## Agent credentials and actor identity

`nod agent` is a CLI-only administration surface over the local daemon (see
Governance above). `NOD_AGENT_TOKEN` authenticates CLI commands and MCP tool
calls through the daemon `auth.resolve` method; the resolved agent actor is
used in policy (`agent:<name>`), approvals (distinct identity) and audit
(`actor.agent`). Daemons resolve their own actor from the service account;
the same token is never logged or stored in plaintext.

## Daemon observation and control

`nod daemon` always starts the node runtime (control socket, events/audit,
approvals, agent credentials, transports, core store-path distribution when
enabled, artifacts, cache, node protocol and provider adapter plugins). Optional
workers come from node configuration or explicit CLI scope: a GitOps scope
(`[gitops]` targets/all/tag/role or CLI sync scope)
enables the GitOps worker; `[integrations].reconcile = true` (or
`--reconcile-integrations`) enables the integration loop; `[gitops.pull].enabled`
configures the pull worker; `[build].adapters` binds the build coordinator
and a builder node (`build.execute` or `pull_mode`) runs the build worker
(plus the outbound claim loop when `pull_mode = true`). A runtime-only node
needs no flake path, checkout, scope, ownership preflight or GitOps lock.
`--node-config` loads the strict
node config (defaults: `NOD_NODE_CONFIG`, else `/etc/nod/node.toml` when
present); CLI sync flags override node-config `[gitops]` values and unset CLI
values fall back to node config then defaults. `nod sync` accepts
`--node-config` with the same overlay and `--builder`; `nod sync
status`/`nod sync pull-status` also accept `--node-config`. A runtime-only
`nod daemon` starts without a flake path when no GitOps/integration worker is
enabled; a GitOps worker without a flake path fails closed, and an integration
loop without a flake path or `--config` fails closed.

**Strict `[gitops]` configuration.** `remote`/`branch` default
`origin`/`main`; `flake_path` is an optional absolute path (required for a
coordinator worker when no CLI/daemon flake applies); `interval_secs` >= 15
(default 60); `gate_interval_secs` 0 (disabled) or >= 5 (default 15);
`offline_backoff_secs` >= 1 (60), `offline_backoff_max_secs` >= initial
(1800), `gone_after_secs` (86400; 0 disables; status label/probe memory only,
never a verification waiver per ADR-090), `jitter_percent` 0..=50 (10).
Scope selectors `targets`/`all`/`tag`/`role` are normalized (`targets` sorted;
`targets = ["all"]` normalizes to `all = true` with empty targets; `all` +
`targets` and mixed `"all"` rejected; duplicates rejected; `tag`/`role` alone
select over all discovered hosts). Rollout defaults: `strategy = "batch"`,
`batch_size = 1`, `concurrency = 4`, `fail_fast = false`, `auto_rollback =
true`, `canary_hold_secs = 0`, `require_canary_healthy = false`,
`allow_downgrade = false`, `require_signature = false`, `last_hosts = []`.
`[gitops.build]`: `pool = []` (ordered selectors exact host, `tag:<tag>`,
`role:<role>`, `local`, `target`; globs/empty/duplicates rejected),
`allow_self_build = true`, `allow_local_fallback = true`, `max_parallel = 4`
(>= 1), `distributed = "off"` (`off|auto|required`), `verification =
"trusted-builder"` (`trusted-builder|content-addressed|rebuild-verify`).
Non-default `verification` with `distributed = "off"` is rejected; `auto`
falls back before build only for trusted-builder verification, and
`required`/`auto` require non-empty `[build].adapters` and a runtime adapter
registry. `[gitops.pull]`: `enabled = false`, `actions = ["switch"]` (non-empty
unique subset of `switch`/`test`/`boot`/`rollback`), `local_rollback = false`
(Nix module derives true when `deviceProfile.enable` is set). A scope or
enabled pull requires `desired.gitops` in `[capabilities].enabled`; enabled
pull also requires `[authority]`, node identity/Iroh transport, `store.pull`,
`exec.health`, `exec.status`, `exec.activate` for any non-rollback action and
`exec.rollback` when rollback is allowed; artifacts are not required. A
`[gitops]` section with neither a scope nor enabled pull is invalid; manual
node config must include `desired.gitops` (the module appends it when
`node.gitops` is set).

**Module split.** `nod.daemon.enable = true` renders the runtime unit and
strict node config only; it does not declare a GitOps scope. Configure a
GitOps coordinator via `nod.node.gitops` (1:1 with `NodeConfig.gitops`),
distributed builders via `nod.node.build` (mirrors `[build]`, distinct from
the per-host flake `options.nod.build`) and the integration loop via
`nod.node.integrations.reconcile`; assertions require `package`, matching
`node.state.root`/`daemon.stateDir`, a flake path for a GitOps scope/integration
loop (from `node.gitops.flakePath` or `daemon.flakePath`), a scope or enabled
pull for `node.gitops`, and `node.authority` for enabled pull. Builders are
runtime-only nodes configured with `nod.node.build` (or manual
`build.execute` + `[build]` + `store.serve` + `[store.serve].enabled`); the
module appends `build.execute`/`store.serve`/`store.pull` when `node.build` is
set and asserts non-empty adapters and store serving (not artifacts); pull
targets use the pull config; runtime-only nodes need neither flake nor scope.

Startup order: validate options, acquire `shared/runtime.lock` (every daemon)
and `shared/sync.lock` only when a GitOps worker is enabled, run
enrollment/identity/revocation setup (including remote token schema checks)
and security service wiring, bind and serve the control socket with lifecycle
`starting`, start the background device enrollment worker and coordinator
cleanup task when configured, then for a GitOps worker
run ownership preflight and self-check, load integration entries when the
integration loop is enabled, start configured transports, core store-path
distribution (when enabled or a store capability is enabled), artifact/cache
services and node protocol server, set lifecycle `running` and emit
`daemon_started`.
Ownership derives from each discovered host's `host.nod_config.node.gitops`
scope; runtime-only hosts are ignored. The preflight refuses startup with
`ownership.scope_mismatch` when self has no matching declared GitOps scope or
`ownership.overlap` when the scope may overlap another enabled declared GitOps
scope. A refusal emits `daemon_stopped`, flushes the journal and never emits
`daemon_started`. Because the GitOps lock is separate, a running runtime-only
daemon does not block `nod sync --once`; a second daemon runtime on the same
state dir is refused.

- **Status**: `nod daemon status [--host HOST | --all] [--socket PATH]` returns
  `{ "snapshot": RuntimeSnapshot }` with instance id, pid, version, lifecycle
  (`starting|running|draining`), `paused`, current `activity`, `schedule`,
  `integrations`, `last_cycle`, `pending_trigger`, `last_gate`, `metrics`,
  `state_dir`, `workers` (`gitops`, `integrations`, `pull`, `build`), `rollout`
  summary, optional `pull` worker snapshot (queue/last result/processed
  count), optional `build` snapshot (builder worker slots/active
  slots/active leases/unacked results, active campaigns/leases/steps/queue/
  active slots/total slots, latest campaign id/plan hash/graph digest/
  verification/phase) and `node_descriptor` (node id, labels/tags/roles,
  effective capabilities, limits, transport readiness/tickets/relay state).
  GitOps fields (`schedule`, `scope`, `repo`, `branch`, `flake_path`,
  `last_cycle`, `last_gate`) are nullable/absent on runtime-only nodes.
- **Metrics**: `nod daemon metrics [--host HOST] [--socket PATH] [--format
  prometheus|json]` returns `{ "metrics": RuntimeMetrics }`. Metrics include
  cycle, host, integration, gate and event counters plus
  `last_cycle_duration_ms`, `uptime_secs` and pull-permit/rollout counters
  (`permits_sent`, `permits_accepted`, `permits_rejected`, `permits_executed`,
  `permits_failed`, `rollout_resumes`, `rollout_resets`),
  `pull_local_rollbacks` and `pull_health_verdicts` label maps (M2.4),
  `boot_fallbacks` (ADR-099), plus
  `store_distribution` JSON counters/gauges (pull completion/failure,
  paths/bytes/chunks, served requests/bytes, denied, publications,
  quarantines, fallbacks, staging bytes, active exports). Prometheus text
  renders the daemon/cycle/integration/permit/rollout/build counter sets
  (`nod_*_total` with `# HELP`/`# TYPE ... counter`, including
  `nod_permits_*_total`, `nod_rollout_{resumes,resets}_total`,
  `nod_pull_local_rollbacks_total{outcome}`,
  `nod_pull_health_verdicts_total{verdict}` (no host/closure labels) and
  `nod_boot_fallback_total`,
  `nod_build_campaigns_{planned,started,resumed,completed,failed,cancelled}_total`,
  `nod_build_leases_{issued,accepted,rejected,expired,cancelled}_total`,
  `nod_build_steps_{completed,failed,cached,verified}_total`,
  `nod_build_{retries,fallbacks,verification_failures,bytes_in,bytes_out}_total`)
  and gauges (`nod_last_cycle_duration_ms`, `nod_uptime_seconds`,
  `nod_build_active_leases`, `nod_build_active_steps`,
  `nod_build_queue_depth`, `nod_build_active_slots`, `nod_build_total_slots`);
  the `store_distribution` object is exposed in the JSON snapshot/metrics
  envelope, not currently Prometheus-rendered. `--format json` or global
  `--json` emits the envelope.
- **Ownership**: `nod daemon ownership [--flake PATH]` reports every host
  runtime endpoint (host, enable, socket, optional GitOps scope, is_self) in
  sorted host order and pairwise conservative overlap conflicts among enabled
  GitOps declarations; runtime-only hosts have no scope and no conflicts.
- **Events**: `nod daemon events [--host HOST] [--socket PATH] [--after CURSOR]
  [--tail N] [--limit N] [--follow]`. In the catalog/MCP input `target` is
  optional and defaults to the local daemon target. A cursor is the string
  `"<instance_id>:<seq>"`. `after` and `tail` are mutually exclusive; `tail`
  defaults to 100; `limit` defaults to 100 and caps at 1000. An expired or
  rotated cursor returns `daemon.cursor_expired` with available cursor bounds.
  Event kinds include `daemon_*`, `cycle_*`, `cycle_deferred`,
  `gate_head_changed`, `gate_evaluated`, `deployment_*`, `host_state_changed`,
  `integration_*`, `gitops_permit_sent`, `gitops_permit_accepted`,
  `gitops_permit_rejected`, `gitops_permit_executed`, `rollout_resumed`,
  `rollout_reset`, `build_plan_previewed`, `build_plan_fallback`,
  `build_campaign_{planned,started,resumed,completed,failed,cancelled}`,
  `build_lease_{issued,accepted,rejected,expired,cancelled}`,
  `build_step_{queued,ready,assigned,running,cached,verified,failed,retried,
  completed}`, `build_verification_failed`, `build_policy_denied`,
  `build_revoked`, `store_path_pull_progress`, `store_path_pull_completed`,
  `store_path_pull_failed`, `store_path_served`, `store_path_denied`,
  `store_path_publication_changed`, `store_path_source_quarantined`,
  `store_path_fallback`, `operation_started`, `operation_progress` and
  `operation_finished`. `--follow` is CLI-only and is not an MCP tool; the
  catalog operation `daemon_events` has `streaming_events: false` and MCP never
  follows. `--json` and `--tail`/`--limit` with `--follow` are rejected as
  `invalid_input`. With `--json-stream`, event lines are emitted; a `shutdown`
  close exits 0 without a final result line, while a `lagged` close emits a
  final result error line (`daemon.subscription_lagged`, unavailable,
  retryable, exit 4).
- **Control**: `nod daemon trigger|pause|resume|reload|drain [--host HOST]
  [--socket PATH]`. With a GitOps worker `trigger` starts a sweep (or queues
  one behind the active activity); with only integration reconciliation enabled
  it starts an integration pass; with no worker it returns `invalid_input`. It
  fails with `daemon.paused`, `daemon.draining` or `daemon.starting` otherwise.
  Pause/resume pause GitOps sweeps and integration schedules; pull permits and
  the build worker/coordinator keep their own lease/authority/expiry/policy
  handling (campaign pause is a campaign-state phase, not the daemon flag).
  `reload` returns `{ "integrations": N }`,
  reloads integrations/policy fail-closed and fails with `daemon.busy` while an
  activity runs; runtime/scope/identity/transport changes require a restart
  (SIGHUP defers a reload until
  idle). `drain` finishes the active activity (no deadline), flushes the
  journal, removes the socket, releases the lock and exits 0; status and events
  remain served while draining. SIGTERM/SIGINT performs a bounded service
  shutdown (ADR-087): it drains, waits a 5-second grace for the active
  activity, aborts it at the deadline without writing a failed rollout or
  rolling back, emits/flushes `daemon_stopped`, shuts down workers/server/
  transports/store-path, releases locks and exits 0; a detached activation
  unit continues and the restarted daemon reconciles/resumes from persisted
  state.
- **Event notify**: `--event-notify COMMAND` (module option `eventNotify`)
  invokes `sh -c COMMAND` asynchronously for each `EventRecord` with one JSON
  line on stdin. Delivery uses a bounded 256-record queue, drops records with a
  warning when full, ignores hook output, logs failures, times out a hook after
  30 seconds, and drains for up to two seconds on shutdown.
- **Dashboard**: `nod dashboard` has Matrix, Details, Logs and Daemon panes
  (Tab cycles all four). The Daemon pane refreshes the local daemon socket
  about once per second with 500 ms timeouts, showing lifecycle, activity,
  schedule, metrics, integrations, last cycle and up to six recent events, or
  `Daemon not running` with a diagnostic when unavailable.

Control subcommands accept `--flake PATH` (default `.`) to resolve host
inventory. `--socket` is optional on control subcommands: a named host falls
back to its configured `nod_config.daemon.socket`; local targets default to
`/run/nod/daemon.sock`. Remote daemon control is not tunnelled over SSH or the
local socket; use node capabilities through the node protocol instead. Local
or no host uses the socket directly. `--all` queries inventory hosts whose
host `nod_config` has `daemon.enable == true` on each configured
`daemon.socket` and reports per-host errors in the data (exit 0 if the query
ran); overlapping repo, branch and scope combinations produce warnings.
Unknown hosts are `scope.unknown_host` (`not_found`, exit 2); unreachable hosts
or a missing daemon are `unavailable` (exit 4).

The control socket is 0660 and peer-credential authorized: read-only/socket
methods (`status`, `events.read/follow`, `auth.resolve`, approval/audit
methods) are allowed to socket-permitted peers with service validation;
mutating methods (`trigger`, `pause`, `resume`, `reload`, `drain`, `agent.*`,
`approval.request`, `capability.execute`) are allowed for root/daemon UID, or
for other peers only with a loaded policy allowing the mapped capability
unscoped (otherwise `control.unauthorized`). The NixOS module exposes
`options.nod.daemon` (`enable`, `socket`, `package`, optional `flakePath`,
`configFile`, `policyFile`, `eventNotify`, `stateDir`, `environmentFiles`,
`user`, `group`, `timeoutStopSec`, `extraArgs`); GitOps settings live under
`options.nod.node.gitops` and integration loop reconciliation under
`options.nod.node.integrations.reconcile`.

## Coordinator observation

A coordinator worker persists its snapshot at
`<state-dir>/shared/coordinator-state.json` (shared, atomic replace, 0660).
The read-only catalog operations `coordinator_status`, `coordinator_nodes`,
`coordinator_queue` and `coordinator_leases` read that snapshot and are also
available as CLI commands:

```text
nod coordinator status [--state-dir PATH]
nod coordinator nodes [--tenant NAME] [--online true|false] [--state-dir PATH]
nod coordinator queue [--node-id HEX] [--state pending|acked|failed] [--state-dir PATH]
nod coordinator leases [--node-id HEX] [--state active|expired|revoked|conflict|stale_epoch|offline|failed] [--state-dir PATH]
```

Without `--state-dir`, the commands use `NOD_STATE_DIR` or the configured
state root. The coordinator worker library (node registry/presence, versioned
desired-state offline queue, authority lease tracking, fleet capability
routing and audit collection) and the minimal Iroh/TLS test harness live in
the `nod-coordinator` crate; they are not a SaaS control-plane product. The
in-repo test harness (`nod-test-harness`) is test infrastructure only.

## Coordinator remote enrollment (ADR-092)

With `[coordinator.enabled] = true`, `coordinator.node_id` equal to the node
identity key and `[coordinator.enrollment] enabled = true`, the daemon serves
the optional `remote-enrollment-v1` protocol feature and persists the
coordinator registry at `<state>/private/enrollment-registry.json` (schema v1,
0600, flock-serialized atomic saves; `enrollment.lock` 0600). Active registry
devices and trust anchors get full sessions; pending/rejected/expired/unknown
keys offering the feature get one-exchange limited sessions (only one
`EnrollmentRequest`, then the stream closes; any other message is refused
`enrollment.session_limited`); revoked keys are refused at handshake
`enrollment.key_revoked`. Full-session enrollment requests are idempotent
retries for an existing `(token_id, node_id)` use only. Enrollment adds no
trust anchor, policy rule, peer or deployment authority.

Operator CLI and catalog operations (`group: Coordinator`; mutating operations
are policy-authorized, audited as `AuditOperation::identity()` and
secret-free):

```text
nod coordinator enrollment status [--state-dir PATH]
nod coordinator enrollment token list [--state active|revoked|expired|all] [--state-dir PATH]
nod coordinator enrollment token issue --kind single-device|batch [--host HOST]
    [--replace-node-id ID] [--max-uses N] [--ttl-secs S] [--token-out PATH] [--state-dir PATH]
nod coordinator enrollment token revoke TOKEN_ID [--reason TEXT] [--state-dir PATH]
nod coordinator enrollment device list [--state pending|active|rejected|expired|revoked|all] [--state-dir PATH]
nod coordinator enrollment device accept NODE_ID [--hostname NAME] [--profile REF] [--state-dir PATH]
nod coordinator enrollment device reject NODE_ID [--reason TEXT] [--state-dir PATH]
```

Issue returns the signed schema-v1 credential once (`data.token`); with
`--token-out` it writes exclusively to a 0600 `O_NOFOLLOW` file (refusing
symlinks/existing paths) and returns `token: null`/`token_out`. Credentials,
signatures and token nonces never appear in logs, audit, events, metrics,
errors, status or token/device lists; `enrollment_token_issue` is not
MCP-exposed. `enrollment_token_revoke` cancels pending uses and leaves active
devices active; `enrollment_device_accept` atomically revokes the old key for
re-enrollment and may assign an existing hostname/profile reference (no
configuration generation). Backup
`<state>/private/enrollment-registry.json` together with
`<state>/private/node.key` as security-sensitive state; restore offline with
the coordinator stopped via atomic replace, and revoke/replace all unexpired
tokens afterward because an older backup can re-enable consumed tokens until
their recorded state/expiry.

With `[enrollment] remote = true`, the device daemon validates the schema-v1
token file locally (regular file, no symlink, <=16 KiB, category-only
`io`/`json`/`schema` errors) against the pinned coordinator, configured
tenant/trust-domain and time window, then runs the exchange in a background
worker. It persists the frozen pending flow in
`<state>/private/enrollment-pending.json` (schema v1, 0600), reuses the display
code/label/hostname/labels across retries and restarts, generates a code at
most once per 10 s, polls pending at
`min(retry_interval_secs * 2^n, 30)` seconds, and applies backoff with ±10%
jitter to retryable errors (`busy`, `rate_limited` with retry-after hint,
`pending_limit`, `storage`, `token_not_yet_valid`, transport/handshake
failures); terminal errors (`pending_rejected`, `pending_expired`, token
errors, `wrong_*`, `invalid_token`, `request_mismatch`, `re_enrollment_*`,
`hostname_conflict`, `duplicate_node`, `pending_conflict`, `session_limited`,
`capability.version_mismatch`) clear the pending file, set
`failed:<code>`, and idle until reload or token-file inode/mtime change. On
every local state change it writes
`nod-enroll: state=<state> code=<code|-> label="<label>" node=<first12>
expires=<rfc3339|->` to `/dev/console` (ttyS0+tty1), the journal, the
secret-free `<state>/enrollment-status.json` (schema v1, 0644) and an
`enrollment_local_state` event. Active responses record the `EnrolledNode` and
hostname key state in `private/identity-state.json` without touching
`used_tokens` or adding trust/policy/peer authority. Legacy local
`enrollment.token_file` (`remote = false`) remains unchanged; a schema-v1
token there is a config error and a legacy token with `remote = true` is
rejected `enrollment.invalid_token`.

## MCP server

Start the stdio MCP server:

```text
nod mcp [--flake PATH] [--read-only]
```

It builds the application context from the effective flake, binds the local
daemon client (default socket) and speaks MCP over stdio.
Each client spawns a stateless per-agent process bound to one flake; stdout is
protocol only and logs go to stderr. Global governance flags such as
`--policy` apply before the `mcp` subcommand. Governance is resolved per tool
call: the policy is reloaded atomically (invalid policy fails closed before
the operation) and `NOD_AGENT_TOKEN` is resolved per call through the local
daemon `auth.resolve`; caller-supplied `state_dir` input fields are ignored.

- **Tools**: all catalog operations except `capabilities_list` and the
  credential-returning `enrollment_token_issue` (67 tools; 35 remain with
  `--read-only`; with `[config_layer]` enabled the read-only tools
  `config_check`, `config_explain` and `config_export` are added: 70 tools,
  38 read-only; `config_propose`/`config_init`/`config_commit`/`config_freeze`
  are not MCP tools),
  in deterministic order, with the operation id as the tool name. Direct calls
  to the CFG-2 tools while the gate is off return an error envelope with
  `config.feature_disabled`. `capabilities_list` is not a tool: calling it returns an
  unknown-tool JSON-RPC invalid params error. Input and output schemas match
  the catalog; `outputSchema` is the envelope schema (root `type: object`).
  Annotations derive from the catalog: `readOnlyHint` for `read_only`,
  `destructiveHint` for `destructive`, `idempotentHint` for pure or idempotent,
  `openWorldHint` from `open_world` (true for host, build plan/cancel,
  integration status/plan/apply/rollback, store and daemon tools,
  `cache_serve`, `cache_push`, `cache_fetch`
  and `cache_prefetch`; false for `audit_list`, `approval_request`,
  `pull_status`, `build_status`/`build_builders`/`build_queue`/
  `build_leases`, the
  `coordinator_*` tools, the read-only enrollment tools
  (`enrollment_status`, `enrollment_tokens`, `enrollment_devices`) and the
  local cache admin/verify/key/scrub tools among the exposed tools).
  Descriptions state scope requirements and side effects.
  Read-only tools include `daemon_metrics`, `daemon_ownership`, `pull_status`,
  `build_plan`, `build_status`, `build_builders`, `build_queue`, `build_leases`,
  the `coordinator_*` tools and the cache read-only tools `cache_status`,
  `cache_verify`, `cache_peers`, `cache_keys` and `cache_scrub`.
- **Calls**: success returns `isError: false`, `structuredContent` set to the
  envelope object, and a text block with the pretty JSON envelope. Invalid
  input or an operation error returns `isError: true` with the error envelope
  (`invalid_input` for parse/validation failures). An unknown tool (including
  `capabilities_list`) is a JSON-RPC invalid-params protocol error. Scope
  validation is the same as the CLI.
- **Read-only mode**: `--read-only` removes mutating tools from `tools/list`
  and rejects calls to them with `isError: true` and an error envelope
  (`refused`, code `mcp.read_only`, retryable false, exit 3).
- **Resources**: `nod://guide` (this guide) and `nod://capabilities` (the
  catalog JSON). There are no resource subscriptions and no prompts in v1.
- **Long-running tools and progress**: tools execute synchronously and return
  the final envelope. If the client supplies a progress token, the server
  forwards emitted operation/deployment/cycle events as MCP
  `notifications/progress` messages with that token, a strictly increasing
  numeric progress value and a short message (`operation_started`,
  `operation_progress`, `operation_finished`, or the event kind). The final
  result is unchanged; a failed notification is logged at debug level and
  never fails the call. MCP Tasks are out of scope in v1; the asynchronous path
  is `daemon_trigger` followed by `daemon_events`. `daemon_events` has no
  follow mode in MCP; it is a non-streaming tool (`streaming_events: false`),
  and `nod daemon events --follow --json-stream` is CLI-only.

Minimal MCP client configuration:

```json
{
  "mcpServers": {
    "nod": {
      "command": "nod",
      "args": ["mcp", "--flake", "/path/to/flake", "--read-only"]
    }
  }
}
```

## Examples

Discover the contract:

```text
nod capabilities --json
```

Preview and apply a deployment:

```text
nod status --all --json
nod plan web-01 --json
nod diff web-01 --json
nod drift web-01 --json
nod switch web-01 --json
```

Plan and run GitOps / inspect pull targets:

```text
nod sync --node-config /etc/nod/node.toml --plan --json
nod sync --node-config /etc/nod/node.toml --once --builder builder-a --json
nod sync status --drift --node-config /etc/nod/node.toml --json
nod sync pull-status --node-config /etc/nod/node.toml --json
nod daemon --node-config /etc/nod/node.toml --flake /srv/fleet --json
```

Customer-held authority (read-only status/verify and local signing):

```text
nod authority status --flake /srv/fleet --node-config /etc/nod/node.toml --json
nod authority verify --document release-auth.json --flake /srv/fleet --node-config /etc/nod/node.toml --json
nod authority keygen --key-out customer.key.json --public-key-out customer.pub --label "primary"
nod authority statement-sign --draft statement-draft.json --key builder.key.json --out statement.json
nod authority sign --statement statement.json --key customer.key.json --builder-key <builder-pub-hex> --release 1 --valid-days 30 --out release-auth.json --yes --json
```

Preview, run and inspect a distributed build (node config enables `[build]`):

```text
nod build target-a --plan --node-config /etc/nod/node.toml --json
nod build target-a --distributed --verification trusted-builder --node-config /etc/nod/node.toml --json
nod build --status --campaign <campaign-id> --node-config /etc/nod/node.toml --json
nod build --status --node-config /etc/nod/node.toml --json
nod build --cancel --campaign <campaign-id> --reason superseded --node-config /etc/nod/node.toml --json
```

Use a governance policy, plan binding and an approval:

```text
nod --policy policy.toml plan web-01 --json
nod --policy policy.toml approve --capability deploy_apply --plan-hash sha256:... --ttl 15m
nod --policy policy.toml switch web-01 --plan-hash sha256:... --approval-id <id> --json
```

Administer agent credentials and verify audit:

```text
nod agent add ci --owner alice
NOD_AGENT_TOKEN=nod_... nod --json plan web-01
nod agent rotate ci
nod agent revoke ci
nod audit --verify
```

Observe and control a daemon:

```text
nod daemon status --json
nod daemon metrics --format prometheus
nod daemon ownership --json
nod daemon events --tail 50 --json
nod daemon events --after "<instance_id>:<seq>" --limit 100 --json
nod daemon trigger --json
nod daemon pause --json
nod daemon resume --json
nod daemon drain --json
```

Stream a deployment or integration plan:

```text
nod switch web-01 --json-stream
nod integration plan example --json-stream
```

Serve and pull a core store closure (no `[cache]`/`[artifacts]` required):

```text
nod store serve --root /nix/store/...-closure --node-config /etc/nod/source.toml --json
nod store pull --root /nix/store/...-closure \
  --source <source-node-id>=nod-iroh:v1:<ticket> \
  --closure-digest <64-hex-blake3> --idempotency-key deploy-1 \
  --node-config /etc/nod/target.toml --json
```

Operate the namespace cache (node config enables `[cache]`; CLI operations use
the same catalog schemas as MCP and are audited):

```text
nod cache status --node-config /etc/nod/node.toml --json
nod cache push --path /nix/store/...-toplevel --closure --node-config /etc/nod/node.toml --json
nod cache verify --node-config /etc/nod/node.toml --json
nod cache gc --dry-run --node-config /etc/nod/node.toml --json
nod cache pin --path /nix/store/...-toplevel --ttl-secs 86400 --node-config /etc/nod/node.toml --json
nod cache unpin --id <uuid> --node-config /etc/nod/node.toml --json
nod cache export --destination /var/backups/nod-cache --node-config /etc/nod/node.toml --json
nod cache delete --path /nix/store/...-toplevel --reason retired --node-config /etc/nod/node.toml --json
nod cache rebuild-index --reset --node-config /etc/nod/node.toml --json
nod cache peers --node-config /etc/nod/node.toml --json
nod cache fetch --path /nix/store/...-toplevel [--deriver /nix/store/...-toplevel.drv] --node-config /etc/nod/node.toml --json
nod cache prefetch --path /nix/store/...-toplevel --target tier1b --node-config /etc/nod/node.toml --json
nod cache keys status --node-config /etc/nod/node.toml --json
nod cache keys rotate --new-key cache-key-2 --node-config /etc/nod/node.toml --json
nod cache keys retire --key cache-key-1 --node-config /etc/nod/node.toml --json
nod cache keys revoke --key old-key [--public-key old-key:...] --reason compromised --node-config /etc/nod/node.toml --json
nod cache scrub [--path /nix/store/...-toplevel] [--skip-variants] --node-config /etc/nod/node.toml --json
nod cache repair --dry-run --node-config /etc/nod/node.toml --json
nod cache serve --artifact-id <id> --node-config /etc/nod/node.toml --json
```

`cache status` and `cache peers` include Tier 1b quota/used/chunks/manifests/
evictions/quota rejections/hits, rollout seeding state (rollout wave,
rollback, wave-seeding hits/misses/hit-ratio basis points, availability hints,
prefetch policy, per-peer bounded load and safe fallback-reason counters) and
build-through enabled/builders/negative-cache/metrics (builds, successes,
failures, rejected untrusted/malformed, timeouts, latency, admitted
manifests/chunks/bytes). `cache fetch --deriver` supplies the missing
derivation hint so an authorized Tier 2 miss can trigger policy-gated
build-through on a configured cache node; no local implicit build occurs.
`cache keys` state is public-only under `<cache>/keys/<namespace>.json` (0660),
while private signing keys stay 0600; rotation overlap signs with old+new,
retirement removes old server signatures on rewritten narinfos, and
revocation rejects revoked signatures before serve/import/build-through.
`cache scrub` reports non-destructive integrity findings; `cache repair`
plans or executes recovery (`--dry-run`, policy/approval gated) by rewriting
manifest objects from the embedded index, removing corrupt variants,
quarantining/deleting corrupt chunks, cleaning isolated-pool orphans and
marking unrecoverable paths unavailable with tombstones. Status metrics
include scrub runs/issues/repairs/quarantined counts; outcomes emit
`cache_scrub_completed`/`cache_repair_completed` events and audit entries.
With `[cache.storage] backend = "s3"` objects live in the bucket under
conditional writes/ETag verification/bounded read-your-writes checks while
the local state keeps the rebuildable index, staging/temp and key state; a
namespace index is single-writer and rebuildable from stored objects. Cache
TLS termination is expected at a reverse proxy, xz/bzip2 codecs are not
supported, and no multi-writer S3/SaaS billing or public discovery is claimed
(see `docs/operations/cache.md` and
`docs/architecture/cache-positioning.md`).

## Intentionally not exposed

The following CLI leaves stay CLI-only and are never MCP tools or catalog
operations: `approve`, `approvals`, `agent add|list|revoke|rotate`, `audit
--verify`, `build`, `check`, `copy`, `dashboard`, `eval`, `exec`, `export`,
`gc`, `generations`, `graph`, `info`, `init`, `inputs`, `iso`, `metadata`,
`provider list|inspect|schema|test`, `integration adopt`, `reboot`, `secrets check|rekey`,
`store optimize`, `store push`, `update`, `watch`, `config` and `daemon` run.
(`nod build --plan|--status|--cancel` map to the catalog operations
`build_plan`/`build_status`/`build_cancel`; the `build` leaf itself, including
`--distributed`, is CLI-only `cli_build`, while `build_builders`/`build_queue`/
`build_leases` are catalog/MCP-only read-only operations. `nod mcp` itself and
the daemon control subcommands are CLI-only; the read-only catalog operations
behind status/metrics/ownership/events/control and build inspection are
exposed through MCP subject to policy and read-only filtering.) There is
no generic shell, interactive PTY or MCP-exposed command tool; the optional
node `exec.command` capability is argv-only, disabled by default and
policy/approval gated. There is no default inbound TCP listener; the only
opt-in inbound listener is the explicit HTTP binary-cache compatibility
frontend (`[cache.http]`, disabled by default). Node-to-node communication
uses the nod node protocol over Iroh (with an optional TLS gateway fallback). MCP exposes no tasks, prompts, resource subscriptions or
HTTP/SSE transport; progress notifications are supported only when a client
supplies a progress token. Secrets are never included in outputs, logs or
error envelopes.

### Hand boundary, attribution and apply gate (CFG-4c)

- `config_propose` accepts `op:"adopt"` with `path` and `systems`/`selector`;
  it claims an effective hand-owned value at priority 100 on scalar/record
  options as an ordinary `set` intent (v1 unless selector; deterministic id).
  Refusals: `config.adopt_collection_unsupported` (lists/attrsets),
  `config.locked_by_hand` (≤50), `config.adopt_priority_unsupported` (>100 or
  not 100/unavailable), `config.adopt_not_hand_owned`,
  `config.adopt_value_unrepresentable`, `config.adopt_value_diverges`,
  `config.secret_value_refused`. Gate item `adopt_equivalent` reverts
  (`adopt_not_equivalent`) when Q values differ or any system's toplevel
  drvPath/assertions change beyond source coupling.
- `nod config release <ID>... --patch FILE --reason TEXT [--dry-run]
  [--commit]` (catalog `config_handover`, StateChanging, MCP no) applies a
  verified unified patch (UTF-8, ≤1 MiB, ≤64 tracked regular files; only
  modifications; no create/delete/rename/copy/mode/binary/submodule; paths
  under `nod/`, `.nod.toml`, `flake.lock`, `.git*` refused; added lines
  secret-scanned; exact `patch_digest`) on a clean tree at HEAD. Gate:
  levels 0/1 at Q, all-system equivalence (`Equal` or `SourceCouplingOnly`),
  release ownership at priority ≤100 only from the intent file with equal
  effective value; unavailable definition origins revert
  `origin_unavailable`; shared hand literals reaching unclaimed systems
  report `release_affects_unclaimed_systems`. Refusals:
  `release_no_hand_definition`, `patch_invalid` (2),
  `patch_path_refused`/`patch_does_not_apply` (3),
  `release_not_equivalent`, `release_ownership_not_moved`. `detach` mirrors
  with optional patch (patch adds hand definition and deletes intents in the
  same Q); without patch a matching hand definition must already exist at P
  else `detach_no_hand_definition` with a rendered Nix snippet in details.
  Evidence records optional `patch_digest`; commits use
  `Nod-Operation: adopt|release|detach` and `Nod-Patch-Digest`. Undo works
  for adopt and detach-without-patch; patch commits fail
  `config.undo_unsupported` (use `git revert` + `check --full`).
- `nod config gate --base REV [--revision REV] [--accept-cross-system SYS...]
  [--accept-drift]` (catalog `config_gate`) proves committed base→revision
  history: levels 0/1 all systems, level 2 changed paths over S, I2, level 4
  all systems, four-evaluation I3 (B,C,V_B,V_C; `CrossSystemReference` blocks
  unless accepted; `SourceCouplingOnly` accepted; hand content changes report
  `HandChange`; mixed blocks; `Unevaluated` blocks) and drift (blocks unless
  `accept_drift`). Exit 0 satisfied+recorded under
  `<git-common-dir>/nod-config/gates/<digest>.json`; exit 1 unsatisfied with
  report but no record; deterministic `gate_digest` excludes
  digest/created/actor.
- `[config_layer] apply_gate = "required"` makes `fleet_plan`/`deploy_apply`
  require a matching gate record bound to the plan (`GitOpsPlan.config_gate`);
  when off plans/hashes are byte-identical. Refusals: dirty checkout, missing
  (run `nod config gate --base <deployed>`), stale env/loader/lock,
  drv/target mismatch, base mismatch against the rollout store (or
  `base_unverified` reported when no baseline exists), and
  `config.apply_gate_path_unsupported` from the sync reconciler. Derivation
  diffs use local store ATerm graphs with bounded, redacted root causes and
  dependency paths; check full reports `derivation_diff` and
  `source_coupling` is a proven I3 pass only for `SourceCouplingOnly`.
- Attribution/equivalence/check flags: `init --verify` reports
  `source_coupling_attributed` versus `hand_change`; freeze/upgrade accept
  `SourceCouplingOnly`; `config_export --intent ID...` filters intents.

### Repo-own preference, brings and comparison (CFG-4d)

- **Provenance:** `OptionDescriptor.declared_in` (`repo|external|mixed|nod|
  unknown`) and `declaration_files` (≤8 sorted) come from option
  declarations; `declaration_origin` checks the existing `NodPath` allowlist.
  Across systems an option counts as repo only when repo on every evaluated
  system.
- **Brings (opt-in):** `nod config check --full --brings` compares base vs
  candidate on S = scopes of changed intents plus `--on`
  (`intent_set_delta`); empty S gives `not_evaluated(no_intent_change)`.
  `nod config set|add|override|remove|exclude-module|refresh|retract|adopt|
  undo|propose --brings` includes the same in-scope option diff and
  derivation root causes in `ProposeReport.check.brings`. Outputs include
  `option_diff` (added/removed/modified, `definition_only`, `source_coupled`,
  `candidates_total`, `unclassified`, `coverage:
  explicit_definition_changes`, ≤256 listed) and per-system
  `derivation_diff`; timeouts become per-system `not_evaluated(timeout)` and
  never change status/gate/exit codes. Limitations:
  `option_diff_not_requested` without brings; with brings
  `brings_definition_bearing_only`,
  `brings_value_only_changes_not_listed`,
  `brings_source_coupling_fetched_only`; with compare
  `alternative_out_of_scope_not_evaluated`. Implementation uses metadata-only
  `DefinitionIndex` (never forces values/apply/defaults; explicit definitions
  `highestPrio < 1500`; failed namespaces/incomplete, 25k/32 MiB bounds) plus
  batched `OptionValues` (≤256 sorted paths, bounded/redacted values,
  bisection with 24-call cap, 8 MiB output bound; aborted values keep
  `value_query_aborted`).
- **Preference findings (non-blocking, on by default in propose and explain;
  check --full only with --brings):** a set/add/override/remove/adopt target
  declared external/mixed on in-scope systems yields a `RepoAlternative`
  (`target_path`, `reference_systems` up to 16, `reference_files`,
  `candidates[{path,type_name,value_on_reference,value_on_target}]`, `basis:
  same_file_declaration|repo_definition_only`, optional `comparison`).
  Repo/nod-declared targets never produce findings; an already-active repo
  module on target suppresses it. Never blocks or changes status, write gate,
  `config_gate` or exit codes. Explain derives findings from existing reach
  data plus at most one `RepoOptionIndex` query.
- **Comparison (opt-in):** `--compare-alternatives` requires `--brings`.
  For at most 2 candidates it checks secret scan + admissibility of transient
  `set R = value_on_reference` on P base view (refusal drops candidate with
  `alternative_not_admissible`/`alternative_value_unrepresentable`), runs a
  counterfactual `DefinitionIndex`/`OptionValues` via frozen-renderer
  `extendModules` (`rendered_extension`) and returns
  `AlternativeComparison { verified, common, bypassed ≤64, extra ≤64,
  result, method, limitations }`; `verified` means T appears in the
  alternative's brings with the same value. Counterfactuals are never
  written/staged/locked; out-of-scope effects are not computed.
- **Input errors:** `--brings` on check requires `--full`
  (`config.brings_requires_full`, exit 2); `--compare-alternatives` requires
  `--brings` (`config.compare_requires_brings`, exit 2).
- **Limits:** default-only options omitted; metadata-identical value-only
  changes and unfetched source coupling not listed (closure brings is the
  backstop); preference candidates are checked against the shared repo index
  plus target values; hosts with IFD/index errors report
  `not_evaluated(definition_index_unavailable)` or
  `unprovable(definition_index_incomplete)`; no new catalog operation or
  count (69/78, MCP 70/67, read-only 38), no stored preference state, loader,
  schema version, `.nod.toml` or NodeConfig change. Measurement on
  `mob-nb-01` accepted: fixture index warm 2.173 s / 486 entries / failed [] /
  577 MB; OptionValues 256 paths 0.673 s; nixfiles scratch `cld-edge-01`
  warm 3.114 s and `mob-nb-01` warm 3.821 s, failed [].
