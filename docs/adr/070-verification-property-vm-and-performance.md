# ADR-070: Verification, Property Tests, VM Matrix and Known Deferrals

- **Status:** Accepted — **amended by ADR-084 (Store-Path Distribution)**
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-057 (real NixOS VM verification — historical SSH-era matrix)
- **Related:** ADR-064 (protocol/identity), ADR-065 (Iroh transport), ADR-066 (artifacts), ADR-068 (remote security), [verification-matrix.md](../verification-matrix.md), [docs/performance/iroh-baseline.md](../performance/iroh-baseline.md), [nixos-vm-verification.spec.md](../spec/nixos-vm-verification.spec.md)

> **Amended 2026-12-27 (ADR-084):** the store-path suite adds
> `vm-store-path` (four VMs, cache/artifacts disabled), store-path domain/
> application/infrastructure/failure-injection/real-Iroh tests and the shared
> `store-path-v1` protocol, so `nix flake check` now has 15 checks
> (`vm-store-path` added); the optional >8 GiB `vm-store-path-heavy` check is
> under `legacyPackages.<system>` and not in the default gate. The real-Iroh
> release baseline is `docs/performance/store-path-benchmark.md` (historical
> per-stream-export measurements predate the shared per-path export cache).
> The prior VM/gate note below (14 checks, 1462 tests at 796e195) is
> historical; see `verification-matrix.md` for slice-9, security/review
> follow-up (`50391d6`/`c1cbcf8`/`b42675c`) evidence and the final post-doc
> gate on `bc721a0` (1640 workspace tests passed / 0 failed / 14 ignored,
> schema snapshots 2 passed, `nix build` produced
> `/nix/store/ainy71sj7nqq3cdkflbgws0jchi26nsy-nod-5.0.3`, and all 15
> `nix flake check` checks passed in 10m42s). The final evidence commit after
> that gate is docs-only.
>
> **Amended 2026-12-25 (ADRs 072–083):** the current gate uses
> `cargo clippy --all-targets --offline -- -D warnings`,
> `cargo test --no-fail-fast --offline`, `nix build .#default --no-link
> --print-out-paths` (package has `doCheck = false`; full suite runs via Cargo)
> and `nix flake check`, which at that point ran 14 checks adding
> `vm-gitops-distributed` and `vm-gitops-federation` plus the cache/tree checks.
> Distributed build
> tests and the D4 benchmark baseline (ADR-080–083) are mapped in
> [verification-matrix.md](../verification-matrix.md); the latest recorded
> full gate at baseline `796e195` passed 1462 tests, 0 failed, 13 ignored
> (including enforced campaign-retention pruning tests).

## Context

The Iroh migration replaced the SSH transport/execution path and added a node
protocol, identity lifecycle, artifacts/`iroh-blobs`, coordinator worker,
remote security and a TLS fallback. Verification had to move with it: property
invariant tests for pure protocol/state machines, artifact integration tests
against real Nix stores, multi-node coordinator tests over loopback Iroh, real
NixOS VM checks for daemon/fleet/artifacts, and reproducible performance
measurements. The repository has no cargo-fuzz workspace, no public relay
access in tests and no production gateway/SaaS service; those limits must be
explicit rather than implied.

## Decision

### 1. Test surfaces

- **Property/deterministic invariants**:
  `nod-protocol/tests/property_invariants.rs` covers generated envelope
  round trips/rejection, version/feature negotiation monotonicity/bounds,
  safe-cancellation state machine (critical sections defer) and in-flight
  limiter bounds; `nod-domain/tests/property_state_machines.rs` covers
  operation journal retention/duplicates, audit outbox batching/acks/partial
  acks/tamper/backpressure, replay guards/consumed grants bounds, artifact
  manifest/chunk canonical/round-trip/tamper rejection, signed
  requests/grants/approvals tamper/expiry, revocation lists and policy
  conjunction; `nod-infrastructure/tests/property_source_bundle.rs` covers
  verified Git bundle/snapshot import and wrong-commit/dirty-destination
  refusal.
- **Transport conformance**: one suite passes over in-process, UDS, Iroh
  direct loopback, Iroh local self-hosted relay and TLS fallback; Iroh tests
  cover connection reuse/reconnect, connection/stream limits, invalid/closed/
  unreachable error mapping, idle timeout, local relay outage events/
  fail-closed and relay failover.
- **Store-path/artifacts**: core store-path tests (unit/property/integration/
  failure-injection/real-Iroh) cover path manifests/closure digests, strict
  CA syntax/derivation/NAR-hash/content-proof validation, trust/revocation/
  source identity lifecycle, deterministic SCC/delta pulls, conflicts,
  GC/staging/quota and non-destructive cross-process cleanup, dual-filesystem
  disk preflight, spool/plan metadata bounds, bounded parallel paths/chunks,
  shared serving export cache, stream timeouts/connection recovery,
  resume/corruption/fallback, byte-oriented strict NAR validation, idempotency
  and daemon-routed CLI serve/pull (`tests/store_path_cli.rs`); generic
  artifact tests cover opaque chunk transfer over `iroh-blobs`, serving
  default-deny/resume, HTTP source, disk preflight and opaque manifests (no
  Nix semantics).
- **Coordinator/multi-node**: 2–3 node + coordinator integration tests over
  Iroh cover presence/heartbeat, desired-state offline queue and restart with
  new endpoint, reconnect, fleet capability routing, lease conflict/stale
  epoch/revocation/default-deny/tenant isolation/audit and
  customer-gateway `coordinate.apply` topology; TLS fallback path and
  artifact/secret test ports are exercised.
- **Remote security**: policy/approval/audit/revocation unit and property
  tests; `application/remote_security.rs` tests; VM daemon policy/approvals/
  agent auth/audit verification; coordinator revocation/tenant tests.
- **VM checks** (`pkgs.testers.nixosTest`, offline/loopback/local relay):
  `providers`; `module-eval` (unit flags, permissions, generated `node.toml`
  with transport/store/artifacts/cache/audit forwarding/relay TLS roots,
  GitOps/provider config and runtime-only/default assertions, defaults);
  `vm-store-path` (four-VM core store-path distribution: cold/delta, trust/
  revocation, GC/restart/resume, corrupt source fallback, conflict, tiny
  artifact-limit scale proof, concurrent pulls, strict config);
  `vm-daemon`
  (systemd unit/socket/state modes, node key 0600, ready direct-only Iroh
  transport, no `openssh` in closure, TLS fallback harness, event
  journal/follow, control operations, reader/agent auth, cross-user approvals,
  provider reconcile, signed audit verification and CLI audit); `vm-fleet`
  (direct Iroh switch/rollback with fake closure, target lock `host.busy`,
  local manual-TLS `iroh-relay` restart forcing relay traffic and repeat
  switch, coordinator harness desired-state authority against real target
  daemon); `vm-gitops-build` (pool fan-out/fallback/source provisioning/direct
  store-closure distribution/trust refusal); `vm-gitops-pull` (signed permit
  delivery/policy denial/offline retry/store-closure pull/activation/health/
  persisted state); `vm-artifacts` (real Nix store closure transfer over
  direct Iroh store-path-v1, signature verification, GC root, idempotent
  replay, cache/artifacts disabled); and the I10
  `vm-cache*` checks (cache HTTP/peer/build-through/rollout/fleet).
- **No SSH/no TCP audit**: `ssh://`/`git+ssh://` store URIs and legacy config
  fields rejected; package closure checked for `openssh` in VM; no SSH
  adapter or inbound TCP listener.

### 2. Quality gate

The documented gate is:

```bash
nix develop -c cargo fmt --all -- --check
nix develop -c cargo clippy --all-targets -- -D warnings
nix develop -c cargo test --no-fail-fast
nix build .#default --no-link
nix flake check
```

`nix flake check` runs `providers`, `module-eval`, `vm-daemon`, `vm-fleet`,
`vm-gitops-build`, `vm-gitops-pull`, `vm-gitops-distributed`,
`vm-gitops-federation`, `vm-store-path`, `vm-artifacts`, `vm-cache`,
`vm-cache-peer`, `vm-cache-rollout`, `vm-cache-build` and `vm-cache-fleet` on
a KVM-capable Linux host. Schema snapshots under `docs/reference/schemas/`
(both the main and protocol suites) are regenerated with
`UPDATE_SCHEMAS=1 cargo test --test schema_snapshots` whenever contract DTOs
change.

### 3. Performance baselines

Ignored release tests (`cargo test --release ... --ignored --nocapture`)
print `PERF_BASELINE`/`PERF_BLOB` JSON lines; methodology and measured numbers
live in `docs/performance/iroh-baseline.md`. Measured on `hom-wrk-01`
(`develop` at `043c66e`, Rust 1.97.1, release profile, loopback direct Iroh,
no public relays): transport round-trip mean 60.8 µs, 64 MiB stream 587.1
MiB/s, 16×16 concurrent stream rounds 2.95 ms, coordinator capability mean
728.2 µs, 32 concurrent coordinator ops 6.36 ms, 1024-record signed audit
batch 72.1 ms, policy evaluation 104.0 ns/call, 16 MiB blob 272.5 MiB/s with
RSS deltas recorded. These are reproducible loopback baselines, not WAN/relay
benchmarks; normal `cargo test` does not run them.

### 4. Explicit gaps and deferrals

Documented in `docs/verification-matrix.md`:

- Per-tenant quotas/rate limits are deferred to the future SaaS control
  plane; current connection/stream limits, per-peer in-flight limits, bounded
  audit outbox and bounded queues remain enforced.
- No cargo-fuzz workspace; deterministic bounded property tests replace it
  and a future `fuzz/` can reuse the entry points.
- Public relay/WAN benchmarks are not run; tests use loopback/local relays
  only.
- Production TLS gateway/SaaS gateway deployment is not implemented; TLS
  fallback and coordinator/gateway checks use the in-repo `nod-test-harness`.
- OS-level network-change, NAT rebinding/CGNAT and IPv6-only behavior need
  host/VM network harnesses; loopback reconnect/relay outage/failover are
  covered.
- `vm-artifacts`/`vm-store-path` use real Nix stores over Iroh and do not fill
  a VM disk; VM configs set `[store.staging].min_free_bytes = 0` so small test
  disks do not trip the production 1 GiB reserve, while the default and
  dual-filesystem preflight are covered by config/unit tests. Disk-full and
  large transfer/resume are integration tests, with the optional manual
  >8 GiB `vm-store-path-heavy` check available.
- Long-running soak/leak testing is not part of the normal gate; ignored
  performance harnesses can be repeated.
- Cache tiers/peer caching (I10) are implemented (ADR-072–074): cache engine
  and opt-in HTTP frontend, Tier 0/1/1b/2 peer serving, rollout seeding and
  prefetch, build-through, signing-key lifecycle, optional S3-compatible
  storage, scrub/repair, failure-injection/property/fuzz tests, cache VM
  checks (`vm-cache*`) and ignored benchmarks. Deferred cache items are listed
  in `docs/verification-matrix.md` and `docs/architecture/cache-positioning.md`
  (no TLS termination in core, no xz/bzip2, no multi-writer S3 coordination,
  no cargo-fuzz/soak workspace, no public discovery/WAN/real-cloud S3 tests).

## Consequences

- Protocol, identity, artifacts, security and coordinator behavior have
  deterministic reproducible coverage without external network or SSH.
- Real systemd, socket permissions, identity key permissions, Nix store
  export/import and Iroh direct/local-relay paths are proven on NixOS VMs.
- Known gaps and deferrals are explicit, reviewable and linked to the matrix
  rather than hidden behind broad claims.
- The quality gate can be reproduced locally/in CI with Nix.

## Rejected alternatives

- **Keep SSH-era VM tests** — they exercised removed transports and would not
  verify the Iroh node protocol/artifacts/coordinator; replaced by the current
  VM matrix.
- **Rely on public relays or internet in tests** — non-deterministic, privacy
  and availability hazards; loopback/local relay fixtures are used.
- **Only mocks** — cannot catch systemd unit/permission/key-file/Nix-store/
  socket/transport regressions; real VM checks remain required.
- **Add fuzzing infrastructure immediately** — no cargo-fuzz workspace exists
  and deterministic property tests already cover the state machines; future
  fuzz targets are an explicit deferral.
- **Report WAN performance from loopback measurements** — misleading; the
  baseline is labeled loopback-only and relay/WAN throughput remains measured
  functionally only.

## Implementation

`crates/nod-protocol/tests/`, `crates/nod-domain/tests/`,
`crates/nod-infrastructure/tests/`, `crates/nod-testkit/tests/`,
`crates/nod-coordinator/tests/`, `tests/nixos/*.nix`, `tests/*.rs`,
`docs/verification-matrix.md`, `docs/performance/iroh-baseline.md` and
`flake.nix` checks. See [nixos-vm-verification.spec.md](../spec/nixos-vm-verification.spec.md)
and [docs/verification-matrix.md](../verification-matrix.md).
