# nod — Architecture Roadmap

> **Status:** Current — implemented `nod` v7 capabilities: I1–I10 engineering,
> local security hardening (H1–H6), the Iroh-only transport migration, the
> complete self-hosted namespace cache/peer mesh, GitOps 2.0 (ADRs 075–079),
> Distributed Build D0–D4 (ADRs 080–083), core store-path distribution
> (ADR-084), restart-safe activation/rollback, journal recovery and stale
> rollout recovery (ADR-085), retryable failed `store.pull` journal records
> under the same idempotency key (ADR-086), bounded service shutdown,
> persistent activation records, pull progress/default keepalive and resumed
> health/rollout reconciliation (ADR-087), and the Integration + Provider
> protocol v2 surface with rollout-coupled concurrent integration workers and
> revision-convergent rollback (ADR-088/089), availability-aware fleet
> verification with late intermittent-host catch-up (ADR-090), the
> shared-connection node-protocol idle-accounting transport fix, and the
> 7.1.1 one-shot Iroh client port/sync-status detail/git-PATH diagnostics
> fixes, the 7.2.0 standalone serving endpoint port range/in-band ticket
> addressing feature (ADR-093) with graceful lazy-endpoint shutdown on
> one-shot CLI exit, and the 7.2.1 patch fixing Iroh connection caching for
> same-node-id endpoints with relay-safe direct-only bounded auxiliary
> endpoints plus the pull-permit range-ticket end-to-end test, the unreleased
> base/runtime update path implementation (DEC-4, ADR-099), product decisions
> for build location (DEC-3, ADR-100) and on the remaining product questions
> (DEC-6), and proposed configuration-layer/implementation-roadmap
> documentation.
>
> **Next:** `nod` 7.2.1 is released (2026-12-30), the patch release for the
> corrected Iroh connection cache/relay-safe auxiliary endpoints and added
> real-Iroh pull-permit range-ticket coverage (see
> `docs/verification-matrix.md`). The 7.2.0 release added the optional bounded
> standalone serving port range (first-free ascending bind, in-band actual
> endpoint tickets, typed exhaustion) and graceful closure of the lazy
> one-shot CLI Iroh endpoint. Nixfiles pins 7.2.0 in the prior release and the
> 7.2.1 pin/rollout evidence is recorded in `docs/verification-matrix.md`;
> it sets
> `standalonePortRange = { start = 4101; end = 4109; }` with a mesh-only
> firewall contract for those ports, and keeps `git` on the system profile;
> `services.nod.integrations` with single-writer Authentik and
> `nod.availability = "intermittent"` for client hosts remain in place; the
> unreleased `develop` line adds DEC-4/ADR-099 boot assessment, one-closure
> base/runtime updates, layout pre-check, rollback-safe state fixtures and the
> compatibility promise (see [operations/upgrade-path.md](../operations/upgrade-path.md));
> next features (F5→F9) remain planned and not started. Nothing beyond the
> completed capabilities below is claimed.
>
> **Ordered open work:** tracked in the living
> [implementation roadmap](implementation-roadmap.md); this document keeps the
> implemented capabilities and explicit limits.

## Implemented capabilities

### Lifecycle and fleet operations
- `nod switch`, `nod test`, `nod boot`, `nod build`, `nod plan`, `nod diff`,
  `nod drift`, `nod rollback`, `nod status`: target selection
  `[TARGET/GLOB] [--tag] [--role] [--all]`, rollout strategies
  (all/canary/batch), DAG dependency waves, canary gates and maintenance
  windows, milestones serialized by `/run/nod/deploy.lock`. One build-placement
  policy is shared by every build path (explicit `--builder`/configured
  `buildHost`/builder pool/self/local), inspection resolves declared closures
  without building, and deployments realize only the drift set per builder
  group before activation. On root/systemd hosts activation and rollback run
  in detached transient units with durable `/run/nod/activation.json` records
  under the target deploy lock, so a daemon restarting itself does not turn a
  successful switch into a false failure or duplicate activation (ADR-085);
  `/run/nod` is preserved across service stop/restart, SIGTERM/SIGINT service
  shutdown is bounded (5 s grace then abort active activity without failed
  rollout/rollback), and resumed/idempotent activations run fresh health probes
  (ADR-087).

### GitOps 2.0
- Unified node runtime default for `nod daemon` with optional GitOps,
  provider-reconciliation and pull-executor workers; runtime-only nodes need no
  flake/scope/ownership/GitOps lock; separate `runtime.lock`/`sync.lock`;
  strict `[gitops]` config with normalized scopes/build pool/pull
  validation; module split (`nod.daemon` runtime-only, `node.gitops`,
  `node.integrations.reconcile`); ownership derived from `node.gitops`;
  updated daemon status/control/metrics/events.
- Deterministic `GitOpsPlan` schema v2 and canonical `plan_hash` with immutable
  source snapshot resolution/pinning, approval binding and build-free previews;
  `[gitops.build]` builder pool with deterministic balanced fan-out, ordered
  fallbacks, pinned source provisioning to remote builders over core store
  paths, verified signed `StoreClosureRef` provenance and trust-aware
  distribution (`builder_store` direct pull, executor pull-and-serve fallback,
  optional trusted `earlier_wave_store` peers); typed trust/precondition
  refusals before activation. Existing plan hashes/approvals are invalid.
- Persistent rollout state (`shared/gitops-rollout.json`, schema v3; schema 2 loads and migrates on save, including rollout-coupled integration node states) with
  semantic resume (including settling saved hosts observed at target closure
  with fresh health and setting `last_verified_rev` immediately once all
  always-on and present intermittent hosts are healthy (absent intermittent
  hosts excused; ADR-087/090), late intermittent-host catch-up without a new
  rollout/authority epoch or verified-history rewind, changed-plan reset/refusal (`gitops.plan_changed`) and
  corrupt-state reset (`gitops.rollout_state_invalid`), next-epoch
  supersession of stale terminal failed/aborted rollouts by clean no-change
  reconciliation, durable authority epochs and monotonic per-target permit
  sequences; federation with disjoint scopes and
  `gitops.cross_scope_dependency` rejection; self-scope worker.
- Signed `gitops-permit-v2` pull permits and target pull worker: closure
  digest + ordered `store_sources`, target verification/private queue schema
  v2/policy/trust (`[store.trust]`, not artifacts)/audit, `store.pull`
  acquisition + local activate/health/rollback under deploy lock, optional
  rollback closure preflight, coordinator send/poll/rollback/offline retry,
  `pull_status`/`nod sync pull-status`/daemon pull snapshot and counters.
- Verification: unit/integration/property tests, module-eval fixtures,
  `vm-gitops-build` and `vm-gitops-pull` (cache/artifacts disabled, core
  store-path serving); docs/ADRs 075–079/084, four authoritative GitOps specs,
  README/CHANGELOG/guide/reference/matrix synchronized.
  Explicit limits: no consensus/leader election, disjoint declared scopes only,
  no split derivation across builders in GitOps 2.0 itself (provided separately
  by Distributed Build below), core store-path closure transfer only (not cache
  Tier-2), pull targets require authority/store trust/capabilities (not
  artifacts). Daemon permit/rollout counters are exposed in JSON and Prometheus
  (`nod_*_total`).

### Availability-aware verification and late intermittency (ADR-090, 7.1.0)
- Per-host `nod.availability` (`always-on` default, `intermittent`; NixOS
  `options.nod.availability`, flake `config.nod.availability`, `.nod.toml`
  `[hosts.<name>] availability`) is applied through the shared discovery
  helper on sync/reconciler, rollback, `sync status --drift` and startup
  self-check paths. Verification excuses only absence of intermittent hosts
  (offline/missing memory); always-on offline/missing/stale/unhealthy and
  any observed defect (`misconfigured`, reachable-but-unhealthy) still block
  `last_verified_rev` and rollback verification. `gone_after_secs` is retired
  as a verification waiver and remains a status label/probe-backoff memory.
- Late returning intermittent hosts catch up directly to head when the
  revision is unchanged and the rollout completed: no new rollout record,
  plan hash or authority epoch, no integration phases, no verified-history
  rewind, host entries updated in place; failure re-establishes the durable
  retry marker; pull-executed no-record catch-up has a documented one-retry
  `gitops.permit_stale_sequence` caveat. `nod sync status` exposes
  availability and pending/blocking state. Integration snapshots remain
  gated on `last_verified_rev`, which now advances while only intermittent
  clients are absent. Older coordinators reject `config.nod.availability`
  and must be upgraded first.

### Distributed Build (D0–D4)
- Generic build-system-agnostic `BuildGraph`/adapter SPI with open descriptors
  (adapters, features, platforms, verification modes), content-addressed
  graph/action/evidence model, deterministic plan/`plan_hash`, pure scheduler
  primitives and typed `build.*` errors (ADR-080–082).
- Nix adapter planner (IFD detection with disabled IFD + fresh eval cache,
  pure-only evaluation, CA/dynamic/impure typed rejection, FOD/feature/
  multi-output classification, no-build planning), local sandbox executor
  (per-output `BuildContentRef::StoreClosure`/evidence, canonical NAR digests,
  GC roots) and verifier (TrustedBuilder/ContentAddressed/RebuildVerify with
  explicit `rebuild_verify_names` metadata, remote closure-digest/NAR streaming
  without import).
- Distributed coordination: signed `build-graph-v2` leases/acks/claims/
  progress/cancel/results (optional feature, typed mismatch refusal, schema
  version 2); coordinator campaign state/locks/scheduling/batching/failover/
  retry/cache presence/resume/epoch takeover (schema v2); runtime-only builder
  worker with private write-ahead state (schema v2)/admission/slots/quotas/
  disk preflight/cancel/resend; native inputs/outputs/external inputs over
  core store-path distribution, graph documents/opaque adapter content over
  generic `iroh-blobs` artifacts; explicit GC-root lease/release (best-effort
  cleanup). Builders need `store.serve` + `[store.serve].enabled` for closures
  (not `[artifacts]`); cross-node graph builds still need `[artifacts]`.
- Verification/federation: `RebuildVerify` independent second-builder
  canonical digest comparison, mismatch quarantine/no activation; explicit
  per-coordinator builder grants/quotas with fail-closed admission and one-slot
  idle-coordinator fairness reservation, no double booking/consensus.
- GitOps integration: `[gitops.build].distributed` (`off|auto|required`) and
  `verification`, deterministic per-target `GitOpsDistributedBuild` embedded
  in plan/hash/approval binding, pre-build summary verification and G2/G3
  output distribution/rollout provenance; `off` parity unchanged.
- Surface/observability: `nod build --distributed|--plan|--status|--cancel/
  --campaign/--verification/--adapter/--pool/--node-config/--approval-id/
  --reason`, six catalog/MCP operations (`build_plan`, `build_status`,
  `build_cancel`, `build_builders`, `build_queue`, `build_leases`; catalog
  total 60, MCP 59 tools, 30 read-only, 18 streaming), NixOS `nod.node.build`/
  `nod.node.gitops.build.distributed|verification`, events/audit/usage/
  Prometheus `nod_build_*` metrics and daemon build snapshot fields.
- D4 hardening/proof/benchmarks: failure-injection/crash-consistency matrices,
  domain property/model tests, protocol codec/fuzz hardening, second non-Nix
  adapter end-to-end proof plus vendor-isolation guard, ignored release
  benchmark baseline (`docs/performance/distributed-build-benchmark.md`),
  full VM checks `vm-gitops-distributed` and `vm-gitops-federation`; full gate
  recorded 1462 passed / 0 failed / 13 ignored at baseline `796e195` (package
  `doCheck = false`; full suite via `cargo test --no-fail-fast --offline`).
- Limits: no splitting one atomic step/derivation across machines, no Nix
  remote-store wire protocol, no straggler speculation, no consensus/global
  fair-share scheduler, Lix CA/dynamic/impure unsupported (CppNix CI
  constraint and not live-tested; JSON shapes handled), RebuildVerify needs
  explicit metadata + two eligible builders, GC-root release best-effort,
  campaign retention pruning on new campaign creation only (terminal states
  older than `campaign_retention_secs` pruned under per-campaign locks;
  active/recent/boundary/missing/future/locked retained; no periodic background
  pruner).

### Store-Path Distribution (ADR-084)
- Core path-by-path Nix store closure distribution (`store-path-v1`) replaces
  whole-closure artifacts across deployments, GitOps, pull permits, distributed
  build and cache Tier 0/Tier 1b/Tier 2 peer serving: signed paginated closure
  graphs, signed `StorePathManifest`s (shared format, namespace external),
  FastCDC/BLAKE3 chunks, strict byte-oriented NAR/CA/content-proof validation,
  delta pulls skipping locally valid paths, deterministic Kosaraju SCC cycle
  ordering, bounded parallel paths/chunks with bounded exponential backoff
  and path requeue for serving-capacity `store.busy`/`store.rate_limited`,
  failed-pull journal reopen/retry under the same key (ADR-086), capability
  progress forwarding and default Iroh keepalive derived from the idle
  timeout when unset (ADR-087), disk-backed planning bounded by
  spool/plan metadata caps, persistent staging with reservations/refcounts/TTL
  resume and non-destructive pid/TTL cleanup, GC-root leases/roots,
  cross-process root/path/staging/published locks including `published.lock`,
  `published.json` serving registry with daemon reload/maintenance, durable
  hashed operation journal/idempotency, CLI Ctrl-C cancellation, explicit
  `[store]` config/`[store.trust]`/peer `store_serve` grants, identity/Iroh
  preconditions for pull/builders/targets, and typed stable `store.*` errors
  (`store.limit`, `store.disk_space`).
- Capability descriptor v2 for `store.pull`/`store.serve` (nix/network/Iroh,
  no cache/artifacts feature gate); `nod store pull --root ... --source
  <node-id>=<ticket> [--closure-digest] [--idempotency-key] [--approval-id]`
  and `nod store serve --root ...` (daemon-routed with one-shot fallback);
  shared per-path export cache and 30-second stream write timeouts; catalog
  schemas/CLI/MCP regenerated.
- Protocol/state breaks: `store-path-v1` replaces `cache-peer-v1` and cache
  manifest/chunk wire messages; `gitops-permit-v2`, `build-graph-v2`, GitOps
  plan schema v2, permit/rollout/build campaign/builder state v2, shared cache
  index schema v2; old plan hashes/approvals, cache state/objects and mixed
  old peers fail typed without migration (see migration notes in the operations
  guide and `CHANGELOG.md`).
- Generic artifacts (`[artifacts]`, `iroh-blobs`) reduced to opaque content
  (build graph documents, non-Nix adapter payloads); `ArtifactManifest` and
  code contain no Nix closure metadata/imports; old Nix `[artifacts]` fields
  are rejected by strict config/module.
- Verification/evidence: domain/application/infrastructure/failure-injection/
  real-Iroh tests, 100,000-entry bounded-memory closure planner test, VM suite
  `vm-store-path` (four VMs, cache/artifacts disabled) plus migrated
  `vm-artifacts`/GitOps VMs, real-Iroh release baseline in
  `docs/performance/store-path-benchmark.md`, and optional >8 GiB
  `legacyPackages.<system>.vm-store-path-heavy` (not in default
  `nix flake check`).
- Limits: CppNix not live-tested (Lix 2.95.4 tested; JSON shapes handled),
  serving uses a shared per-path export cache while the historical benchmark
  measured per-stream export before that cache (not re-run), no public
  relay/WAN benchmark, membership/manifest/SCC state stays in memory within
  configured bounds, publication ownership is root-keyed without per-consumer
  refcount, some application modules still use direct filesystem I/O, MCP
  pulls have no external cancel trigger, retry backoff is fixed exponential
  without jitter or source-advertised capacity negotiation; no automatic source
  rebuild on missing path, no cross-node multi-writer state, no Nix daemon
  remote-store protocol, cache/artifacts disabled by default, optional heavy
  VM/manual run, fail-closed typed errors for old/mixed
  peers/config/state/index. `tests/store_path_cli.rs` covers daemon reload,
  daemon-routed serve/pull, replay/leaks and one-shot CLI mount, not live CLI
  Ctrl-C or MCP live-daemon routing.
- Remote execution goes through capability-aware routing over the node
  protocol; activation/rollback/health/probe/store/eval/build/source/provider
  run as local node capabilities (`exec.*`, `store.*`, `git.sync`,
  `source.import`, `provider.run`). No SSH, remote shell or `nix copy --to
  ssh://` path exists.
- `nod exec` is an argv-only `exec.command` capability (disabled by default,
  policy/approval gated, audited, no PTY, not MCP-exposed).

### Self-installing device image (M2.1, ADR-096)
- Off-by-default `nod.deviceImage` NixOS module builds a minimal installer
  closure plus payload (`x86_64-linux` GPT/EFI layout v1) and owns
  `system.build.raw`/`system.build.qcow` (single raw source) with
  `<baseName>.img`/`.qcow2`, `nod-image.json` (`nod-image/v1`, public trust
  material only) and `SHA256SUMS`.
- Installer script selects/classifies targets read-only first
  (`installed-same`/`partial-same`/`empty`/`non-empty`/`busy`), never writes on
  installed-same, refuses non-empty unless `overwrite = "allow"` (requires
  unattended), requires interactive `erase <disk>` otherwise, installs
  offline via `nixos-install`, verifies the payload/boot files/guards, writes
  `installed.json`, and reports a single
  `nod-install: result=... reason=... stage=...` line.
- `NodConfig` carries a strict camelCase `DeviceImageConfig` mirror; `nod iso`
  keeps `iso` untouched and adds the device-image hint on raw-efi/qcow2 build
  failures when disabled.
- Limits: layout v1 only, no private keys/tokens/SSH host keys/machine-id in
  the image (node key created on first boot), no Disko, ARM/SD, ISO
  replacement, rollback/recovery or bit-for-bit reproducibility claim;
  enrollment remains M2.2 phase 3b. Proof: `device-image-plan` check,
  module-eval fixtures/assertions, Rust config/hint tests and
  `tests/nixos/vm-image-install.nix`.

### Device profile module (M2.3, ADR-097)
- Off-by-default `nod.deviceProfile` NixOS module maps one digest-pinned
  container image plus environment/ports/volumes/restart/limits to a
  Podman-backed system through upstream `virtualisation.oci-containers`
  (`podman-<name>.service`); pure NixOS module with no nod tools and unchanged
  disabled toplevel.
- Pulled images use `name@sha256:<digest>` and `pull = "missing"` (digest
  required; never `tag@digest`); opt-in archive mode loads an in-store
  OCI/docker archive via `imageFile` with `pull = "never"` and `name:tag`.
  `registryAuth` (`registry` default from image name, `username`,
  `passwordFile`) maps to upstream login; `passwordFile`/`environmentFiles`
  are runtime path strings (no Nix path literals, not `/nix/store`) and never
  enter the store, evaluation or logs. Ports default to loopback `127.0.0.1`
  and never edit the firewall; named volumes live under `stateDir` with
  tmpfiles ownership; restart `always`/`on-failure` retries forever
  (`Restart=` at `mkOverride 90`, `RestartSec=2s`, `RestartSteps=6`,
  `RestartMaxDelaySec=60s`, `StartLimitIntervalSec=0`); `memoryMiB` maps to
  `--memory=<n>m`.
- `NodConfig` has a strict camelCase `DeviceProfileConfig` mirror shared with
  `tests/fixtures/device-profile.nod.json`; assertions give per-setting
  messages and the module-eval check proves disabled toplevel equality,
  rendered fields, archive mode, one negative fixture per assertion and
  refusal of a path literal. `tests/nixos/vm-device-profile.nix` proves the
  offline two-node flow (TLS registry with runtime htpasswd, boot retry without
  secrets, pulled digest, loopback/0.0.0.0 port behavior, kill/restart
  persistence, tag move still pinned, v2 specialization, offline switch back,
  archive specialization, leak/auth-file checks and no nod package in the
  closure).
- Limits: `x86_64-linux` proof, rootful Podman only (no Docker/rootless/
  compose), no IPv6 bind addresses or arbitrary host paths/devices/privileges,
  no image pruning, no nod-delivered credentials, no Podman native
  `--health-cmd`/container logs, rollback does not restore application data,
  no generated forms/UI or existing-repository overlays beyond the
  off-by-default CFG-4a/CFG-4b/CFG-4c/CFG-4d existing-repository slices
  (CFG-5; CFG-4b adds schema/loader v2, exclude-module, snapshot
  remove/freeze, selectors/refresh and package kind; the off-by-default CFG-3
  `device-container` template and intent compiler cover greenfield
  hand-written `nod.deviceProfile`), no reproducibility claim.
- M2.4 (ADR-098) adds the NixOS health mapping and `/etc/nod/health.json`
  (`nod-health/v1`) contract, the settle window and post-switch counter
  sample, `gitops.pull.local_rollback` automatic device-local rollback with
  durable `private/pull-local-rollback.json` stages/outcomes/quarantine,
  readable `HealthFinding`s and `/etc/nod/health.json` origins, the pure
  evaluation-error classifier with ErrorBody `setting`/`raw_detail` (16 KiB
  tail), offline intermittent-device catch-up proof, and the
  `vm-device-health-rollback` VM. Proof: module-eval health fixtures/assertions,
  domain/infrastructure/application/CLI tests, schema snapshots and
  `vm-device-health-rollback`.

### Base/runtime update path and boot assessment (DEC-4, ADR-099, unreleased)
- The customer-signed NixOS system closure is the one update unit for the nod
  binary, nixpkgs, kernel, initrd, systemd-boot and `/etc/nod` contracts; it
  uses the existing GitOps pull permit, `store.pull`, deployment lock and
  ADR-098 health/local rollback. No separate self-updater, A/B partition,
  channel server or reflash-only update path exists.
- Off-by-default `nod.bootAssessment` (default `nod.deviceImage.enable`)
  configures upstream `boot.loader.systemd-boot.bootCounting` (`tries`),
  `panic=<panicRebootSecs>`/`boot.panic_on_fail`, optional
  `watchdog.runtimeSecs`, `rebootAfterBootChange` (default false), assertions
  for systemd-boot/GRUB/bootCounting-capable nixpkgs, and writes
  `/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`).
  `nod-boot-check.service` before `boot-complete.target` waits for required
  units to stay active with unchanged `NRestarts` for `settleSecs`; success is
  blessed by upstream `systemd-bless-boot`, failure reboots while tries remain
  or logs exhausted and exits 1. `nod-boot-recover.service` (`OnFailure=` of
  `nod-daemon`) reboots while tries remain or when an exhausted profile entry
  has a non-bad fallback, avoiding blessed/no-fallback loops.
- `nod.deviceImage` emits `/etc/nod/device-layout.json`; activation refuses
  layout version/label changes before activation
  (`gitops.pull_layout_incompatible`). On daemon start the boot-assessment
  reconciler classifies loader entries/booted/profile state; fallback
  quarantines the target in existing `private/pull-local-rollback.json`
  (schema unchanged), appends a bounded outcome to new
  `private/boot-assessment.json` schema v1 (0600, fsync + `.bak`), emits
  `boot_fallback`, audit `rollback` reason `boot_fallback`,
  `nod_boot_fallback_total` and runs `exec.activate action=boot` on the booted
  closure to move the profile back. Unreadable state fails closed with
  `gitops.boot_assessment_state_invalid`.
- Bootspec comparison reports additive pull-status `boot_assessment { state,
  boot_change_pending, last_outcome }`; `rebootAfterBootChange` records
  `awaiting_reboot`, reboots through the deployment reboot port and records
  `boot_verified` or falls back; `PendingReboot`/`/run/reboot-required` are
  unchanged. The binding compatibility promise covers coordinator/signer N and
  N-1 (coordinator first), additive protocol changes, rollback-safe state
  (committed 7.2.1 fixtures and `tests/state_compat.rs`), option renames via
  `mkRenamedOptionModule`, supported bootCounting nixpkgs, layout v1 in place
  for life / v2 new installs and per-release CHANGELOG notes.
- Proof: `boot-check-script` flake check, module-eval fixtures/assertions,
  domain/application/infrastructure tests, `tests/state_compat.rs` and
  two-VM `vm-base-update` (first boot/bless with `canTouchEfiVariables=false`,
  v2 closure update/`boot_change_pending`/manual reboot, v3 initrd panic
  fallback/quarantine/event/audit/status/profile moved back, broken-nod
  live-switch recover/fallback, v5 opt-in automatic reboot/`boot_verified`).
  Limits: QEMU `x86_64-linux` proof, injected panic, no hardware
  watchdog/firmware/ESP power-loss/broken systemd-boot update proof (M3.2),
  N-1 binary skew by state fixtures rather than old-binary VM; details and
  operator recovery ladder in [upgrade-path.md](../operations/upgrade-path.md).

### Node runtime, capabilities and open model
- Unified `nod` binary / `nod daemon` runtime with systemd unit, private/shared
  state permissions, UDS control socket and peer-credential authorization;
  node config (`node.toml`/NixOS `nod.node`) is strict and rejects legacy SSH
  fields, fixed host roles, old `.nod.toml` sections/aliases and `nod.toml`.
- Capability model: validated ids/descriptors/registries, runtime
  preconditions, plugin/provider capability descriptors, effective set =
  configured ∩ preconditions ∩ local policy; open roles/labels/tags, secret
  backend descriptors, format registry, init template lookup and open artifact
  kinds/transports; generic provider optional-operation invocation; open
  audit operation ids; built-in `build.execute` without an artifacts
  precondition (builders use core store serving) and explicit policy/catalog
  mappings; `store.pull`/`store.serve` descriptor v2 with no cache/artifacts
  feature gate.

### Transport and network
- Transport-neutral `nod-node/1` protocol with canonical framing, version/
  feature negotiation, replay-protected three-message Ed25519 handshake,
  idempotency journal, safe cancellation and in-flight limits. Connection
  idle accounting tracks active streams in both directions (`active_streams`
  on `ConnectionPort` across Iroh/UDS/in-process/TLS), keeping the server
  accept loop alive for long outbound operations such as `store.pull` on
  shared connections while still reaping and closing idle connections.
  Lazy outbound-only Iroh client endpoints (one-shot CLI remote operations
  such as `nod sync status --all --drift`) bind an ephemeral local UDP port
  (preserving configured bind IP, address family, relay mode, discovery and
  node identity) instead of the configured fixed listener port; the daemon
  keeps the stable fixed port so advertised endpoints stay reachable and
  reports a typed address-in-use error on conflict with no silent fallback.
  Standalone CLI artifact/store serving runtimes bind the first free port in
  optional bounded `standalone_port_range` ascending (retrying only
  address-in-use, typed exhaustion) and propagate their actual endpoint
  ticket in-band; without a range they keep the fixed-port conflict behavior
  (ADR-093).
- Iroh QUIC transport (`nod-iroh:v1` tickets, NodeId identity, configured/
  self-hosted relays with TLS roots and failover, direct loopback/LAN,
  connection/stream limits, reconnect, relay outage events), optional outbound
  mTLS/HTTP2 TLS fallback; no inbound TCP listener from transports (only the
  opt-in HTTP cache frontend, ADR-072) and no SSH adapter.
- Conformance suite runs identically over in-process, UDS, Iroh direct, Iroh
  local relay and TLS fallback transports.

### Artifacts and store
- Core store-path distribution (`store-path-v1`, ADR-084): signed closure
  graphs/manifests, FastCDC/BLAKE3 chunks, strict byte-oriented NAR validation,
  strict CA syntax/derivation/NAR-hash/content-proof validation, path-level
  delta import/export, trust/revocation and source identity-lifecycle checks,
  GC-root leases/roots, bounded persistent staging, cross-process locks,
  dual-filesystem disk preflight, non-destructive cleanup, typed errors and
  `store.*` events/metrics; `store.pull`/`store.serve` (descriptor version 2),
  identity/Iroh preconditions for pull/builders/targets, and `nod store
  pull|serve` (daemon-routed serve) operate path-by-path over Iroh without
  cache/artifacts.
- Generic artifacts: signed opaque canonical manifests, BLAKE3 chunking,
  `iroh-blobs` transfer with bounded parallel pulls, resume after partial
  failure, disk-space preflight and optional HTTP source; no Nix store
  export/import or closure semantics.
- Cache namespace/peer surface (`cache_serve` generic artifact allowlist,
  `cache.peer`, `cache.prefetch`, `cache.fetch`, `cache.keys`, `cache.scrub`,
  `cache.repair` and all `cache_*` operations) and I10 cache (ADRs 072–074,
  amended by ADR-084): namespace-scoped FastCDC/BLAKE3 engine with shared
  `StorePathManifest`/narinfo, redb index schema v2, local and optional
  S3-compatible object storage, opt-in Nix HTTP read/write frontend, shared
  Nix trust/revocation verification, signing/conflict/proof-of-possession and
  key rotation/retirement/revocation, Tier 0 on-demand local-store serving with
  GC-root leases over `store-path-v1` cache scope, bounded Tier 1 staging,
  optional Tier 1b bounded peer cache, Tier 2 retained cache with pins/
  closure-aware GC/export/delete/index rebuild, rollout-aware availability
  hints/source selection/fetch/prefetch, policy-gated `exec.build`
  build-through, non-destructive scrub and approval-gated repair, failure-
  injection/property/fuzz tests, `vm-cache*` VM checks and cache benchmarks.
  Explicit deferrals remain documented (TLS termination at a reverse proxy, no
  xz/bzip2, no multi-writer S3 coordination, no cargo-fuzz/soak workspace, no
  public discovery/DHT, no real-cloud S3 tests, no fleet-wide replication).

### Security, policy, approvals, authority and audit
- Ed25519 node identity/enrollment/rotation/revocation lifecycle, trust
  anchors, tenant/trust-domain binding, signed requests, delegation grants,
  approval assertions, replay guards and single-use grant sets.
- Per-agent credentials (`nod agent add|list|revoke|rotate`, hashed private
  store, owner binding, `agent:` actors, `NOD_AGENT_TOKEN` via daemon
  `auth.resolve`).
- Policy composition: mandatory system policy + local policy + signed
  versioned/expiring platform policy layer, strict conjunction, principals
  including platform/node/role/agent patterns, atomic fail-closed reload for
  daemon/SIGHUP/MCP per call.
- Approvals: daemon-mediated approvals and pending requests
  (`approval_request`, `nod approve`, `nod approvals`), single-use/plan-bound,
  private state v3; cross-user flow through the daemon; consumed platform
  approval assertions.
- Signed audit: Ed25519 SHA-256 hash chain with head anchor, public key file,
  `nod audit --verify`, forward-only bounded outbox with acknowledged batches,
  offline buffering/retry and daemon background forwarding (`[audit.forward]`).
- Authority/leases with epochs, stale-epoch/version/conflict rejection and
  signed desired-state updates; revocation/trust updates audited.

### CLI policy and MCP hardening
- Exhaustive CLI leaf policy classification from one metadata registry;
  CLI-only `cli_*` capabilities (host-agnostic evaluation, approval refusal,
  mutating CLI audit) and catalog/control already-enforced mapping.
- Catalog-driven MCP: 60 catalog operations, 59 tools, 30 read-only tools
  (including `pull_status` and read-only build inspection), schema/annotation
  derivation, resources `nod://guide` and `nod://capabilities`, progress
  tokens, per-call policy reload and agent token resolution; no shell/exec/SSH/
  repl/dashboard tools, MCP Tasks or HTTP/SSE transport. 18 streaming catalog
  operations including `build_plan`; `nod build --plan/--status/--cancel` map
  to catalog build operations.

### Coordinator worker library and harness
- `nod-coordinator`: node registry/presence, versioned desired-state offline
  queue, lease/conflict tracking, fleet capability routing, audit collection,
  artifact/secret test ports, snapshot persistence and in-repo Iroh/TLS test
  harness for direct and customer-gateway topologies.
- Read-only catalog operations `coordinator_status`, `coordinator_nodes`,
  `coordinator_queue`, `coordinator_leases` and `nod coordinator ...`
  observation CLI.

### Machine interface and operations
- One catalog of 60 operations exposed through CLI and MCP (59 MCP tools, 30
  read-only, 18 streaming), standard envelopes, deterministic exit codes 0–4
  and committed JSON Schema snapshots (main and protocol suites, including
  `build_*` operations, store-path and `store_pull`/`store_serve` schemas, and
  `store-path-v1`/`gitops-permit-v2`/`build-graph-v2` protocol messages).
- Daemon status/metrics/ownership/events/trigger/pause/resume/reload/drain,
  durable event journal, event notify hook, dashboard Daemon pane; snapshots
  expose optional workers/rollout/pull/build state and GitOps permit/rollout
  plus build lifecycle events and JSON/Prometheus build counters/gauges.
- Provider protocol with JSON Schema settings validation, optional operations
  and generic HTTP provider.

### Verification and performance
- Unit, deterministic property-style invariant tests, integration tests
  (2–3 nodes + coordinator over Iroh, TLS fallback, generic artifact
  resume/disk-full/large transfer, core store-path failure-injection/real-Iroh
  delta/trust/GC/concurrency/resume, source bundles, distributed build
  failure-injection/crash consistency/protocol fuzz/domain properties and a
  second non-Nix adapter proof).
- Real NixOS VM checks (15 flake checks total: `providers`, `module-eval`,
  `vm-daemon`, `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`,
  `vm-gitops-distributed`, `vm-gitops-federation`, `vm-store-path`,
  `vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
  `vm-cache-build`, `vm-cache-fleet`):
  systemd/state/identity, direct and local-relay Iroh fleet deployment/
  rollback/lock, GitOps pool fan-out/fallback/source provisioning/store-closure
  distribution, signed pull-permit v2 delivery/policy/offline retry/persisted
  state, real distributed Nix graph campaigns/RebuildVerify/federation quotas,
  core store-path transfer/trust/GC/resume/conflict/concurrency/failover,
  TLS fallback, coordinator/gateway desired-state authority, cache HTTP/peer/
  rollout/build-through/fleet flows, policy/approvals/agent auth/audit and
  no-SSH package checks. The optional >8 GiB `vm-store-path-heavy` check is
  under `legacyPackages.<system>` and excluded from the default gate.
  Last recorded full gate at the 7.2.0 release commit (2026-12-30):
  1843 passed, 0 failed, 14 ignored; `module-eval` passed at the release
  commit, while the 13 VM checks and `providers` were not rerun there and
  single-process `nix flake check` is not claimed. The earlier 7.1.1 release
  gate (2026-12-30) recorded 1818 passed, 0 failed, 14 ignored; the 7.1.0
  release gate (2026-12-30) recorded 1807 passed, 0 failed, 14 ignored; the
  7.0.0 release gate (2026-12-29) recorded 1774 passed, 0 failed, 14 ignored with
  all 15 flake checks built and passed individually at `7a1114c`
  (`module-eval` and `providers` rebuilt at the 7.0.0 release commit); the
  6.0.4 release gate
  (1682 passed, 0 failed, 14 ignored), 6.0.3 release gate
  (1673 passed, 0 failed, 14 ignored), 6.0.2 release gate
  (1667 passed, 0 failed, 14 ignored), 6.0.1 release gate (1644 passed, 0
  failed, 14 ignored), 6.0.0 release gate (1640 passed, 0 failed, 14
  ignored), 5.0.3 release gate (1468 passed, 0 failed, 13 ignored),
  post-release slice 9 evidence (1600 passed, 0 failed, 14 ignored) and the
  final post-doc full gate on `bc721a0` (1640 passed, 0 failed, 14 ignored; 15
  `nix flake check` checks passed in 10m42s; `nix build` output
  `...-nod-5.0.3`) remain recorded in `docs/verification-matrix.md`
  (`doCheck = false` package; full suite via `cargo test --no-fail-fast
  --offline`).
- Ignored reproducible performance baselines for transport, streams,
  coordinator operations, audit/policy overhead, large `iroh-blobs` transfer,
  real-Iroh store-path delta/single-path/parallel/resume/relay/real-Nix
  transfer, distributed build orchestration/planner/artifact/GC-root/protocol
  overhead and cache/HTTP-vs-native/Iroh behavior recorded in
  `docs/performance/iroh-baseline.md`,
  `docs/performance/store-path-benchmark.md`,
  `docs/performance/cache-benchmark.md` and
  `docs/performance/distributed-build-benchmark.md` (plus D0 spike in
  `docs/performance/distributed-build-d0-spike.md`).
- Documentation handoff: ADRs 058–093, authoritative subsystem specs
  (including store-path distribution, integrations/provider protocol v2,
  availability-aware verification/health verdicts, standalone serving port
  range/in-band tickets, cache engine/tiers/trust specs, four GitOps 2.0
  specs, distributed build core, adapter contract, GitOps integration,
  RebuildVerify and federation specs),
  `docs/reference/configuration.md`, core store-path distribution and
  self-hosted cache operations guides, cache positioning/limits, GitOps 2.0
  and distributed build release notes plus 6.0.0 store-path migration,
  6.0.1/6.0.2/6.0.3/6.0.4 fix notes, 7.0.0 integration/provider protocol v2
  migration notes, 7.1.0 availability/verification and transport-fix notes,
  7.1.1 client-port/sync-detail/git-PATH notes and 7.2.0 standalone serving
  port range/in-band tickets notes in `CHANGELOG.md`, updated
  README/architecture/agent guide and verification matrix.

## Deferred / future roadmap

Open ordered work is tracked in the living
[implementation roadmap](implementation-roadmap.md); the entries below are
explicit limits and uncommitted directions, not a committed sequence.

- **Current release status**: `nod` 7.2.1 (2026-12-30) is a patch release
  fixing the Iroh connection cache for same-node-id daemon fixed vs
  standalone range endpoints with relay-safe direct-only bounded auxiliary
  endpoints and adding the real-Iroh pull-permit range-ticket e2e test
  (ADR-093 coexistence; machine surface unchanged). It includes all 7.2.0
  capabilities: the optional
  bounded standalone serving endpoint port range (`transport.iroh.standalone_port_range`
  / `standalonePortRange`, ADR-093) with shared first-free ascending binding
  for one-shot CLI serving runtimes, actual endpoint tickets propagated
  in-band, typed `StandalonePortsExhausted`, strict validation/default unset
  legacy behavior, and graceful closure of the lazy one-shot CLI Iroh
  endpoint, with the machine surface unchanged (60 catalog operations, 59 MCP
  tools, 30 read-only, 18 streaming). It includes the 7.1.1 patch: one-shot
  CLI Iroh client port isolation (ephemeral outbound client port, typed
  address-in-use error for serving runtimes, no silent fallback),
  `SyncHostStatus.detail` reachability visibility in `nod sync status`, and
  actionable missing-`git` PATH errors. It includes the 7.1.0 release:
  availability-aware
  fleet verification and late intermittent-host convergence (ADR-090: per-host
  `always-on`/`intermittent`, absence excused for intermittent hosts but
  observed defects never excused, `gone_after_secs` waived only for status and
  probe backoff, late catch-up preserving completed rollout and verified
  history, status availability/pending fields) and the node-protocol
  shared-connection accept-loop fix for long outbound operations, with the
  machine surface unchanged (60 catalog operations, 59 MCP tools, 30 read-only,
  18 streaming). It includes the 7.0.0 breaking Integration + Provider
  protocol v2 release (ADR-088/089): integration
  declarations (`services.nod.integrations`/`integrations`), provider protocol
  v2 (`kinds` descriptors with attribute schemas, strict manifest/handshake
  equality, desired validation and expected-state conflicts), integration-name
  keyed state/locks/plans with legacy `shared/providers/` migration, rollout-
  coupled concurrent integration workers, `runsOn` single-writer placement,
  revision history with `nod integration rollback`, rollout auto-rollback,
  schema-3 rollout/sync state and `nod sync rollback`. It includes the 7.0.0
  machine surface (60 catalog operations, 59 MCP tools, 30 read-only, 18
  streaming) and all earlier 6.x capabilities: the 6.0.0 core store-path
  distribution (`store-path-v1`, ADR-084) together with GitOps 2.0 and
  Distributed Build D0–D4 plus the 6.0.1 local closure deriver-provenance fix,
  the 6.0.2 store-path busy backoff/requeue, restart-safe activation/rollback
  with durable records and journal recovery, remote activation reconciliation
  and stale terminal rollout supersession fixes (ADR-085), the 6.0.3 failed
  `store.pull` journal retry fix (ADR-086), the 6.0.4 real-rollout fixes (pull
  progress/default keepalive, bounded service shutdown without self-activation
  deadlock, persistent `/run/nod` activation records, fresh
  resumed/idempotent health probes and resumed rollout host/verified-marker
  reconciliation, ADR-087), the 5.0.1 zstd packaging fix, the 5.0.2
  NixOS-module metadata deserialization fix, the 5.0.3 CppNix/Lix
  source-snapshot materialization fix and the 6.0.0 store-path
  protocol/config/CLI/state breaking changes. Nixfiles migration to
  `services.nod.integrations` with single-writer Authentik is prepared in the
  consumer repository with this release; next features (F5→F9) remain planned
  and not started. Do not treat the items below as committed work.
- **GitOps 2.0 follow-ups**: Multi-writer consensus/leader
  election and shared rollout authority remain explicitly out of scope; a
  closure's derivation DAG can now
  be distributed across builders via Distributed Build, while one atomic step
  is not split and no Nix remote-store wire protocol is added. GitOps closure
  transfer uses core store-path distribution (`store.serve`/`store.pull`),
  not the legacy artifact data plane or cache Tier-2; pull targets require
  authority/store trust/capabilities, not artifacts. A full `nod sync`
  remote-cycle/canary VM check is an optional follow-up (in-process cycle/gate
  tests exist; daemon permit/rollout/build counters are rendered in JSON and
  Prometheus, store-distribution counters are JSON-only in the snapshot).
- **Distributed Build follow-ups (explicit limits)**: CppNix fixtures/
  compatibility for CA/dynamic/impure derivations (Lix rejects them typed),
  periodic/background campaign retention pruning (current pruning runs only
  on new campaign creation, never on resume/status/tick; active/recent/
  boundary/missing/future/locked campaigns are retained fail-closed), optional
  future Nix remote-store-over-Iroh
  adapter as a separate non-core adapter, and federated capacity policy beyond
  local grants/one-slot reservation (no consensus/global fair-share scheduler
  is claimed).
- **Base/runtime update deferred items (ADR-099)**: real firmware quirks,
  hardware watchdog validation, real kernel/initrd defects, hangs without a
  watchdog, power loss during ESP vfat writes and broken systemd-boot updates
  are not proven by the QEMU `x86_64-linux` check (M3.2); N-1 binary skew is
  covered by committed state fixtures rather than booting an old nod binary;
  UI for pending reboots/fallback status belongs to the service repository.
- **Store-path deferred items**: CppNix not live-tested (Lix 2.95.4 tested;
  JSON shapes handled), optional >8 GiB heavy VM not in the default gate,
  no public-relay/WAN benchmark, shared per-path export cache postdates the
  historical per-stream-export benchmark (not re-run), no automatic source
  rebuild on a missing path, no Nix daemon remote-store protocol, no
  cross-node multi-writer state, no external discovery/availability registry
  for core (earlier-wave sources are plan/rollout-derived), in-memory
  membership/manifest/SCC state bounded by configured limits, root-keyed
  publication ownership without per-consumer refcount, some application
  modules still use direct filesystem I/O, MCP pulls have no external cancel
  trigger, retry backoff is fixed exponential without jitter or source-advertised
  capacity negotiation, unacked retained build results persist until final
  ack/restart validation/state bounds, and persistent import roots under
  `shared/store/roots/` require manual cleanup when retired.
- **Cache deferred items** (I10 is implemented; documented limits are tracked
  in `docs/architecture/cache-positioning.md`, `docs/operations/cache.md` and
  `docs/verification-matrix.md`): cache TLS/mTLS termination in core (use a
  reverse proxy), xz/bzip2 codecs, multi-writer S3 coordination beyond
  single-writer-per-namespace with rebuildable index (schema v2; v1 rejected
  without migration), real-cloud S3 integration tests, cargo-fuzz workspace and
  long soak campaigns, public discovery/DHT/mDNS (deliberately absent),
  WAN/public-relay benchmarks, and an optional transparency/provenance log
  beyond signed manifests/audit.
- **Multi-tenant SaaS control plane** (separate service, not this repo):
  API/UI/OIDC/SSO/SCIM/RBAC, billing/quotas, hosted gateway/relay service,
  hosted artifact/build service, secret vault, policy-signing service,
  dashboards/compliance/support. Future services consume nod's generic ports,
  protocol and `nod-coordinator` worker library; core has no tenant or vendor
  logic.
- **Network hardening benchmarks**: OS-level network-change/NAT
  rebinding/CGNAT/IPv6-only harnesses, WAN/public-relay benchmarks, soak/leak
  testing and a future cargo-fuzz workspace; current tests cover loopback and
  local relay/tls fixtures only.
- **Production TLS gateway/coordinator service**: current checks use the
  in-repo `nod-test-harness` loopback gateway; no production gateway service
  is deployed.
- **Out-of-band lifecycle**: node runtime installation, enrollment-token
  delivery and rescue of unreachable machines remain external operator
  workflows; nod does not own them.
- **Documentation links**: store-path distribution (ADR-084, spec,
  operations guide, benchmark), distributed build specs/ADRs 080–083, D0 spike
  and D4 benchmark baseline are listed in [README.md](../../README.md),
  [overview.md](overview.md) and [verification-matrix.md](../verification-matrix.md).

### Proposed product direction (planning only, not committed)

The [product plan](product-plan.md), [user journeys](user-journeys.md) and
[business plan](business-plan.md) (all Status: Proposed, 2026-12-30) describe
one product from individuals to enterprises, the first end-to-end demo, its gaps
against 7.1.1 and the split between this repository and the hosted service:

- [Remote enrollment](../spec/remote-enrollment.spec.md)
  ([ADR-092](../adr/092-remote-device-enrollment.md), **accepted 2026-12-31,
  normative spec complete; implementation not started**)
- [Customer-held deployment authority](../spec/customer-held-deployment-authority.spec.md)
  ([ADR-091](../adr/091-customer-held-deployment-authorization.md), **accepted
  2026-12-31; core implementation landed unreleased on `develop` 2027-01-01
  with `vm-authority` proof; DEC-3 build location and trusted-builder operation
  resolved 2027-01-02 by
  [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)
  (customer-owned builder/CI default; dedicated single-customer builder per
  pilot when none; no shared build farm; statement contract unchanged);
  signing GUI/hosted UI remain open**)
- [Device images and profiles](../spec/device-images-and-profiles.spec.md)
  (phase 2a device-profile module implemented in M2.3 per
  [ADR-097](../adr/097-device-profile-module.md); phase 2b health/rollback/
  readable errors/offline catch-up implemented in M2.4 per
  [ADR-098](../adr/098-device-local-health-rollback-and-readable-errors.md);
  phase 3a self-installing image layout v1 implemented in M2.1 per
  [ADR-096](../adr/096-self-installing-device-image.md); phase 3b enrollment
  M2.2 done; phase 4 base/runtime updates and compatibility promise
  implemented per
  [ADR-099](../adr/099-device-base-and-runtime-update-path.md) and
  [upgrade-path.md](../operations/upgrade-path.md); no private keys/tokens,
  Disko, ARM/SD, ISO or reproducibility claim)
- [Nix configuration layer](../spec/nix-configuration-layer.spec.md)
  ([ADR-095](../adr/095-intent-compiled-configuration-overlays.md), **accepted
  revision 2 with CFG-1 conditions 2026-12-31; CFG-1 spike complete; CFG-2
  read-only `config_check`/`config_explain`, CFG-3 greenfield intent
  compiler (`device-container` template, loader v1, `config_propose`,
  `config_check --full`, `vm-config-intents`), CFG-4a existing-repository
  compiler and CFG-4b schema/loader v2 (exclude-module, snapshot
  remove/freeze, selectors/refresh, package kind, `init --upgrade`), CFG-4c
  hand boundary/rollout/apply gate, CFG-4d repo-own preference/in-scope
  brings and CFG-5a Policy v2 config subjects/`ProposalDigest`-bound commit
  approvals/config-commit audit implemented off by default** — typed intent data + vendored loader/anchor, paired
  evaluation proof, hand-written Nix first-class; in-place writing model from
  [ADR-094](../adr/094-intent-based-configuration-layer.md) superseded,
  check/evidence direction retained)

**Product decisions 2027-01-02 (delegated by the maintainer):**
[ADR-100](../adr/100-trusted-builder-operation-and-build-location.md) resolves
DEC-3 (trusted-builder operation and build location: no shared build farm,
customer-owned builder/CI default, one dedicated single-customer builder per
pilot when none, operated cache allowed), and the remaining DEC-6 product
questions (local signing, website entrance, hosted-to-self-hosted history
export/import, readable errors, slow-link measurement gate, demand validation
and paying-pilot checkpoint, alternatives positioning, external security-review
gate, reference hardware, core configuration ownership) are recorded in the
[product plan § Product
decisions](product-plan.md#product-decisions-2027-01-02); validation evidence
remains tracked as milestone gates.

### Proposed Nix-augmentation directions (planning only, not committed)

The [Nix augmentation architecture and planning](nix-augmentation.md) document
(Status: Proposed — planning only; no implementation claimed, 2026-12-29)
captures the long-term vision of `nod` as a distributed, trusted
operations/augmentation layer for Nix/NixOS and a backlog of proposed
directions. None of these are active work, committed roadmap items or
implementation claims; existing status and limits above are unchanged. Each
direction links its alignment with implemented capabilities, guardrails,
proposed phases/proof and open decisions:

- [Supply-chain provenance](../spec/supply-chain-provenance.spec.md)
- [Agent-native Nix operations](../spec/agent-operations.spec.md)
- [Store over Iroh and remote environments](../spec/store-over-iroh-and-remote-environments.spec.md)
- [Attested secrets and workload identity](../spec/attested-secrets-workload-identity.spec.md)
- [Generation checkpoints and disaster recovery](../spec/generation-checkpoints-disaster-recovery.spec.md)
- [Nix SBOM and impact analysis](../spec/nix-sbom-and-impact-analysis.spec.md)
- [Elastic federated builders](../spec/elastic-federated-builders.spec.md)
- [Nix evolution adoption](../spec/nix-evolution-adoption.spec.md)
- [Deterministic shared evaluation cache](../spec/distributed-eval-cache.spec.md)
- [Signed flake-input mirror and private registry](../spec/flake-input-mirror-and-registry.spec.md)
- [Pre-rollout verification environments](../spec/pre-rollout-verification-environments.spec.md)
- [Fleet static analysis](../spec/fleet-static-analysis.spec.md)
- [Service-aware rolling upgrades](../spec/service-aware-rolling-upgrades.spec.md)
- [Fleet bisect and change attribution](../spec/fleet-bisect-and-change-attribution.spec.md)
- [Capability-based zero-trust access](../spec/capability-zero-trust-access.spec.md)
- [Hardware and node attestation](../spec/hardware-node-attestation.spec.md)
- [Offline and air-gapped operations](../spec/offline-airgap-operations.spec.md)
- [Nix-aware update and security automation](../spec/nix-update-automation.spec.md)
- [Trust domains and delegation](../spec/trust-domains-and-delegation.spec.md)
