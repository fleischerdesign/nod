# nod — Real NixOS VM Verification Specification

> Current verification matrix for the flake checks `providers`, `module-eval`,
> `vm-daemon`, `vm-fleet`, `vm-gitops-build`, `vm-gitops-pull`,
> `vm-gitops-distributed`, `vm-gitops-federation`, `vm-store-path`,
> `vm-artifacts`, `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`,
> `vm-cache-build` and `vm-cache-fleet` (15 checks). The optional >8 GiB
> `vm-store-path-heavy` check is exposed under
> `legacyPackages.<system>.vm-store-path-heavy` (two VMs, 64 GiB VM disks) and
> is deliberately not part of the default `nix flake check` gate. VM checks use
> `pkgs.testers.nixosTest`, are deterministic/offline, and use loopback or a
> local self-hosted relay only; no public relays, SSH daemon or substituters.
> The default package builds with `doCheck = false`; the full Rust suite runs
> via `cargo test --no-fail-fast --offline` and the detailed gate/recorded
> counts are in [verification-matrix.md](../verification-matrix.md).
> Store-path distribution contracts live in
> [store-path-distribution.spec.md](store-path-distribution.spec.md) (ADR-084);
> cache contract details live in
> [cache-engine-and-http.spec.md](cache-engine-and-http.spec.md),
> [cache-peer-serving-and-tiers.spec.md](cache-peer-serving-and-tiers.spec.md)
> and
> [cache-trust-build-through-and-keys.spec.md](cache-trust-build-through-and-keys.spec.md)
> (ADR-072–074). S3-compatible storage is verified by offline conformance/
> integration tests, not a VM or real cloud service.

## Flake checks

- `providers`: builds and checks the provider packages and manifests.
- `module-eval`: evaluates the NixOS module and asserts rendered `nod-daemon`
  unit flags (`--node-config /etc/nod/node.toml`, `--socket`, `--state-dir`,
  optional `--flake`/`--config`/`--policy`/`--event-notify`/extraArgs; no
  GitOps sync/selection flags or `--reconcile-integrations`), permissions,
  generated `node.toml` (including `transport.iroh`, `transport.tls_fallback`,
  core `[store]`/`[store.serve]`/`[store.trust]`/limits (including
  `max_closure_spool_bytes`/`max_plan_metadata_bytes` and aligned max_chunks)/
  transfer/staging/cleanup with no retired namespace/allowlist fields,
  generic-only `[artifacts]` with retired Nix fields absent, `cache` including
  storage/scrub options, `audit.forward`, relay TLS roots,
  `integrations.reconcile` and the complete `[gitops]`/build/pull rendering),
  runtime-only/pull/provider-loop configurations, builder-node
  `nod.node.build` mirror and appended
  `build.execute`/`store.serve`/`store.pull` capabilities (artifacts not
  required), distributed GitOps controller fixture, non-participating runtime
  node without build fields, `desired.gitops` capability append, and
  default/disabled/assertion cases (package, state-dir match, GitOps/provider
  flake or config paths, pull authority, identity/Iroh assertions for
  `store.pull`/target pulls/builders/`build.execute` nodes, build adapters/
  store serving, distributed requires build, verification requires
  distributed).
- `vm-daemon`: boots one NixOS VM with systemd and the module. It verifies the
  service user/group, socket mode 0660, private/shared state modes, node key
  generation with 0600, a ready direct-only Iroh transport, no `openssh`
  dependency in the `nod` closure, the loopback TLS fallback path through the
  test harness, event journal/follow, trigger/pause/resume/reload/SIGHUP/drain,
  reader/agent authorization, approvals, audit chain verification and CLI-only
  audit entries.
- `vm-fleet`: boots control and target VMs. It verifies direct-Iroh fleet
  switch/rollback with a fake closure, the target-side deployment lock
  (`host.busy`), then restarts both endpoints over a local manual-TLS
  `iroh-relay` (loopback-bound direct addresses make the relay mandatory) and
  repeats a fleet switch. It finally runs the coordinator/customer-gateway
  harness against the real target daemon and verifies the target's persisted
  desired-state authority revision.
- `vm-gitops-build`: boots a controller and two runtime-only builders plus two
  runtime-only targets over direct Iroh. It verifies deterministic pool plan
  output (`build_groups`, ordered candidates, direct `builder_store`
  store-closure distribution and plan hash), pinned source provisioning to
  builders through core store serving (`store.serve`/`store.pull`), real
  batched `exec.build` fan-out with one closure per builder, direct target
  `store.pull` distribution and activation, fallback of only the failed target
  to the next builder when the primary builder is stopped, and typed
  pre-activation refusal when store trust is removed; artifacts and cache are
  disabled. Wrong-output and malformed-closure verification are covered by the
  mock executor tests in `nod-application`.
- `vm-gitops-pull`: boots a controller CLI node and a runtime-only target over
  direct Iroh. It verifies signed `gitops-permit-v2` delivery (store closure
  digest + store sources), target policy denial before activation, offline
  target failure without silent success and retry on a later run with a newer
  authority epoch and monotonic permit sequence, store-closure transfer and
  verification through the controller's core store-path serving, local
  activation under the target deployment lock, health polling, persisted
  rollout and target pull-permit state (schema version 2), and target daemon
  status/worker snapshot; cache and artifacts are disabled.
- `vm-gitops-distributed`: boots a GitOps controller daemon, two distributed
  builders (`build.execute`, `store.serve`), a capability target and a
  pull-permit target over direct-only Iroh. It verifies a daemon-managed
  distributed campaign with real Nix DAG fan-out across both builders,
  generic artifact graph transport (small `[artifacts].max_blob_bytes` only for
  graph documents) plus core store-path input/output/closure transfer, G2/G3
  capability and pull-permit distribution/rollout, offline builder failover,
  controller restart/resume of an incomplete persisted campaign, explicit-
  opt-in real Nix `RebuildVerify` mismatch refusal without activation,
  deterministic `auto` fallback preview with typed `required` refusal, and
  policy denial without activation.
- `vm-gitops-federation`: boots two independent GitOps controller daemons and
  one shared distributed builder with explicit per-coordinator grants and
  two global slots plus two capability targets; both real Nix campaigns
  complete and roll out while quota rejections/no double booking are observed
  in builder metrics and state. `[artifacts]` is enabled only for graph
  documents with a 16 KiB blob cap; native closures use core store-path
  distribution with cache/artifacts not required for closure transfer.
- `vm-store-path`: boots four VMs (source/controller, builder, peer and target)
  over direct-only Iroh with cache and artifacts disabled (apart from an
  explicit tiny `[artifacts].max_blob_bytes` scale proof). It verifies cold and
  near-seeded delta pulls with source/destination byte metrics, signed closure/
  manifest trust and revocation denials, source offline/restart resume, source
  GC fallback to a trusted earlier-wave peer, corrupt-source failover, target
  daemon restart, path conflict, >1 KiB closure under a 1 KiB artifact limit,
  concurrent pulls, partly-GC'd rollback closure, target GC during pull and
  strict config rejection. Small VM disks set
  `[store.staging].min_free_bytes = 0` in test configs so the production 1 GiB
  free-space reserve does not reject fixture transfers; the default and
  dual-filesystem preflight are covered by config/unit tests.
- `vm-cache`: boots cache, builder and target VMs with separate Nix store roots.
  The cache VM runs `nod daemon` with the opt-in HTTP binary-cache listener,
  mapped `[cache]` config, server Nix signing key, hashed basic/bearer auth and
  the sharded chunk store + redb index. The builder pushes signed closures via
  stock `nix copy --to` (zstd/none); the target substitutes via `nix copy
  --from` and `nix build --substituters` with `trusted-public-keys`, proving
  local realization is blocked (builder marker absent). It also checks
  HEAD/Range/404/401/403/409 errors, staging/tmp cleanup, permissions, and CLI
  status/verify/pin/unpin/gc dry-run/push against the same store.
- `vm-cache-peer`: boots source, peer and target VMs over direct Iroh and
  verifies real `/nix/store` Tier 0 serving with GC-root lease/GC safety and
  zero persistent duplication, Tier 1 staging cleanup, corrupt Tier 2 peer
  rejection with explicit upstream HTTP fallback, default-deny peer grants,
  stock HTTP frontend coexistence and persisted peer metrics/CLI.
- `vm-cache-rollout`: boots canary, cache, Tier 2 and target VMs over direct
  Iroh and verifies coordinator-snapshot presence hints drive earlier-wave
  Tier 0 preference for wave-2 targets and previous-generation rollback Tier 0
  then Tier 2 fallback after `nix-store --gc`; optional hard-quota Tier 1b
  `cache.peer` prefetch serves without importing on the cache node, eviction
  under quota falls back to Tier 2, oversize admission fails closed, no pins
  or duplicate storage appear, and the stock opt-in HTTP frontend remains
  unaffected.
- `vm-cache-build`: boots builder, cache and target VMs over direct Iroh and
  verifies policy-gated build-through via a trusted builder `exec.build`
  capability, Tier 2 ingest/serve without importing on the cache node, stock
  HTTP signature verification and untrusted-builder refusal.
- `vm-cache-fleet`: boots builder, cache, target and relay VMs over direct Iroh
  plus a local manual-TLS relay. It verifies prefetch into the cache store,
  policy-gated build-through of an unbuilt derivation, signed manifests and
  stock `nix copy --from` over HTTP, pins and closure-aware GC, direct
  reconnect fetch, offline cache fallback to the builder Tier 0 source, a
  relay-only fetch with loopback-bound endpoints, and cleanup of staging/tmp
  state.
- `vm-artifacts`: boots source and target VMs with separate Nix store roots and
  verifies real two-VM core store-path transfer over direct-only Iroh
  (`store-path-v1`), signed Nix key verification, GC root creation, idempotent
  replay and cache/artifacts-disabled assertions. Generic `iroh-blobs`
  artifact transfer remains covered by integration/property tests and the
  small graph-document cap in the distributed/federation VMs.
- `legacyPackages.<system>.vm-store-path-heavy` (optional, not a flake check):
  boots source and target VMs with 64 GiB disks and transfers a >8 GiB sparse
  store path over direct-only Iroh under a tiny `[artifacts]` blob cap,
  verifying import, GC root and `nix-store --verify-path`.

## Deliberate VM limits

- Full multi-node SaaS control-plane deployment, public relay infrastructure,
  hosted artifact/build services and per-tenant quotas are out of scope.
- TLS fallback and coordinator/gateway VM checks use the in-repo test harness
  (`nod-test-harness`) rather than a production gateway service.
- Canary promotion gates, full `nod sync` cycles and 8 MiB journal rotation
  remain covered by in-process tests; cursor expiry uses an unknown cursor.
  `vm-gitops-build` and `vm-gitops-pull` cover real plan/build/distribution and
  permit-target paths over Iroh without a full Git remote sync cycle.
  `vm-gitops-distributed` and `vm-gitops-federation` cover real Nix
  distributed graph campaigns/verification/federation over direct-only Iroh;
  they do not cover public relays/WAN, CppNix CA/dynamic/impure fixtures, real
  cloud S3 or a production SaaS control plane. D4 hardening/crash/protocol/
  agnosticism and release benchmark coverage runs outside VMs
  (`build_hardening`, `build_hardening_properties`,
  `build_protocol_hardening`, `build_adapter_agnosticism`, `build_benchmark`).
- Store-path VM/transport limits: CppNix is not live-tested (Lix 2.95.4 is
  tested; JSON shape/format tests cover newer Nix formats); the >8 GiB heavy
  check is optional/tagged and excluded from the default gate; no public
  relay/WAN benchmarks; core serving shares a per-path export cache while the
  historical benchmark measured per-stream export before that cache (not
  re-run); no automatic source rebuild on a missing path; membership/manifest/
  SCC in-memory state and root-keyed publication ownership remain documented
  residual limits; `tests/store_path_cli.rs` covers daemon reload/daemon-routed
  serve/pull/replay/leaks/one-shot CLI mount but not live CLI Ctrl-C or MCP
  live-daemon routing.
- Cache TLS/mTLS termination is not in core (plain opt-in HTTP listener behind
  a reverse proxy); xz/bzip2 codecs, real cloud S3 services, public discovery/
  WAN relays and multi-writer S3 coordination are explicit deferrals.
