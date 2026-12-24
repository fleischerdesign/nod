# Changelog

All notable changes to `nod` are documented here. Releases are tagged `v4.x`;
`v4.0.0` is the first public tagged release.

## 4.0.0 — 2026-12-24

`nod` 4.0.0 is the first public release of the universal Nix orchestration and
deployment engine. `nod` (I1–I10) is complete as a single Rust binary and
workspace: it evaluates and builds NixOS closures through capability-routed
nodes, transfers content-addressed artifacts and cache closures over Iroh,
deploys and rolls back fleets under a target-side lock, serves a standard Nix
binary-cache frontend and an Iroh-native peer mesh, and exposes one typed
operation catalog to the CLI, MCP server and daemon control socket.

The major version reflects the completed move to an Iroh-only node transport,
SSH-free execution, removal of legacy config/role/state modes and the strict
no-backward-compatibility contract for the 4.x line.

### Highlights

- **Iroh-native node protocol and transport**: `nod-node/1` canonical framing,
  version/feature negotiation, replay-protected Ed25519 handshake, bounded
  streams/in-flight limits, safe cancellation and idempotency journal, carried
  over Iroh QUIC (`nod-iroh:v1` tickets, NodeId identity, direct/LAN paths,
  configured/self-hosted relays with TLS roots and failover) plus an optional
  outbound mTLS/HTTP2 TLS fallback gateway. No public discovery/DHT/mDNS, no
  SSH, and no inbound TCP listener except the opt-in HTTP cache frontend.
- **SSH-free capability-routed execution**: node capabilities (`exec.eval`,
  `exec.build`, `exec.activate`, `exec.rollback`, `exec.health`, `exec.probe`,
  `exec.status`, `exec.generations`, `exec.store`, `exec.events`, `store.*`,
  `git.sync`, `source.import`, `provider.run`, optional argv-only
  `exec.command`, and `coordinate.*`) are advertised, policy-checked and routed
  through one catalog. Evaluate-once build semantics resolve closures without
  building, deployments realize only the drift set per builder group, and
  explicit build placement follows `--builder` > `.nod.toml` `build_host` >
  flake `config.nod.build.buildHost` > target `exec.build` > local.
- **Fleet lifecycle and governance**: `switch`, `test`, `boot`, `build`, `plan`,
  `diff`, `drift`, `rollback`, canary/batch rollouts, DAG dependency waves,
  canary gates, maintenance windows and health verdicts, serialized on the
  target by `/run/nod/deploy.lock`. Ed25519 identity/enrollment/rotation/
  revocation, trust anchors and tenant/trust-domain binding, signed requests/
  delegation grants/approval assertions, single-use daemon-mediated approvals,
  policy composition (system + local + signed platform layers) with atomic
  fail-closed reload, per-agent credentials (`nod agent ...`, `agent:` actors,
  `NOD_AGENT_TOKEN`), signed Ed25519 SHA-256 hash-chained audit with head
  anchor, and bounded acknowledged audit forwarding (`[audit.forward]`).
- **Coordinator worker library and harness**: node registry/presence, offline
  desired-state queue, lease/conflict tracking, fleet capability routing,
  audit collection, artifact/secret test ports, persisted snapshots observed
  through `nod coordinator status|nodes|queue|leases`, and an in-repo
  Iroh/TLS harness for direct and customer-gateway topologies.
- **Open capability model and hexagonal workspace**: pure `nod-domain`,
  `nod-application`, `nod-infrastructure`, `nod-protocol`, `nod-node`,
  `nod-engine`, `nod-coordinator` and `nod-testkit` crates behind the single
  `nod` binary. Open validated taxonomies for capabilities, roles/labels/tags,
  secret backends, providers, formats, templates and artifact kinds/transports;
  generic provider protocol with JSON Schema settings validation and HTTP
  provider package outputs (`nod-provider-http`, `nod-provider-cloudflare`,
  `nod-provider-authentik`, `nod-provider-example` at 0.1.0).
- **Machine interface**: one catalog of 51 operations, one JSON envelope
  contract with deterministic exit codes 0–4 and committed JSON Schema
  snapshots; MCP exposes 50 tools (all except `capabilities_list`) and 23
  read-only tools under `--read-only`; resources `nod://guide` and
  `nod://capabilities`; streaming events/metrics; durable event journal and
  notification hook; optional TUI Daemon pane.
- **Artifacts and store**: canonical signed manifests, BLAKE3 content-addressed
  chunking, `iroh-blobs` transfer with bounded parallel pulls, resume after
  partial failure, Nix store export/import adapters, Nix-signature and closure
  verification, disk-space preflight, GC roots and explicit serving
  allowlists.
- **Self-hosted namespace cache and peer mesh (I10)**: FastCDC/BLAKE3 chunk
  store with embedded rebuildable redb index, canonical manifests and Nix
  narinfo, zstd/none variants, local sharded storage and optional
  S3-compatible object storage (conditional writes, ETag/size checks, retries,
  multipart, read-your-writes checks, typed errors), opt-in Nix-compatible
  HTTP binary-cache read/write frontend, trust/conflict/proof-of-possession
  policy, signing-key rotation/retirement/revocation, pins, closure-aware GC,
  export/delete/index rebuild. Peer tiers: Tier 0 on-demand local-store serving
  under temporary GC-root leases (zero persistent copies), bounded Tier 1
  staging, optional bounded evictable Tier 1b peer cache (no pins), and
  retained Tier 2 cache nodes. Includes explicit peer grants, namespace
  scoping, source selection with fallback/quarantine, coordinator/configured
  TTL availability hints, earlier-wave/previous-generation seeding, explicit
  `cache prefetch`/`cache fetch`, policy-gated `exec.build` build-through with
  trusted builders, failure-injection/property/model/fuzz tests,
  non-destructive `cache scrub`, approval-gated `cache repair` with periodic
  daemon scrub, and cache/HTTP-vs-native/Iroh benchmarks.

### Breaking changes and migration

There are no compatibility shims, migration commands or legacy aliases in
4.x; deployments using earlier pre-release/private configurations must rewrite
them to the current strict schemas and state layout.

- **SSH transport removed**: there is no SSH deployer/health/store adapter,
  remote shell, `nod ssh`/`nod repl`, `nix copy --to ssh://`, `ssh://` or
  `git+ssh://` store URI, or `nod bootstrap`/`nixos-anywhere`/`disko`
  provisioning path. Remote communication is the nod node protocol over Iroh
  with an optional outbound TLS gateway fallback; restore/bootstrap/enrollment
  material delivery remains external/out-of-band.
- **Legacy execution/config modes removed**: agentless/remote-script execution,
  fixed host-role enums, legacy snake_case/alias config fields and `nod.toml`
  project files are rejected. Project configuration is `.nod.toml` only; node
  configuration TOML and the generated NixOS module options are strict and
  unknown fields fail. Host `roles` are open string metadata presets only and
  grant no capabilities.
- **Single current state layout**: the root state directory uses one current
  layout (`0750` root, `private/` `0700`/`0600` files including approval store
  v3, `agents.json` v1 and signed audit files, `shared/` `2770`/`0660`). Legacy
  root-level state/approval files are rejected, not imported.
- **Build/evaluate semantics**: inspection resolves declared closures without
  building and deployment realizes only drift; batched `exec.build` request/
  response and evaluate-once routing expect compatible `nod` binary versions
  across deployment nodes. Plan coordinated upgrades rather than relying on
  cross-version compatibility shims.
- **HTTP cache listener**: the Nix binary-cache frontend (`[cache.http]`) is
  plain HTTP, disabled by default and the only opt-in inbound TCP listener;
  put it behind a TLS-terminating reverse proxy for remote use. Cache
  TLS/mTLS termination and xz/bzip2 codecs are not built in.
- **Reference documentation**: start with the [README Installation section](README.md#installation),
  [agent guide](docs/agent-guide.md), [configuration reference](docs/reference/configuration.md)
  and [cache operations guide](docs/operations/cache.md).

### Verification

Verified at the 4.0.0 release commit (2026-12-24) on Linux x86_64 with the Nix
development shell and optimized release package build:

- `nix develop -c cargo fmt --all -- --check` — passed.
- `nix develop -c cargo clippy --all-targets --offline -- -D warnings` — passed.
- `nix develop -c cargo test --no-fail-fast --offline` — **1251 passed, 0 failed, 8 ignored** manual/performance benchmarks.
- Both contract schema snapshot suites (`tests/schema_snapshots.rs` and
  `nod-protocol` `tests/schema_snapshots.rs`) — passed against committed files.
- `nix build .#default --no-link --print-out-paths` — produced `...-nod-4.0.0`;
  `bin/nod --version` reports `nod 4.0.0`.
- `nix flake check` — all checks passed: `providers`, `module-eval`, and eight
  offline NixOS VM checks (`vm-daemon`, `vm-fleet`, `vm-artifacts`,
  `vm-cache`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build`,
  `vm-cache-fleet`).

The ignored release benchmark harnesses and recorded loopback baselines are
documented in [docs/performance/iroh-baseline.md](docs/performance/iroh-baseline.md)
and [docs/performance/cache-benchmark.md](docs/performance/cache-benchmark.md).
Verification coverage and explicit gaps are tracked in
[docs/verification-matrix.md](docs/verification-matrix.md).

### Known limits and deferrals

- **Cache transport/codecs**: no built-in cache TLS/mTLS termination (use a
  reverse proxy); compression supports `zstd` and `none` only (no xz/bzip2).
- **Storage semantics**: optional S3-compatible storage is conformance-tested
  against a deterministic offline S3 test server, not real cloud services. The
  namespace index is single-writer per namespace and rebuildable from stored
  objects; no multi-writer S3 coordination/linearizability is claimed.
- **Peer/discovery scope**: explicit peers/relays only; no public discovery,
  DHT or mDNS, no fleet-wide replication (only explicit prefetch/fetch/
  transfer), and no WAN/public-relay benchmarks in the gate.
- **Testing scope**: no cargo-fuzz workspace or long soak/leak campaign in the
  normal gate; deterministic property/model/fuzz harnesses and ignored manual
  benchmarks cover those entry points instead.
- **Operational scope**: TLS fallback and coordinator/gateway checks use the
  in-repo `nod-test-harness` loopback gateway, not a production gateway
  service; runtime installation, enrollment-token delivery and rescue of
  unreachable machines remain external operator workflows.
- **Product scope**: no hosted multi-tenant SaaS control plane (API/UI/OIDC/
  SSO/SCIM/RBAC, billing/quotas, hosted gateway/relay, hosted artifact/build
  service, secret vault, policy-signing service or databases) is included;
  core remains vendor- and SaaS-agnostic and exposes generic ports/worker
  libraries for future separate services.

### Installation

See [README.md](README.md#installation) for `nix run`, `nix profile install`,
`nix build`, the flake input/NixOS module snippet and separate provider package
outputs. Releases are tagged `v4.x` and published from the
`fleischerdesign/nod` repository.
