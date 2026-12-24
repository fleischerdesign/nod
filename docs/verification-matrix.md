# nod Verification Matrix and Coverage Gaps

This matrix maps the Iroh design verification matrix and edge-case checklist to
the tests and checks in the repository. Commands are run from the repository
root in the Nix dev shell unless noted.

## Matrix coverage

| Area | Coverage | Where |
|---|---|---|
| Protocol codec/framing/version skew/malformed/oversized | Deterministic property tests over generated envelopes, truncation, trailing bytes, oversized length prefixes, unknown message tags and unsupported versions; unit codec tests | `crates/nod-protocol/tests/property_invariants.rs`, `crates/nod-protocol/src/codec.rs` tests |
| Capability negotiation, deadlines, cancellation, in-flight limits | Property tests for version/feature negotiation, safe cancellation critical sections, peer/capability limiter bounds; existing semantics tests | `crates/nod-protocol/tests/property_invariants.rs`, `crates/nod-protocol/src/semantics.rs` tests |
| Idempotency journal, replay/consumed grants, audit outbox, signed requests/grants/approvals, revocation, policy conjunction | Deterministic property tests for journal retention/duplicates, audit batching/partial acks/tamper/backpressure, replay/grant bounds, artifact manifests, signed request/grant/approval tamper/expiry, revocation and policy conjunction | `crates/nod-domain/tests/property_state_machines.rs` |
| Artifact manifest/chunk/NAR/Nix store | Manifest/chunk property tests, real Nix store export/import over `iroh-blobs`, large 2 MiB transfer with cancellation/resume, disk-full preflight, partial resume, signature/trust/path traversal/closure tests | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-infrastructure/tests/artifacts_integration.rs`, `crates/nod-application/src/artifacts.rs` tests |
| Cache engine (I10a) | FastCDC v1 determinism/min-max/reassembly/boundary shifts, BLAKE3 raw+encoded chunk verification, zstd/none compression, manifests/signing/Nix fingerprints/base32, redb index schema/atomic commit/rebuild/recreate, upload txn TTL cleanup, quota fail-closed, conflict reject/quarantine, proof-of-possession, closure completeness, import/export, closure-aware pin/lease/grace GC dry-run + commit-before-delete, corruption detect/verify, export/delete tombstones, shared-pool physical ref safety, storage permissions/temp cleanup, domain cache config validation | `crates/nod-domain/src/cache/*` tests, `crates/nod-infrastructure/src/cache/*` tests, `crates/nod-infrastructure/tests/cache_engine_integration.rs`, `crates/nod-application/src/operations/cache.rs` tests |
| Cache HTTP + Nix protocol (I10a) | Opt-in listener off by default; `/nix-cache-info`, narinfo exact fields/Compression explicit/Sigs/FileHash/NarHash/References/base names/unknown-deriver/CA; GET/HEAD/Range/206/416/404/405; PUT NAR staging then narinfo atomic commit with verification/signing/idempotency/conflict; interrupted PUT/oversize body/rate limit cleanup; netrc/basic, bearer and agent-token auth scoped by namespace/read policy; no admin surface; graceful shutdown; real Nix `nix copy --to/--from`, `nix build --substituters`, `nix store sign`, zstd/none, trusted keys, auth/errors/permissions/cleanup in VM | `crates/nod-infrastructure/tests/cache_http_integration.rs`, `tests/nixos/vm-cache.nix` |
| Cache CLI/catalog/config/module (I10a) | Catalog operations `cache_status/push/verify/gc/pin/unpin/export/delete/rebuild_index` schemas, policy/approval/audit/event hooks, MCP classification; `nod cache …` CLI and `store push` reconciliation; strict `[cache]` node config + NixOS module mirroring, schema snapshots, module-eval assertions | `crates/nod-application/src/catalog.rs`, `crates/nod-application/src/operations/cache.rs`, `src/commands/cache.rs`, `src/commands/cli_policy.rs`, `crates/nod-domain/src/node_config.rs`, `modules/nixos/default.nix`, `flake.nix`, `tests/cli_contract.rs`, `tests/mcp_server.rs`, `tests/schema_snapshots.rs` |
| Cache peer serving/staging/fetch (I10b1) | Tier 0 deterministic on-demand NAR export/chunking parity with upload scan, temporary GC-root lease lifecycle/crash cleanup/tamper refusal, zero persistent chunk duplication, explicit namespace grants/default-deny, rate/concurrency/export caps, bounded manifest metadata; Tier 1 hard quota/refcount/shared chunks/TTL/startup cleanup/purge-after-import/resume; multi-source fetch local-store skip, availability TTL/source selection, quarantine/backoff, corrupt/offline fallback, explicit upstream HTTP read-through, per-source manifest alignment, staging cleanup, metrics/events/audit; strict `[store.serve]`/`[cache.stage]`/`[cache.fetch]`/peer grant config + NixOS module mirroring, CLI `cache peers`/`cache fetch`, catalog/MCP/classification, schema snapshots | `crates/nod-domain/src/cache/peer.rs`, `crates/nod-domain/src/cache/config.rs`, `crates/nod-application/src/cache_peer/*`, `crates/nod-infrastructure/src/cache/{staging,upstream_http,peer_directory,iroh_peer,nix_export}.rs`, `crates/nod-infrastructure/src/node_protocol.rs`, `crates/nod-infrastructure/tests/cache_peer_integration.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `tests/nixos/vm-cache-peer.nix`, `flake.nix` |
| Cache rollout seeding + Tier 1b peer cache (I10b2) | TTL-bound availability records with fail-closed expiry/clock-skew clamping and offline/revocation purge; coordinator worker snapshot hints and hint port; earlier-wave Tier 0 preference with bounded per-peer chunks/concurrency, deterministic load demotion/fallback to Tier 1b/Tier 2/upstream, rollback previous-generation Tier 0 then Tier 2; Tier 1b hard quota, LRU/FIFO eviction, no pins, active-read-safe eviction, startup/crash/temp/corruption cleanup, shared 2770/0660 permissions, namespace isolation, export/delete/rebuild hooks; authorized prefetch (store/Tier 1b) policy/approval/audit/event/usage metering with zero import for Tier 1b; CLI `cache prefetch`/status/peers; catalog `cache_prefetch`, schemas, strict config + NixOS module mirroring/assertions | `crates/nod-domain/src/cache/{peer,config}.rs`, `crates/nod-domain/src/coordinator.rs`, `crates/nod-application/src/cache_peer/*`, `crates/nod-application/src/operations/cache.rs`, `crates/nod-coordinator/src/worker.rs`, `crates/nod-coordinator/tests/cache_availability.rs`, `crates/nod-infrastructure/src/cache/{peer_cache,availability,runtime,peer_directory}.rs`, `crates/nod-infrastructure/tests/cache_peer_integration.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `modules/nixos/default.nix`, `flake.nix` |
| Cache build-through + key lifecycle (I10c-1) | Policy-gated build-through config/allowlists/trusted builders (`exec.build` + `store.serve`) with bounded global/per-builder concurrency, rate limits, timeout, recursion/in-flight guard, negative cache TTL/size, disk preflight, zero-trust builder manifest/provenance/trust/revocation/closure/chunk/NAR verification, conflict guard, Tier 2 ingest/signing/usage/audit/events/metrics, status surface; generic signer lifecycle persistence (`<cache>/keys/<namespace>.json` 0660 public-only), primary/overlap rotation, retirement, fail-closed revocation before serve/import/build-through, non-leakage, atomic persistence; catalog `cache_keys`/`cache_key_rotate`/`cache_key_retire`/`cache_key_revoke`, CLI `cache keys`, `cache fetch --deriver`, strict config/NixOS module mirror, schemas | `crates/nod-domain/src/cache/{keys,build_through,config,model,peer}.rs`, `crates/nod-domain/src/{capability,event}.rs`, `crates/nod-domain/src/ports/{cache,cache_peer}.rs`, `crates/nod-application/src/cache.rs`, `crates/nod-application/src/cache_peer/{mod,fetch,build_through}.rs`, `crates/nod-application/src/operations/cache.rs`, `crates/nod-application/src/catalog.rs`, `crates/nod-infrastructure/src/cache/{signer,key_state,build_executor,iroh_peer,runtime,storage}.rs`, `crates/nod-infrastructure/tests/{cache_keys_integration,cache_peer_integration}.rs`, `crates/nod-testkit/tests/cache_peer_iroh.rs`, `tests/nixos/vm-cache-build.nix`, `tests/nixos/vm-cache.nix`, `modules/nixos/default.nix`, `flake.nix` |
| Source bundle verification | Git bundle import with correct/wrong expected commit and dirty destination refusal; local repository snapshot checks | `crates/nod-infrastructure/tests/property_source_bundle.rs`, `crates/nod-infrastructure/src/source.rs` tests |
| Transport conformance | Identical suite over in-process, UDS, Iroh direct loopback, Iroh local self-hosted relay and TLS fallback; Iroh reconnect/limits/idle/relay outage/failover | `crates/nod-testkit/tests/transport_conformance.rs`, `iroh_transport.rs`, `tls_fallback_conformance.rs` |
| 2–3 nodes + coordinator over Iroh | Direct topology presence/heartbeat/desired-state offline queue/reconnect/fleet routing/lease conflict/stale epoch/revocation/default-deny/tenant isolation/audit; customer-gateway `coordinate.apply` topology; TLS fallback path; artifact/secret test ports | `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Reconnect / relay outage / failover | Iroh reconnect after close, idle timeout, local relay outage events/fail-closed, local relay failover; coordinator offline queue restart with new endpoint | `crates/nod-testkit/tests/iroh_transport.rs`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Policy/approvals/audit/revocation | Policy/approval/audit/revocation unit tests and property tests; VM daemon policy, approvals, agent auth, audit verification; coordinator revocation/tenant tests | `crates/nod-domain/tests/property_state_machines.rs`, `crates/nod-application/src/remote_security.rs` tests, `tests/nixos/vm-daemon.nix`, `crates/nod-coordinator/tests/coordinator_iroh.rs` |
| Evaluate-once / drift-only deployment | Build-free batched resolution, drift compares declared output with live closure, drift-only realization, one batch per builder group, placement cascade/precedence, bad-builder isolation, pre-activation failure without rollback, fail-fast before activation, healthy-vs-failed output validity | `crates/nod-application/src/use_cases/sync_inspect.rs`, `sync_reconciler.rs`, `deploy_fleet.rs`, `crates/nod-application/src/build_placement.rs`, `crates/nod-infrastructure/src/nix/cli_evaluator.rs`, `crates/nod-domain/src/closure.rs`, `crates/nod-application/src/pipeline/state_machine.rs` |
| VM daemon | systemd unit, socket/state permissions, node key 0600, ready direct Iroh transport, no `openssh` in package closure, TLS fallback harness path, event journal/follow, control operations, policy/approvals/audit, reader/agent auth, drain | `tests/nixos/vm-daemon.nix` |
| VM fleet direct + relay + coordinator | Direct Iroh switch/rollback/lock (`host.busy`), local manual-TLS `iroh-relay` with loopback-bound endpoints forcing relay traffic, coordinator/gateway harness driving real target daemon desired-state authority | `tests/nixos/vm-fleet.nix` |
| VM artifacts | Real Nix store export/import over direct Iroh blobs with signature verification, GC root and idempotent replay | `tests/nixos/vm-artifacts.nix` |
| VM cache | Three VMs: nod cache daemon over opt-in HTTP, stock Nix `nix copy --to/--from`, `nix build --substituters`, server/cache signing keys + trusted-public-keys, zstd/none variants, netrc basic/bearer auth scope, errors/409/404/401/403/Range/HEAD, file permissions/cleanup, CLI status/verify/pin/gc dry-run, audit log; real signing-key rotation overlap signs with old+new and reports both Sigs, real Nix verifies the new trusted key, retirement removes old rewritten Sig, revocation returns HTTP 403 for stored signed paths and rejects new signed CLI pushes fail-closed | `tests/nixos/vm-cache.nix`, `flake.nix` |
| VM cache peer | Three VMs over direct Iroh: real `/nix/store` Tier 0 serving from source/peer, on-demand fetch/import and local-store skip, GC-root lease survives `nix-store --gc` during active export then releases (source GC collects; target persistent root survives target GC), no persistent duplicate chunks/staging returns to zero, corrupt Tier 2 peer cache rejected with explicit upstream HTTP fallback, trusted peer without namespace grant default-denied, stock Nix HTTP cache frontend unaffected, persisted peer metrics/CLI `cache peers` | `tests/nixos/vm-cache-peer.nix`, `flake.nix` |
| VM cache rollout | Four VMs over direct-only Iroh (`canary`/`cache`/`tier2`/`target`): real `/nix/store` canary Tier 0, coordinator-snapshot presence hints drive earlier-wave wave-2 Tier 0 preference (`wave_seeding_hits`/10000 bps) and previous-generation rollback Tier 0 then Tier 2 fallback after `nix-store --gc`; Tier 1b prefetch serves a target without importing on the cache node, then hard-quota eviction triggers Tier 2 fallback, oversize quota rejection fail-closed, no pins, zero Tier 2/staging duplicate bytes, stock opt-in HTTP frontend unaffected, no public relays | `tests/nixos/vm-cache-rollout.nix`, `flake.nix` |
| VM cache build | Three VMs over direct-only Iroh: real Nix derivation built on a trusted builder through the `exec.build` capability with explicit builder daemon policy, cache node Tier 2 miss (target `cache fetch --deriver`) triggers build-through, fetches authorized Tier 0 output, verifies/ingests in Tier 2 and serves the target without importing on the cache node; stock opt-in HTTP frontend stays unaffected and a real stock Nix copy verifies the server signature for the built output; trusted-builder identity mismatch is refused before caching anything; bounded cleanup, no SSH/relays | `tests/nixos/vm-cache-build.nix`, `flake.nix` |
| Module/package checks | `providers`, `module-eval` (daemon flags, node config including relay TLS roots/artifacts/audit forwarding/cache peer+seeding+prefetch+signing+build-through options), VM checks (`vm-cache-build`, `vm-cache-peer`, `vm-cache-rollout`, `vm-cache`) | `flake.nix`, `modules/nixos/default.nix` |
| Performance | Ignored release baselines for transport latency/throughput, streams, coordinator operations, audit/policy overhead, large blob transfer and RSS; documented methodology/results | `crates/nod-coordinator/tests/performance.rs`, `crates/nod-infrastructure/tests/performance.rs`, `docs/performance/iroh-baseline.md` |
| No SSH / opt-in listener only | Core/config/module/test audit; `ssh://`/`git+ssh://` store URIs rejected; legacy config fields rejected; package closure checked for `openssh` in VM; no SSH adapter; no inbound TCP listener by default (only explicit `[cache.http]` listener) | `crates/nod-infrastructure/src/deployment/local_deployer.rs` tests, `crates/nod-domain/src/config.rs`/`toml_config.rs` rejection tests, `crates/nod-domain/src/cache/config.rs` tests, `tests/nixos/vm-daemon.nix`, `tests/nixos/vm-cache.nix` |
| Security governance (H1–H6/I6) | Agent credential hashing/owner/revocation, actor `agent:` patterns, policy composition/conjunction/platform layer/reload, daemon-mediated approvals/requests/assertions, signed audit chain/tamper/head anchor/forwarding, CLI policy classification and MCP counts/annotations | `crates/nod-domain/src/agent.rs`/`governance.rs`, `crates/nod-application/src/{agent,approval,audit,remote_security,governance}.rs`, `crates/nod-infrastructure/src/{state/audit_store.rs,state/approval_store.rs,state/agent_store.rs,config/policy.rs}`, `src/commands/cli_policy.rs`, `tests/mcp_server.rs`, `tests/daemon_control.rs`, `tests/cli_contract.rs`, `tests/nixos/vm-daemon.nix` |
| Documentation handoff (I9) | ADRs 058–070, new/updated subsystem specs, README/architecture/roadmap, configuration reference, embedded agent guide, provider authoring and this matrix | `docs/adr/058`–`070`, `docs/spec/`, `docs/agent-guide.md`, `docs/reference/configuration.md`, `docs/architecture/` |

## Explicit gaps and deferrals

- **Hosted SaaS platform logic**: namespace quotas, HTTP auth/rate/body limits and
  usage/metering ports are implemented in core; platform billing/overage,
  tenant provisioning/AuthN, hosted UI/DB/queues and per-provider S3 remain in
  the later SaaS service (I10b/I10c/separate repo).
- **Fuzz targets**: the repository had no cargo-fuzz infrastructure; deterministic
  bounded property tests were added instead. A future `fuzz/` workspace can reuse
  the same entry points without changing the normal gate.
- **Public relay / WAN benchmarks**: tests use loopback and local self-hosted
  relays only; no public relays are contacted. Performance numbers are loopback
  baseline measurements, not WAN/relay benchmarks.
- **Production TLS gateway / SaaS gateway deployment**: TLS fallback is verified
  with the in-repo loopback mTLS/HTTP2 test gateway; coordinator/gateway topology
  uses the in-repo harness. No hosted gateway or SaaS API/UI/auth/DB/billing is
  implemented.
- **Network-change / NAT rebinding / IPv6-only**: Iroh reconnect, relay outage and
  failover are covered on loopback/local relay; OS-level network switching,
  symmetric NAT/CGNAT and IPv6-only environments need host/VM network harnesses
  and remain a future hardening item.
- **VM disk-full and large artifact**: large transfer/resume and disk-full preflight
  are covered in integration tests with real Nix stores/custom roots; the VM
  artifact test covers real VM Nix store export/import but does not fill a VM
  disk.
- **VM TLS fallback/coordinator harness**: both use the in-repo `nod-test-harness`
  binary installed under `$out/libexec/nod/` rather than a production service.
- **Long-running soak/leak testing**: not part of the normal gate; the ignored
  performance harnesses are suitable for repeated soak runs.
- **I9 documentation handoff**: completed with ADRs 058–070, the new/updated
  specs under `docs/spec/`, `docs/reference/configuration.md`, README,
  architecture/roadmap, provider authoring and the embedded
  `docs/agent-guide.md`; obsolete SSH/agentless specs were removed and
  historical ADRs annotated.
- **I10b2/I10c-1 peer serving/rollout/build-through scope**: Tier 0 on-demand
  serving with GC-root leases, bounded Tier 1 staging, explicit trusted peer
  grants, multi-source fetch with Tier 0/Tier 1b/Tier 2/upstream fallback,
  coordinator/configured availability hints, earlier-wave/previous-generation
  source preference and load caps, policy-gated `cache_prefetch`/`nod cache
  prefetch`, optional hard-quota evictable Tier 1b `cache.peer` cache (no
  pins), policy-gated build-through via trusted `exec.build`/`store.serve`
  builders with zero-trust verification/negative cache/limits, and Nix signing
  key rotation overlap/retirement/revocation with public-only persisted
  lifecycle state are implemented and verified by unit/integration/Iroh tests
  plus `vm-cache-rollout`, `vm-cache-build` and `vm-cache`. Deferred (I10c-2):
  S3 backend/conformance, failure-injection/fuzz/model/soak campaigns,
  multi-node VM hardening, cache TLS termination (reverse proxy expected),
  xz/bzip2 codecs, extra benchmarks and the Writer docs pass as scoped in
  `/tmp/opencode/nod-cache-design.md`.
- **Cache rollout benchmark notes (manual/ignored, debug build)**: On
  `hom-wrk-01` (Linux 6.18 x86_64, 8 cores, Rust 1.97.1, Lix 2.95.4,
  loopback Iroh / in-process Nix test stores, 2026-12-24):
  `cargo test -p nod-application --lib cache_peer::fetch::tests::benchmark_rollout_policy -- --ignored --nocapture`
  measured ~5740 ns per policy selection (200k iterations), 10,000 chunks
  over 4 peers capped at 64/peer in 40 rounds with max bucket 64 and 13 ms
  total assignment (modeled wave hit ratio 9000 bps). In-process debug fetch
  of the tiny Nix fixture closure (dominated by Nix CLI import, cold target
  stores): wave-1 Tier 0 766 ms (4/4 chunks wave hits, 10000 bps), Tier 1b
  482 ms, Tier 2 494 ms, upstream HTTP 630 ms. Real loopback Iroh public
  direct vs local self-hosted relay Tier 0 fetch (3 chunks) measured 1131 ms
  vs 1195 ms (`cargo test -p nod-testkit --test cache_peer_iroh
  benchmark_direct_vs_local_relay_tier0_fetch -- --ignored --nocapture`).
  Numbers are debug-build local measurements for methodology comparison, not
  WAN/SLA claims.
