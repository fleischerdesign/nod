# nod — Universal Nix Orchestration & Deployment Engine

`nod` is a single-binary NixOS orchestration, deployment and fleet-control engine written in Rust. It discovers `nixosConfigurations` from a flake, evaluates and builds closures through node capabilities, can split one closure's build graph across a configured builder pool, transfers Nix store closures path-by-path (and opaque content through generic artifacts), activates and rolls back configurations under a target-side lock, and exposes one typed operation catalog to the CLI, MCP server and daemon control socket.

Remote node communication uses the transport-neutral **nod node protocol over Iroh** (QUIC, NodeId identity, self-hosted or configured relays, direct/LAN connections) with an optional outbound **TLS fallback gateway**. SSH is not a nod transport or dependency, and nod opens no inbound TCP listener by default; the only opt-in inbound listener is the plain-HTTP Nix binary-cache compatibility frontend (`[cache.http]`, off by default) intended behind a TLS-terminating reverse proxy. Bootstrap, enrollment-token delivery and operator rescue remain out-of-band. The core is vendor- and SaaS-agnostic: self-hosted use has full policy, approvals, audit, authority and coordinator parity without license gates or phone-home; hosted multi-tenant products are outside this repository.

## Installation

Requires Nix with flakes enabled (for a source checkout, run the commands from the repository root).

```bash
# Run without installing
nix run github:fleischerdesign/nod -- --version

# Install the default package into your profile
nix profile install github:fleischerdesign/nod#default

# Build the default package
nix build github:fleischerdesign/nod#default
```

Releases are tagged `v7.x`; `v7.2.1` is the current release and `v4.0.0` is the first public tagged release (see [CHANGELOG.md](CHANGELOG.md)). 7.2.1 fixes Iroh connection caching for same-node-id endpoints with relay-safe direct-only bounded auxiliary endpoints (so daemon fixed and standalone range serving endpoints coexist) and adds the real-Iroh pull-permit range-ticket end-to-end test; 7.2.0 adds a bounded standalone serving endpoint port range with in-band endpoint tickets (ADR-093) and graceful lazy-endpoint shutdown on one-shot CLI exit; 7.1.1 fixed one-shot CLI remote operations by binding lazy outbound Iroh clients to an ephemeral port, clarified serving-runtime bind conflicts with a typed error, added per-host reachability detail to `nod sync status --drift`, and reports a missing `git` executable as an actionable configuration error; 7.1.0 added availability-aware GitOps fleet verification with late intermittent-host catch-up (ADR-090) and fixed long remote operations on shared bidirectional connections; 7.0.0 was the breaking integration release: `services.nod.integrations` replaces `services.nod.providers`, `.nod.toml`/flake `nod` output use `integrations`, provider protocol v2 replaces `capabilities` with `kinds`, and integration state/locks/plans are keyed by integration name with legacy state migration (ADR-088/089). From a checkout, `nix build .#default` builds `result/bin/nod` and `nix develop` enters the development shell with the verification toolchain.

Provider packages are separate flake package outputs: `nod-provider-http`, `nod-provider-cloudflare`, `nod-provider-authentik` and `nod-provider-example` (for example, `nix build github:fleischerdesign/nod#nod-provider-http`). No binary cache, hosted service or cloud account is required.

### Flake input and NixOS module

Add nod as a flake input and import its NixOS module; full options are documented in [docs/reference/configuration.md](docs/reference/configuration.md), with core store-path distribution guidance in [docs/operations/store-distribution.md](docs/operations/store-distribution.md) and cache deployment guidance in [docs/operations/cache.md](docs/operations/cache.md):

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    nod.url = "github:fleischerdesign/nod";
  };

  outputs = { self, nixpkgs, nod, ... }: {
    nixosConfigurations.my-host = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        nod.nixosModules.default
        {
          nod.enable = true;
          # nod.daemon.* is the runtime service; nod.node.* configures
          # capabilities, transport, [store] distribution/trust, optional
          # node.gitops/integrations/pull/build workers.
        }
      ];
    };
  };
}
```

## Key features

- **Unified node runtime**: one `nod` binary provides the CLI, `nod mcp`, `nod daemon`, capability presets, coordinator observation and a coordinator worker library; nodes are equal in software and differ by enabled capabilities, runtime preconditions and local policy. `nod daemon` always runs the node runtime; GitOps (`[gitops]` scope), integration reconciliation (`[integrations].reconcile`), target pull execution (`[gitops.pull]`) and the distributed build builder/coordinator workers (`[build]`) are independently configured optional workers, and runtime-only nodes need no flake checkout, GitOps scope or writer lock.
- **Open capability model**: validated capability descriptors and explicit enablement; plugin/provider capability descriptors; open roles/labels/tags, secret-backend descriptors (built-in `sops`/`agenix` as data), topology/inventory format registry, init templates and artifact kinds/transports; strict current config schemas with no legacy aliases.
- **Capability-routed execution**: `exec.eval`, `exec.build`, `exec.activate`, `exec.rollback`, `exec.health`, `exec.probe`, `exec.status`, `exec.generations`, `exec.store`, `exec.events`, `build.execute`, optional `exec.command`, `git.sync`, `source.import`, `store.pull`, `store.serve`, `cache.serve`, `provider.run` and `coordinate.*` capabilities are advertised, routed and enforced through one catalog.
- **Core store-path distribution (`store-path-v1`)**: the only Nix closure transfer mechanism (ADR-084), used by deployments, GitOps, pull permits and distributed build. Signed paginated closure graphs and per-path `StorePathManifest`s drive path-by-path delta pulls over the existing `nod-node/1` Iroh endpoint with FastCDC/BLAKE3 chunks, strict byte-oriented NAR and CA/content-proof validation, Nix/closure trust and revocation, source identity-lifecycle checks, GC-root leases, bounded persistent staging, disk preflight on both store and staging filesystems, spool/plan limits, non-destructive pid/TTL crash recovery, capability progress forwarding and a default keepalive derived from the idle timeout when unset (explicit override wins; ADR-087). No whole-closure artifact and no closure-wide byte cap; `[cache]`/`[artifacts]` are not required, while `store.pull`/builders/GitOps pull targets require node identity and enabled Iroh. `nod store pull --root ... --source <node-id>=<ticket> [--closure-digest] [--idempotency-key] [--approval-id]` and `nod store serve --root ...` (daemon-routed with one-shot fallback) expose the path-wise operations; Iroh tickets are public addressing metadata omitted from reports/events/audit/metrics.
- **Generic artifact plane**: `iroh-blobs` content-addressed transfer with BLAKE3 verification, signed opaque manifests, chunking, bounded parallel pulls, resume after partial failure and optional HTTP source, retained only for non-store opaque content such as distributed build graph documents and non-Nix adapter payloads.
- **Namespace cache and peer mesh**: FastCDC/BLAKE3 content-addressed cache engine sharing the `StorePathManifest`, Nix/trust and staging/GC primitives with core store-path distribution; zstd/none variants, embedded redb index (schema v2), Nix-compatible opt-in HTTP read/write frontend, server-side signing/trust/conflict/proof-of-possession handling, signing-key rotation/retirement/revocation, pins/closure-aware GC/export/delete/index rebuild, Tier 0 on-demand local-store serving with GC-root leases over `store-path-v1` cache scope, bounded Tier 1 staging, optional Tier 1b bounded peer cache, Tier 2 cache nodes and rollout-aware prefetch/fetch/source selection, policy-gated `exec.build` build-through, optional S3-compatible object storage (single-writer index semantics), and non-destructive `cache scrub` with policy/approval-gated `cache repair`. Limits: no xz/bzip2, no built-in TLS, no public discovery/DHT, no fleet-wide replication, no multi-writer S3 guarantee; old v1 cache manifests/index and `cache-peer-v1` are rejected without migration.
- **Standalone serving endpoint port range (ADR-093, 7.2.0)**: optional bounded `transport.iroh.standalone_port_range` (TOML `{ start, end }`, NixOS `standalonePortRange`, at most 16 inclusive ports disjoint from a non-zero `port`) lets short-lived one-shot CLI serving runtimes (artifact/store/cache/build transfer) bind the first free range port while the daemon keeps its stable fixed port (never falling back); the actual endpoint ticket is propagated in-band as local/source ticket, exhaustion returns typed `StandalonePortsExhausted`, one-shot CLI lazy Iroh client endpoints close gracefully on exit, and conservative rollout upgrades coordinator/host binaries before enabling the strict config field. Open the bounded UDP range only to fleet peers over the mesh.
- **Availability-aware fleet verification (ADR-090, 7.1.0)**: host-profile `availability` (`always-on` default | `intermittent`, NixOS `options.nod.availability`, `.nod.toml` per-host override) drives verification and rollback verification: offline/missing intermittent hosts are pending absence, always-on offline/misconfigured/stale hosts and any observed defect still block; `gone_after_secs` is only a status label/probe memory, not a verification waiver. Late returning intermittent hosts catch up to head without a new rollout record, plan hash or authority epoch and without rewinding verified history; `nod sync status` exposes availability and pending/blocking state. Older coordinators reject `config.nod.availability` and must be upgraded before rolling out hosts that declare it.
- **GitOps 2.0**: deterministic `GitOpsPlan` schema v2 with pinned source snapshot (revision/source path/digest), canonical `plan_hash` bound to approvals and shared by `nod plan`/`nod sync`/deploy; `[gitops.build]` builder pool with deterministic fan-out, ordered fallbacks, pinned source provisioning over core store paths and verified store-closure distribution (direct trusted builder→target, executor-mediated fallback and optional trusted earlier-wave store peers); persisted rollout state (schema v3; schema 2 loads with defaults and migrates on save) with semantic resume, changed-plan/corrupt-state refusal, authority epochs, integration node states and federated disjoint-scope validation/cross-scope dependency rejection; bounded verified revision history in sync state (schema v3) and `nod sync rollback` converge hosts and rollout-coupled integrations to the previous verified revision; signed `gitops-permit-v2` pull permits carrying closure digest/store sources with target-side verification, `[store.trust]` policy/trust, activation lock, health polling, rollback and offline retry (`nod sync pull-status`). `[gitops.build].distributed` (`off|auto|required`) and `verification` integrate distributed build plans/campaigns into the deterministic GitOps plan/hash and pre-activation trust path; no consensus/leader election is claimed for rollouts. Existing plan hashes/approvals must be regenerated.
- **Distributed build (D0–D4)**: a generic, build-system-agnostic `BuildGraph`/adapter SPI (Nix adapter first; a second non-Nix test adapter proves the boundary) schedules one pinned closure's independent steps across builders with signed `build-graph-v2` leases/fencing, deterministic planning and `plan_hash`, concurrency/batching, verified-cache skipping, candidate failover and typed errors (`build.*`). Native Nix inputs/outputs use `BuildContentRef::StoreClosure` (core store-path distribution); generic artifacts carry graph documents and opaque adapter content only. Output verification modes are `trusted-builder` (explicit trust), `content-addressed` (expected content/NAR identity) and `rebuild-verify` (explicit adapter metadata + independent second builder comparing canonical content/NAR digests, never timestamped manifest hashes), with quarantine/no activation on mismatch. A coordinator worker/daemon campaign host and runtime-only builder worker persist campaign state (`shared/build-campaigns/`, schema v2) and private lease/fencing state (`private/build/state.json`, schema v2), support crash resume and epoch takeover, explicit per-coordinator quotas/fairness for federated shared builders, and pull/claim mode without an inbound listener. Builders require `store.serve` + `[store.serve].enabled`, node identity and Iroh, not `[artifacts]`, for closures; cross-node graph builds with remote builders still require `[artifacts]` for graph documents/opaque content and fail typed `artifact.unavailable` during dispatch/remote transfer before lease when disabled (local-only graph dispatch remains possible). `BuildStepResultAck.retain_outputs` keeps accepted outputs leased/served through retained `RebuildVerify` acknowledgements until final ack; cached outputs verify signed evidence against plan trust/local identity; self/local closure verification fails closed on unbound runtimes. Exposed through `nod build --distributed|--plan|--status|--cancel`, six catalog/MCP operations (`build_plan`, `build_status`, `build_cancel`, `build_builders`, `build_queue`, `build_leases`), NixOS `nod.node.build`/`nod.node.gitops.build.distributed|verification`, events/audit/usage/metrics and VM checks `vm-gitops-distributed`/`vm-gitops-federation`/`vm-store-path`. Limits: no splitting one atomic step across machines, no Nix remote-store wire protocol, no speculative duplicate execution, no consensus, CppNix is not live-tested (Lix 2.95.4 tested; JSON shapes handled), Lix CA/dynamic/impure derivations remain unsupported, GC-root release is best-effort, unacked retained results persist until final ack/restart validation/state bounds, and `campaign_retention_secs` prunes expired terminal campaign state fail-closed on new campaign creation (no periodic background pruner).
- **Fleet lifecycle**: `switch`, `test`, `boot`, `build`, `plan`, `diff`, `drift`, `rollback`, canary/batch rollouts, DAG dependency waves, maintenance windows and health verdicts, serialized on the target by `/run/nod/deploy.lock`. Root/systemd activation/rollback uses detached transient units with persistent `/run/nod/activation.json` records across daemon restarts, bounded SIGTERM/SIGINT service shutdown without false failed rollouts, fresh resumed/idempotent health probes and resumed-rollout host/verified-marker reconciliation (ADR-085/087). Build placement honors `--builder` (where offered) > `.nod.toml` `build_host` > flake `config.nod.build.buildHost` > `[gitops.build].pool` (ordered fallbacks) > the target's `exec.build` (`allow_self_build`) > local fallback (`allow_local_fallback`); inspection resolves closures without building and deployments realize only the drift set per builder group.
- **Customer-held deployment authority (ADR-091, unreleased)**: opt-in `authority.kind = "customer_held"` separates scheduling (coordinator-signed `gitops-permit-v2` permits) from authorization (customer-signed `ReleaseAuthorization` documents with a 2..=16 key Ed25519 set, release ordering, validity cap, exact target/closure/digest/action binding and `release-authorization-v1` feature negotiation). Targets enforce the closed remote-path list before policy (no remote activate/rollback/command/store/build/configuration paths; read-only status/health/probe/events/generations remain policy-gated; governance updates accept only authorization-key signatures), strip authorization documents from the permit queue into private `release-authorizations.json`, refuse rollback permits, and roll back locally on a failing `Degraded` health verdict without coordinator contact. Strict TOML/NixOS module validation rejects overlaps and unsafe combinations; `nod authority status|verify|keygen|sign|statement-sign` covers read-only validation and offline local signing without exposing private keys; `vm-authority` proves a compromised coordinator cannot activate or remotely roll back and that an authorized release plus offline local rollback work.
- **Device base/runtime update and boot assessment (DEC-4, ADR-099, unreleased)**: the customer-signed NixOS system closure is the only update unit (nod binary, nixpkgs, kernel, initrd, systemd-boot and `/etc/nod` contracts) and travels through the existing pull permit, deployment lock and ADR-098 health/local rollback (no self-updater, A/B partitions or channel server). Off-by-default `nod.bootAssessment` (enabled by default for `nod.deviceImage`) configures systemd-boot boot counting (`tries`), `panic=<n>`/`boot.panic_on_fail`, optional hardware watchdog, `/etc/nod/boot-assessment.json` (`nod-boot-assessment/v1`), `nod-boot-check.service` before `boot-complete.target` and `nod-boot-recover.service` on `nod-daemon` failure. Failed generations exhaust their counter and fall back to the last blessed generation; on daemon start the reconciler quarantines the failed closure in existing `pull-local-rollback.json`, records the fallback in new `private/boot-assessment.json` schema v1, emits `boot_fallback`/audit `rollback`/`nod_boot_fallback_total` and moves the profile back. Bootspec comparison reports additive `boot_assessment` on `nod sync pull-status`; `rebootAfterBootChange` (default false) records `awaiting_reboot`, reboots and records `boot_verified` or falls back. Layout v1 updates in place; `/etc/nod/device-layout.json` changes are refused before activation with `gitops.pull_layout_incompatible`. Includes the binding compatibility promise (coordinator/signer N and N-1 with coordinator first, additive protocol changes, rollback-safe state checked by committed 7.2.1 fixtures and `tests/state_compat.rs`, option renames, pinned/bootCounting-capable nixpkgs assertion, layout v1/v2 and documented residual risks) and the two-VM `vm-base-update` proof; QEMU `x86_64-linux` only, injected panic, no hardware watchdog/firmware/ESP/broken-systemd-boot proof (M3.2) and N-1 binary skew covered by state fixtures rather than booting old binaries.
- **Remote security**: Ed25519 node identity, enrollment/rotation/revocation, trust anchors, tenant/trust-domain binding, signed requests/delegation grants/approval assertions, replay protection, authority/lease epochs, signed desired-state updates and strict policy conjunction across mandatory system, local and signed platform layers with atomic fail-closed reload.
- **Agent credentials**: per-agent `nod agent add|list|revoke|rotate` tokens (hashed in daemon-private state, optional owner binding), `agent:` actors and `NOD_AGENT_TOKEN` authentication for CLI/MCP through the daemon.
- **Governance and audit**: single-use daemon-mediated approvals and pending requests, private/shared state layout, node-signed Ed25519 SHA-256 hash-chained audit log with head anchor, offline forwarding buffer with acknowledged batches, and `nod audit --verify`.
- **Coordinator worker library**: node registry/presence, offline desired-state queue, lease/conflict tracking, fleet capability routing, audit collection and artifact/secret test ports; `nod coordinator status|nodes|queue|leases` observes a persisted snapshot. This is a generic library/harness, not a SaaS product.
- **Remote device enrollment (M2.2, ADR-092)**: `nod coordinator enrollment status|token issue|list|revoke|device list|accept|reject` with policy/audit/events/metrics and a durable flock-serialized `private/enrollment-registry.json`; optional `remote-enrollment-v1` one-exchange limited session for unknown/pending devices and full-session retry-only requests; schema-v1 signed token files, background device enrollment worker with pending display code/label console+journal+status files, active identity persistence, re-enrollment with operator acceptance, and relay-only outbound device enrollment (`tests/nixos/vm-enrollment.nix`). Issuing is excluded from MCP and credentials/signatures/nonces are never logged or persisted outside the one-time issue result/`--token-out` file.
- **Integrations and provider adapters**: declared integrations (`.nod.toml`/flake `integrations`; `services.nod.integrations.<name>` with `dependsOn` phase validation, `failurePolicy`, `runsOn`, auto package PATH wiring, `env_files` allowlisted child credentials and file preflight) use provider protocol v2 (`kinds` descriptors with attribute schemas, strict manifest/handshake equality, kind-aware apply results, expected-state `conflict` checks), core desired-schema validation (resources/absent/derived post-expansion), offline `nod integration check`, integration-name-keyed state with legacy fallback/migration, JSON Schema 2020-12 settings validation and a generic HTTP provider (`nod-provider-http`). GitOps rollout plans pin sorted before/after-hosts integration nodes to the target snapshot path and revision, enforce `abort`/`continue` failure policies, and daemon integration workers run concurrently up to `[integrations].max_parallel` (default 2) against verified revision snapshots with local digest labels without GitOps. Verified applied declarations are retained in bounded per-integration history (`shared/integrations/<name>.revisions.json`, schema v1, no secret values); `nod integration rollback NAME` converges to the newest non-active verified declaration with that snapshot's protect/max_deletions policy and truncates history on verified success. Abort failures of rollout-coupled integrations auto-roll back applied nodes in reverse topological order when `auto_rollback` is enabled, and `nod sync rollback` converges hosts and rollout-coupled integrations to the previous verified revision with plan/approval/audit and verified-history pop. The NixOS module resolves package providers through `meta.mainProgram`, appends them to the daemon PATH, checks file-backed desired/environmentFiles in `preStart`, and includes their closure.
- **Machine interface**: one capability catalog (76 operations; 70 MCP tools, 38 read-only, 18 streaming including `build_plan`; 69/67/35 with `[config_layer]` disabled) for CLI/MCP schemas and annotations, one JSON envelope contract, deterministic exit codes 0–4, and committed schema snapshots under `docs/reference/schemas/`.
- **Offline/self-hosted**: no license gate, phone-home or mandatory SaaS connection; local UDS control, local/Iroh direct or self-hosted relay operation, and deterministic loopback/local-relay tests. Cache storage backends, endpoint tiers, scrub/repair and multi-node VM/benchmark verification are implemented; cache TLS termination remains expected at a reverse proxy.

## CLI overview

```bash
# Discover the machine contract
nod capabilities
nod capabilities --json

# Lifecycle and fleet inspection
nod switch [TARGET/GLOB] [--tag TAG] [--role ROLE] [--all] [--strategy batch|canary]
nod test   [TARGET/GLOB] [--all]
nod boot   [TARGET/GLOB] [--all]
# Build on the configured buildHost/pool (--builder overrides this run),
# or run a distributed graph build/campaign with plan/status/cancel
nod build  [TARGET/GLOB] [--tag TAG] [--role ROLE] [--all] [--builder HOST] [--out-link PATH]
nod build  [TARGET] [--distributed] [--plan] [--status] [--cancel --campaign ID]
           [--campaign ID] [--verification MODE] [--adapter ID] [--pool SELECTOR]...
           [--node-config PATH] [--approval-id ID] [--reason TEXT]
nod plan   [TARGET/GLOB] [--all]
nod diff   [TARGET/GLOB] [--all]
nod drift  [TARGET/GLOB] [--all]
nod rollback [TARGET]
nod status [TARGET/GLOB] [--all]
nod exec   [TARGET/GLOB] [--all] -- <argv...>   # optional exec.command capability

# GitOps reconciler and pull status
nod sync [TARGET | --all | --tag TAG | --role ROLE] [--builder HOST] \
         [--plan | --dry-run | --once] [--node-config PATH] [--json]
nod sync status  [TARGET/GLOB] [--drift] [--offline] [--node-config PATH]
nod sync rollback [TARGET | --all | --tag TAG | --role ROLE] [--dry-run] \
                  [--plan-hash HASH] [--approval-id ID] [--node-config PATH]
nod sync pull-status [--node-config PATH]

# Governance, approvals and credentials
nod --policy policy.toml approve --capability deploy_apply --plan-hash sha256:... --ttl 15m
nod --policy policy.toml approve --request <ID> --ttl 15m
nod approvals [--state-dir PATH]
nod agent add|list|revoke|rotate <name> [--socket PATH]
nod --policy policy.toml switch web-01 --plan-hash sha256:... --approval-id <ID>

# Flake, store, integrations, providers and diagnostics
nod inputs | nod metadata | nod update | nod check
nod generations | nod gc | nod copy | nod store optimize
nod store pull --root /nix/store/... --source <node-id>=<ticket> \
  [--closure-digest HEX] [--idempotency-key KEY] [--approval-id ID]
nod store serve --root /nix/store/... [--root ...]
nod cache status|push|fetch|prefetch|verify|scrub|repair|gc|pin|unpin|export|delete|rebuild-index|keys|peers|serve
nod secrets check | nod secrets rekey
nod provider list|inspect|schema|test
nod integration status [NAME] | plan [NAME] | apply [NAME] | rollback NAME | adopt [NAME] | check [NAME]
nod config | nod eval | nod info | nod reboot | nod audit [--verify]
nod graph | nod export | nod init | nod iso | nod watch | nod sync

# Coordinator observation
nod coordinator status|nodes|queue|leases [--state-dir PATH] [filters]

# Daemon runtime and optional workers (local UDS); runtime-only needs no flake
nod daemon [--node-config PATH] [--flake PATH] [SYNC FLAGS] [--reconcile-integrations] \
           [--config PATH] [--socket PATH] [--policy PATH] [--event-notify COMMAND]
nod daemon status|metrics|ownership|events|trigger|pause|resume|reload|drain
```

Global output flags: `--json` emits exactly one envelope on stdout; `--json-stream` emits NDJSON event lines for streaming operations; `--log-format text|json`, `--color auto|always|never`, `--policy PATH` (env `NOD_POLICY`) and `--state-dir PATH` (env `NOD_STATE_DIR`).

## Node configuration and transport

Node config TOML (`--node-config`) and the generated NixOS module options cover identity/enrollment, tenant/trust-domain and anchors, enabled capabilities and plugin descriptors, open labels/tags/roles, peers (including `store_serve` core grants and cache `namespaces`), `[transport.iroh]`, optional `[transport.tls_fallback]`, policy, state dirs, integration reconciliation (`[integrations] reconcile`, `max_parallel`) and provider adapter plugin runners (`[providers]`), complete `[gitops]` worker/build/pull settings (`distributed`/`verification` included), `[coordinator]`, `[authority]`, `[lease]`, `[build]` distributed builder/coordinator settings, core `[store]` distribution/serve/trust/limits/transfer/staging/cleanup, generic-only `[artifacts]`, namespace `[cache]` and `[audit.forward]`. `.nod.toml` is the only project config filename; legacy `nod.toml`, SSH fields, fixed host roles and snake_case aliases are rejected. The NixOS module splits runtime service options (`options.nod.daemon`) from strict node config (`options.nod.node`, including `node.build`, `node.gitops`, `node.store` and `node.integrations.reconcile`) and device/boot options (`options.nod.deviceImage`, `deviceProfile`, `bootAssessment`) and renders one `nod-daemon` unit with `--node-config /etc/nod/node.toml`; `nod.node.build` mirrors `[build]` and appends `build.execute`/`store.serve`/`store.pull` when set (asserting store serving, identity/Iroh for builders and not artifacts), while runtime-only hosts need no GitOps scope or flake path; `store.pull`, GitOps pull targets and `build.execute` nodes likewise require identity/Iroh assertions. See `docs/reference/configuration.md` for the schema summary.

The state directory uses one current layout: root `0750`, daemon-private `private/` `0700` (`0600` files: node key, identity state, operation journal, `approvals.json` v3, `agents.json` v1, signed `audit.jsonl`/key/head, authority state, platform policy, target `pull-permits.json` schema v2, device-local `pull-local-rollback.json` schema v1, boot-assessment `boot-assessment.json` schema v1 (bounded outcomes + awaiting reboot, `.bak`), builder lease/fencing/result state `build/state.json` schema v2, coordinator `enrollment-registry.json` schema v1/`enrollment.lock`, device `enrollment-pending.json` schema v1 and token file), device `enrollment-status.json` schema v1 `0644`, public `audit.pub` `0644`, and shared `shared/` `2770` (`0660` files: `state.json` schema v3 (bounded `verified_history`), `gitops-rollout.json` schema v3 (schema 2 accepted and migrated on save; integration node states), `sync.lock`, `runtime.lock`, `events.jsonl` with rotation, `integrations/` (ownership, plan, lock and `<name>.revisions.json` verified declaration history schema v1 bounded to 20; legacy `providers/` read and migrated), `coordinator-state.json`, core store-path state under `store/` (`staging/` with `.lock` and owner/pid/expiry operation records, `tmp/`, pid-labeled `leases/`, persistent `roots/`, `locks/` including `published.lock`, `published.json`; non-destructive dead-pid/TTL cleanup), generic artifact cache under `artifacts/`, content-addressed build graph/blob store under `build-artifacts/`, campaign documents/locks under `build-campaigns/` schema v2, and namespace cache under `shared/cache/` with `chunks/`, shared `StorePathManifest` objects under `manifests/`, `variants/`, `metadata.redb` schema v2, ephemeral `stage/`, optional `peer-cache/`, public-only `keys/`, `gc-roots/`, `tier0-gc-root-leases/`, and scratch `tmp/`/`staging/`; with S3 storage immutable objects stay in the bucket while index/staging/keys stay local). Legacy root-level state/approval files, old cache index/manifest formats and old pull-permit/build/rollout action state are rejected; see the migration notes in `CHANGELOG.md` and `docs/operations/store-distribution.md`.

`[transport.iroh]` selects `relay_mode = "direct_only" | "disabled" | "configured" | "default"`, explicit `relay_urls`, optional `relay_tls_roots` for self-hosted relay CAs, discovery settings, bind address/IPv4/IPv6/port, optional bounded `standalone_port_range` (`{ start, end }`, at most 16 ports, disjoint from a non-zero `port`), connection/stream limits and timeouts. Public n0 relays are never used unless `relay_mode = "default"` is explicitly set. The daemon owns the stable configured fixed address/port and fails with an actionable address-in-use error if another process owns it, never silently falling back; standalone CLI artifact/store serving runtimes bind the first free port in `standalone_port_range` ascending when configured (typed `StandalonePortsExhausted` when exhausted) and advertise their actual endpoint ticket in-band, while without a range they keep the configured fixed port and fail on conflict; outbound-only one-shot CLI clients bind a local ephemeral UDP port while preserving bind IP/IP family/relay mode/identity. Open the bounded standalone UDP range only to fleet peers over the mesh. Network requirements are outbound UDP/QUIC to relays/peers and optional inbound UDP for direct connectivity; the transport opens no inbound TCP listener (the opt-in HTTP cache frontend is separate).

`[transport.tls_fallback]` is an off-by-default outbound mTLS/HTTP2 gateway transport carrying the same node protocol for networks where UDP/QUIC is blocked.

The Git adapter requires `git` on PATH; when the executable is missing it fails with a configuration error naming `git`, PATH and install guidance instead of a raw internal spawn error. The daemon systemd unit PATH includes `git`; non-daemon shells need it installed/on PATH.

The NixOS module renders one `nod-daemon` systemd unit with private/shared state permissions, `RuntimeDirectory`, `StateDirectory`, `UMask` and a PATH without SSH packages; `node.gitops` is appended as `desired.gitops` in the rendered node config and no GitOps sync flags are placed on the unit. See `modules/nixos/default.nix` and `docs/agent-guide.md`.

## MCP server

```bash
nod mcp [--flake PATH] [--read-only]
```

Catalog-driven stdio MCP server: 67 tools with the gate off (69 catalog operations except `capabilities_list` and credential-returning `enrollment_token_issue`; 35 read-only tools with `--read-only`) and 70 tools/38 read-only with `[config_layer]` (read-only `config_check`/`config_explain`/`config_export` added; state-changing config operations stay CLI/catalog-only) (including `pull_status`, the read-only `build_plan`/`build_status`/`build_builders`/`build_queue`/`build_leases` operations and `release_authorization_status`/`release_authorization_verify`), resources `nod://guide` and `nod://capabilities`, progress notifications for supplied progress tokens, and no shell/exec/SSH tools, HTTP/SSE transport or MCP Tasks.

## Quality gate and verification

```bash
nix develop -c cargo fmt --all -- --check
nix develop -c cargo clippy --all-targets --offline -- -D warnings
nix develop -c cargo test --no-fail-fast --offline
nix build .#default --no-link --print-out-paths
nix flake check
```

`nix build .#default` builds the release `nod` binary with `doCheck = false`
(the full test suite runs through `cargo test --no-fail-fast --offline`; the
package avoids recompiling every test binary in the Nix sandbox). At the 7.2.0
release commit (2026-12-30, product code matching `d459e9a`, versions/docs
changed) the full gate recorded 1843 passed, 0 failed, 14 ignored (5 ignored
release benchmarks pass separately); `nix build .#default --no-link
--print-out-paths` produced `...-nod-7.2.0` (`bin/nod --version` reports
`nod 7.2.0`) and `.#checks.x86_64-linux.module-eval` passed. The 13 VM checks
and the `providers` check were not rerun at the 7.2.0 release commit, and a
single-process `nix flake check` was not run on `mob-nb-01` (it exceeds the
host's memory limits), so no full flake-check pass is claimed for 7.2.0. The
7.2.0 release adds the optional bounded `standalone_port_range` for one-shot
CLI serving endpoints (first free port ascending, actual endpoint ticket
propagated in-band, typed `StandalonePortsExhausted`; daemon keeps its fixed
port and never falls back; default unset preserves fixed-port behavior) and
closes the lazy one-shot CLI Iroh endpoint gracefully on exit. The 7.1.1
release commit (2026-12-30, product code matching `c3ce693`, versions/docs
changed) recorded 1818 passed, 0 failed, 14 ignored; `nix build .#default
--no-link --print-out-paths` produced `...-nod-7.1.1` (`bin/nod --version`
reports
`nod 7.1.1`) and `.#checks.x86_64-linux.module-eval` passed. The 13 VM checks
and the `providers` check were not rerun at the 7.1.1 release commit, and a
single-process `nix flake check` was not run on `mob-nb-01` (it exceeds the
host's memory limits), so no full flake-check pass is claimed for 7.1.1. The
7.1.1 patch binds lazy outbound Iroh client endpoints to an ephemeral port so
one-shot CLI remote operations (`nod sync status --all --drift`) no longer
collide with a local daemon's fixed serving port; serving runtimes still bind
the configured fixed port and now fail with an actionable typed address-in-use
error; `nod sync status` surfaces per-host reachability detail; and a missing
`git` executable maps to an actionable configuration error. The 7.1.0 release
commit (2026-12-30, product code matching `d385dfb`, versions/docs changed)
recorded 1807 passed, 0 failed, 14 ignored; `nix build .#default --no-link
--print-out-paths` produced `...-nod-7.1.0` (`bin/nod --version` reports
`nod 7.1.0`) and `.#checks.x86_64-linux.module-eval` passed. The 13 VM checks
and the `providers` check were not rerun at the 7.1.0 release commit, and a
single-process `nix flake check` was not run on `mob-nb-01` (it exceeds the
host's memory limits), so no full flake-check pass is claimed for 7.1.0. The
7.1.0 release includes the shared-connection node-protocol accept-loop fix
(active streams in both directions keep idle accounting alive for long remote
operations such as large `store.pull` transfers) and availability-aware fleet
verification with late intermittent-host catch-up, where `nod.availability`
defaults to `always-on`, intermittent absence is pending rather than blocking,
observed defects are never excused, and `gone_after_secs` is no longer a
verification waiver (ADR-090). The 7.0.0 release commit (2026-12-29, product
code matching `7a1114c`, versions/docs changed) recorded 1774 passed, 0 failed,
14 ignored; `nix build .#default --no-link
--print-out-paths` produced `...-nod-7.0.0` (`bin/nod --version` reports
`nod 7.0.0`). All 15 flake checks (`providers`, `module-eval` and 13 VMs) were
built and passed individually at `7a1114c`; `module-eval` and `providers` were
rebuilt and passed at the 7.0.0 release commit, while the 13 VM checks were
not rerun there. A single-process `nix flake check` was not run on `mob-nb-01`
(it exceeds the host's 10 GiB cap and was OOM-killed), so no full
single-process `nix flake check` pass is claimed for 7.0.0. The 7.0.0 release
is the breaking Integration + Provider protocol v2 release: `services.nod.integrations`
replaces `services.nod.providers`, `.nod.toml` and flake `nod` output use
`integrations`, provider protocol v2 uses `kinds` descriptors with strict
manifest/handshake checks and desired-state validation, integration state,
locks and plans are keyed by integration name (legacy `shared/providers/`
read/migrated), GitOps rollout/sync state is schema 3 with integration nodes
and verified-history `nod sync rollback`, and daemon integration workers run
concurrently up to `[integrations].max_parallel` with rollout coupling,
auto-rollback and `runsOn` single-writer placement (ADR-088/089). The 6.0.4
patch fixes the issues
surfaced by the real 6.0.3 rollout (ADR-087): `store.pull` forwards bounded
progress via `OperationProgress` and Iroh derives a default keepalive from the
idle timeout when unset (explicit override wins); SIGTERM/SIGINT performs a
bounded 5-second service shutdown that aborts an active activity without
marking a failed rollout/rollback while detached activation units continue;
`RuntimeDirectoryPreserve = "yes"` keeps `/run/nod` activation records/logs
and the lock file across daemon stop/restart; idempotent/resumed activation
runs fresh health probes with baseline None; and resumed rollouts settle
saved hosts already at target with fresh health, setting `last_verified_rev`
immediately once all always-on and present intermittent hosts are healthy
(absent intermittent hosts excused, ADR-090). The 6.0.3 release commit (2026-12-28)
recorded 1673 passed, 0 failed, 14 ignored, produced `...-nod-6.0.3` and
passed all 15 checks; the 6.0.3 patch reopens failed `store.pull` journal
records (inner pull service and outer `store.pull` capability journal) so the
same deterministic GitOps key can retry (including executor-local requests
with deterministic operation ids) while completed/cancelled/in-progress
semantics and fail-closed failed replay for other capabilities remain
(ADR-086). The 6.0.2 release commit (2026-12-28)
recorded 1667 passed, 0 failed, 14 ignored, produced `...-nod-6.0.2` and
passed all 15 checks; the 6.0.2 patch fixes store-path capacity-busy
retries/requeues, restart-safe activation/rollback with durable records and
lock ownership (ADR-085), interrupted capability journal recovery, remote
activation reconciliation and stale terminal rollout supersession. The 6.0.1
release commit (2026-12-28) recorded 1644 passed, 0 failed, 14 ignored,
produced `...-nod-6.0.1` and passed all 15 checks; the 6.0.1 patch ignores
optional local Nix DB deriver provenance in store-path local closure checks
while keeping NAR hash/size, reference and CA conflicts fail-closed. The 6.0.0
release commit (2026-12-27) recorded 1640 passed, 0 failed, 14 ignored,
produced `...-nod-6.0.0` and passed all 15 checks; the pre-release store-path
gate on code commit `bc721a0` recorded 1640 passed / 0 failed / 14 ignored
across 74 test-result sections, schema snapshots 2 passed, `nix build` output
`/nix/store/ainy71sj7nqq3cdkflbgws0jchi26nsy-nod-5.0.3`, and all 15
`nix flake check` checks passed in 10m42s (final evidence commit docs-only),
with earlier slice 9 and security/review follow-up evidence at `50391d6`,
`c1cbcf8` and `b42675c`, recorded in `docs/verification-matrix.md`.
`nix flake check` runs
the 19 checks: `providers`, `module-eval`, `device-image-plan` and the
deterministic offline `vm-daemon`, `vm-image-install`, `vm-enrollment`,
`vm-device-profile`, `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`,
`vm-gitops-distributed`, `vm-gitops-federation`, `vm-store-path`,
`vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
`vm-cache-build` and `vm-cache-fleet` VM tests
(`pkgs.testers.nixosTest`). The >8 GiB `vm-store-path-heavy` check is
optional/tagged under `legacyPackages.<system>.vm-store-path-heavy`, not in
the default gate. VM tests use loopback/local self-hosted relays only and
exercise systemd/state/identity, direct/local-relay Iroh fleet
deployment/rollback/lock, GitOps pool fan-out/fallback/source
provisioning/store-closure distribution, signed pull-permit delivery/policy/
offline retry/persisted rollout state, distributed graph campaigns across
builders with `RebuildVerify`/federation quotas, native store-path delta/
trust/GC/conflict/concurrency/failure flows, TLS fallback, coordinator/gateway
topology, cache HTTP/peer/build-through/rollout/fleet flows,
policy/approvals/audit and no-SSH package checks. S3-compatible storage is
covered by offline conformance/integration tests (no real cloud service).
Performance baseline methodology and numbers live in
`docs/performance/iroh-baseline.md`, `docs/performance/cache-benchmark.md`,
`docs/performance/store-path-benchmark.md` and
`docs/performance/distributed-build-benchmark.md` (plus the D0 spike
`docs/performance/distributed-build-d0-spike.md`); verification matrix
coverage and deferrals are tracked in `docs/verification-matrix.md`.
CppNix is not live-tested (Lix 2.95.4 is tested; JSON shapes for newer Nix are
handled), and distributed graph builds still require `[artifacts]` enabled for
graph documents/opaque adapter content while closures need neither artifacts
nor cache.

## Architecture

Hexagonal architecture in workspace crates:

- `crates/nod-domain`: pure entities, value objects, state machines, policy/trust/authority/artifact/build-graph/plan/lease/campaign/builder state models and port traits; no I/O.
- `crates/nod-application`: use cases, typed operations, capability catalog, build plan/campaign coordinator/builder worker/protocol handlers, GitOps distributed integration, governance, remote security, audit forwarding and execution routing.
- `crates/nod-infrastructure`: Nix (including the build graph planner/executor/verifier), deployment, control, state (campaign/builder state and locks), provider, identity, artifact/remote build transfer, Iroh/TLS/transport and health adapters.
- `crates/nod-protocol`: transport-neutral framing, handshake, messages, semantics and JSON schemas.
- `crates/nod-node`: node runtime/daemon, local capabilities, control socket, event journal and transports.
- `crates/nod-engine`: composition root wiring (`wiring.rs`).
- `crates/nod-coordinator`: coordinator worker library, audit/desired-state/lease handling and in-repo Iroh/TLS test harness.
- `crates/nod-testkit`: transport conformance suite, loopback TLS test gateway and Iroh fixtures.
- `src/`: single user-facing `nod` binary (CLI, MCP adapter, TUI, config options).

## Documentation

- [Changelog](CHANGELOG.md) — release history and migration notes (including the 6.0.0 store-path breaking changes, 6.0.1/6.0.2/6.0.3/6.0.4 fixes, the 7.0.0 integration/provider protocol v2 breaking changes, the 7.1.0 availability-aware verification/transport fixes, the 7.1.1 CLI/port/diagnostics fixes and the 7.2.0 standalone serving port range/in-band tickets)
- [Agent guide](docs/agent-guide.md) — operating contract embedded as `nod://guide`
- [Nix configuration layer](docs/spec/nix-configuration-layer.spec.md) and [ADR-095](docs/adr/095-intent-compiled-configuration-overlays.md) — typed intent data, a vendored Nix loader and one explicit anchor (or overlay repository), paired base/candidate evaluation proof, derived ownership and hand-written Nix as a first-class input channel; supersedes ADR-094's in-place writing model while retaining the check/evidence direction. ADR-095 revision 2 accepted with CFG-1 conditions (2026-12-31); CFG-1 spike complete; **CFG-2 read-only `config_check`/`config_explain`, CFG-3 greenfield intent compiler (`device-container` template, loader v1, `config_propose`, `config_check --full`, `vm-config-intents`), CFG-4a existing-repository intent compiler (`config_init`/verify, coverage, propose evidence/undo, local `config_commit`/undo, `config_freeze`/`config_export`, `checks.intent-existing-repo`) CFG-4b intent schema v2/loader v2 (`exclude-module`, snapshot `remove`/`freeze`, stored selectors with `refresh`, package values, `init --upgrade`, `checks.intent-loader-v2`, `checks.intent-existing-repo-v2`), CFG-4c hand boundary/rollout/apply gate, CFG-4d repo-own option preference/in-scope brings, CFG-5a Policy v2 config-write/commit-audit and CFG-5b-1 apply-side Policy v2/apply-audit slices implemented off by default**; CFG-5b-2/5c+ pending
- [Device images and profiles](docs/spec/device-images-and-profiles.spec.md), [ADR-096](docs/adr/096-self-installing-device-image.md), [ADR-097](docs/adr/097-device-profile-module.md), [ADR-098](docs/adr/098-device-local-health-rollback-and-readable-errors.md) and [ADR-099](docs/adr/099-device-base-and-runtime-update-path.md) — self-installing device image layout v1 (`nod.deviceImage`, M2.1) on `x86_64-linux` UEFI with raw/qcow2 outputs, offline installer, public-only trust manifest and VM proof; remote enrollment M2.2; device-profile module (`nod.deviceProfile`, M2.3/ADR-097) mapping a digest-pinned container image plus environment/ports/volumes/restart/health settings to a Podman-backed NixOS system with opt-in archive mode, runtime credentials and offline VM proof; M2.4 health contract (`nod-health/v1`), settle window, automatic device-local rollback with durable state/quarantine/findings, readable setting-named evaluation errors with raw `--json` detail, offline intermittent-device catch-up and `vm-device-health-rollback` VM proof; phase 4 base/runtime update path (`nod.bootAssessment`, DEC-4/ADR-099): one signed NixOS closure update unit, boot counting/check/recover fallback, bootspec pending-reboot reporting, opt-in auto reboot, layout pre-check, binding compatibility promise and `vm-base-update` VM proof; no private keys/tokens, Disko, ARM/SD, ISO replacement, Docker/rootless/compose, generated forms/UI or existing-repository overlays beyond the off-by-default CFG-4a/CFG-4b existing-repository intent compiler slices (CFG-5; the off-by-default CFG-3 `device-container` template and intent compiler cover greenfield hand-written `nod.deviceProfile`) or reproducibility claim
- [Device base and runtime update operations guide](docs/operations/upgrade-path.md) — single-closure updates, boot assessment and fallback, compatibility promise, state/layout rules, recovery ladder and residual risks
- [Customer-held deployment authority spec](docs/spec/customer-held-deployment-authority.spec.md), [ADR-091](docs/adr/091-customer-held-deployment-authorization.md) and [ADR-100](docs/adr/100-trusted-builder-operation-and-build-location.md) — opt-in customer-signed release authorization over coordinator-scheduled pull permits, closed remote paths, offline local rollback, local signing CLI and compromised-coordinator VM proof (unreleased); trusted-builder operation and build location (DEC-3, ADR-100): customer-owned builder/CI default, one dedicated single-customer builder per pilot when none, operated binary cache allowed without replacing builder trust, no shared multi-tenant build farm (Phase 2 deferred with trigger), statement contract/wire/schema unchanged; signing GUI/hosted UI remain open
- [Architecture overview](docs/architecture/overview.md) and [roadmap](docs/architecture/roadmap.md)
- [Implementation roadmap](docs/architecture/implementation-roadmap.md) — living ordered backlog of open work, dependencies, acceptance and decision blockers
- [Product plan](docs/architecture/product-plan.md) — proposed planning only (not implemented): direction, first demo, gap analysis and proposed direction specs
- [User journeys](docs/architecture/user-journeys.md) — proposed planning only (not implemented): from one machine to an enterprise fleet
- [Business plan](docs/architecture/business-plan.md) — proposed planning only: target customers, revenue, grants and first steps
- [Nix augmentation architecture and planning](docs/architecture/nix-augmentation.md) — proposed planning only (not implemented): vision and proposed direction specs
- [Core store-path distribution operations guide](docs/operations/store-distribution.md) and [spec](docs/spec/store-path-distribution.spec.md)
- [Self-hosted cache operations guide](docs/operations/cache.md)
- [Cache comparison and limits](docs/architecture/cache-positioning.md)
- [Configuration and contract reference](docs/reference/configuration.md)
- [GitOps 2.0 model and plan spec](docs/spec/gitops-v2-model-and-plan.spec.md), [builder placement/distribution](docs/spec/gitops-builder-placement-and-distribution.spec.md), [rollout state/authority](docs/spec/gitops-rollout-state-and-authority.spec.md) and [pull permits](docs/spec/gitops-pull-permits.spec.md)
- [Distributed build spec](docs/spec/distributed-build-core.spec.md), [adapter contract](docs/spec/build-system-adapter-contract.spec.md), [GitOps integration](docs/spec/gitops-distributed-build.spec.md), [RebuildVerify](docs/spec/build-rebuild-verification.spec.md) and [federation/shared builders](docs/spec/build-federation-and-shared-builders.spec.md)
- [Store-path benchmark](docs/performance/store-path-benchmark.md), [distributed build D0 spike](docs/performance/distributed-build-d0-spike.md) and [D4 benchmark baseline](docs/performance/distributed-build-benchmark.md)
- [Verification matrix](docs/verification-matrix.md)
- [Iroh performance baseline](docs/performance/iroh-baseline.md) and [cache benchmark baseline](docs/performance/cache-benchmark.md)
- [ADRs](docs/adr/) (historical records; SSH/agentless entries are annotated as superseded; store-path ADR-084, amended cache/GitOps/build ADRs 053/063/064/066–068/070/072–083, accepted ADR-091/092/095/096/097/098/099/100 and superseded configuration-layer ADR-094 writing model) and [specifications](docs/spec/)
- [Provider authoring](docs/provider-authoring.md)

## License

Dual-licensed under MIT or Apache-2.0 at your option.
