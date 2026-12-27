# Distributed Build Benchmark Baseline (D4)

Measured on **2026-12-25** on `hom-wrk-01` against the `develop` worktree
implementing the D4 hardening/benchmark baseline (D0–D3 committed). Related:
[distributed-build-d0-spike.md](distributed-build-d0-spike.md) (Nix evaluation
API spike and per-step materialization proof), [cache-benchmark.md](cache-benchmark.md)
(cache engine/storage/HTTP baseline), ADR-080/ADR-081/ADR-082/ADR-083 and the
[verification matrix](../verification-matrix.md) (D0–D4 coverage, gate
commands and limits). The D0 spike document is unchanged apart from the
cross-link to this baseline. The measured numbers below are preserved from
the release benchmark run; the batched case used larger slot/max_parallel
capacity than unbatched, so only the lease-count comparison isolates batching.

> **Historical baseline (pre-ADR-084):** the numbers below measure mock
> orchestration, local artifact/graph storage, trivial Nix fixtures and
> `iroh-blobs`/build-artifact plumbing from the D4 baseline. They are **not**
> a store-closure transfer benchmark. Native Nix inputs/outputs now use core
> store-path distribution (`store-path-v1`, ADR-084); real-Iroh delta/path
> measurements are in [store-path-benchmark.md](store-path-benchmark.md).
> Keep these figures attributed to their stated methodology and date.

## Environment

| Item | Value |
|---|---|
| Host | `hom-wrk-01` |
| Kernel / arch | `Linux 6.18.68 #1-NixOS SMP PREEMPT_DYNAMIC x86_64` |
| CPU / RAM | Intel(R) Core(TM) i7-9700KF CPU @ 3.60GHz, 8 logical CPUs; 46 GiB RAM |
| Toolchain | `nix develop` shell: `rustc 1.97.1 (8bab26f4f 2026-07-14)`, `cargo 1.97.0` |
| Nix in dev shell | Lix `2.95.2` (`nix`, `nix-store`); host system Lix `2.95.4` |
| Profile | Cargo `--release` (optimized); single host, loopback/in-process data paths |
| Fixtures | Checked-in `crates/nod-infrastructure/tests/fixtures/distributed-build/flake.nix` (3-step `graph` and single-step `leaf`), generated shell-only wide flake (`w64`/`w256`: N independent leaves + root), synthetic non-Nix test adapter graphs (`wide_graph`/`build_graph`) |

## Reproduce

```bash
nix develop -c cargo test --release -p nod-infrastructure \
  --test build_benchmark -- --ignored --nocapture
```

The suite prints one JSON line prefixed `BUILD_BENCH` per case and is
`#[ignore]` so the normal gate does not run it. Each case creates bounded temp
directories/stores and drops them at the end; no daemon, network relay or
external service is used.

## Methodology

- **Campaign scaling (mock adapter)**: runs a complete in-process campaign
  (coordinator + builder worker(s) + signed-lease test transport + shared
  content-addressed build artifact store + verifier) over the generic non-Nix
  test adapter whose executor only hashes/publishes the opaque action payload
  and returns signed evidence. The measured interval starts before
  `run_campaign` (campaign state creation/start, scheduling, lease creation and
  signing, worker admission/execution, artifact publish, result verification,
  campaign state persistence) and ends at campaign completion. Setup (temp
  dirs, worker construction, graph/plan creation, cache warmup) is outside the
  timer. This measures scheduler/lease/protocol-artifact orchestration overhead
  with negligible build compute, not real compiler/Nix build time.
- **Scheduler/domain primitives**: pure deterministic functions on the
  generated wide DAG: deterministic step order, graph canonical digest, plan
  hash, campaign state creation, ready-step scheduling and batching (200
  iterations for ≤257 steps, 50 for 1025; plan hash 500 iterations), reported
  in microseconds per operation.
- **Protocol message overhead**: Ed25519 sign and full verification
  (signature + fields + validity window) of a signed `BuildLease`, plus
  canonical JSON envelope encode and decode+field-validation, reported in
  microseconds per operation. This isolates per-message control-plane cost
  from the campaign loop's filesystem persistence. Signature verification on
  decode is not repeated by `decode_envelope` (the transport handler verifies
  signed payloads separately), so the verify number is reported on its own.
- **Artifact transfer and GC roots**: local content-addressed file store
  (`LocalBuildArtifactTransfer`) graph document put/fetch (257-step graph),
  64 KiB and 1 MiB deterministic pseudo-random blob put/fetch-with-BLAKE3
  verify, synthetic in-memory GC-root port acquire/release overhead, and real
  Nix store GC-root acquire/release (custom temp store, `nix-store --add` +
  `nix-store --add-root` CLI; includes process startup).
- **Real Nix planner/local execution**: `NixBuildPlanner` (`nix derivation
  show -r` with fresh evaluation, `allow-import-from-derivation=false`,
  `eval-cache=false`) on the checked-in 3-step fixture and generated 65-step
  (`w64`) / 257-step (`w256`) shell-only DAGs in custom temp stores; plus one
  real local `NixBuildExecutor` step (`leaf`, custom temp store + artifact
  cache) including Nix import/export and GC-root lease creation/release.
- **Cache/presence effect**: the 257-step graph is pre-populated with trusted,
  verified cached output presence for every step; the campaign uses the
  cache-skip path with zero leases/executor calls.
- All repeated cases report each run; representative ranges/medians are
  summarized below.

## Results (`--release`, 2026-12-25)

Raw `BUILD_BENCH` JSON lines are from the run in
`/tmp/opencode/d4a-bench-release.log`; numbers below are rounded summaries of
those exact lines (3 runs for the 3-step graph, 2 runs for other campaign
cases; 1 run for each pure/artifact/Nix case).

### Mock-adapter campaign scaling, scheduling/leases and cache presence

| Case | Steps | Config | Elapsed (runs) | ms/step | Leases | Executor calls | Cache hits |
|---|---:|---|---:|---:|---:|---:|---:|
| Small unbatched | 3 | 2 builders × 2 slots, max_parallel 4 | 7.70 / 10.65 / 6.12 ms | 2.04–3.55 | 3 | 3 | 0 |
| Medium unbatched | 65 | 2 builders × 4 slots, max_parallel 8 | 469.04 / 401.45 ms | 6.18–7.22 | 65 | 65 | 0 |
| Large unbatched | 257 | 2 builders × 4 slots, max_parallel 8 | 4932.46 / 4912.05 ms | 19.11–19.19 | 257 | 257 | 0 |
| Large batched (8/lease) | 257 | 2 builders × 16 slots, max_parallel 16, batch ≤8 steps/8 slots | 1169.36 / 1177.74 ms | 4.55–4.58 | 33 | 257 | 0 |
| Large all-cache presence | 257 | 2 builders × 4 slots, max_parallel 8, all outputs cached/trusted | 31.63 ms | 0.123 | 0 | 0 | 257 |

- Batch-of-8 execution issued 33 leases instead of 257 (7.8× fewer) and took
  ~1.17 s versus ~4.92 s unbatched (4.2× faster). The batched case also used
  more slots/max_parallel (16 vs 8); the lease-count reduction is the direct
  batching effect.
- Full verified cache presence skipped all 257 steps in 31.63 ms with zero
  leases and zero executor calls (~155× faster than the unbatched run; ~37×
  faster than batched).

### Pure scheduler, graph digest and plan hash (per operation)

| Steps | Ready steps | Batches (8/lease) | Deterministic order | Graph digest | Plan hash | State from plan | `ready_steps` | `batch_ready_steps` |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 3 | 2 | 1 | 0.37 µs | 39.2 µs | 20.4 µs | 78.7 µs | 0.49 µs | 0.55 µs |
| 65 | 64 | 8 | 25.6 µs | 796 µs | 21.1 µs | 1.23 ms | 58.4 µs | 31.8 µs |
| 257 | 256 | 32 | 252 µs | 5.17 ms | 22.1 µs | 4.91 ms | 328.5 µs | 157.0 µs |
| 1025 | 1024 | 128 | 2.77 ms | 19.45 ms | 24.4 µs | 21.36 ms | 5.09 ms | 2.40 ms |

`plan_hash` is effectively constant (~20–24 µs) across graph sizes because it
hashes the deterministic plan document (graph digest/targets/policy/limits),
not the step list. Graph digest and state materialization grow with step count
in this wide-graph fixture; ready/batch scheduling are sub-millisecond through
257 steps and a few milliseconds at 1025 steps.

### Protocol message overhead (`BuildLease`, 1458-byte canonical envelope)

| Operation | Result |
|---|---:|
| Ed25519 sign (`BuildLease::sign`) | 44.3 µs/op |
| Full lease verify (signature + fields + validity window) | 42.3 µs/op |
| Canonical JSON envelope encode | 9.81 µs/op |
| Envelope decode + field validation | 25.0 µs/op |

### Local artifact transfer, graph store and GC roots

| Case | Result |
|---|---|
| 257-step graph document (181,230 B) put | 6.45 ms (cold one-time write) |
| 257-step graph document fetch | 6.38 ms/fetch (20 warm fetches) |
| 64 KiB blob put / fetch+BLAKE3 verify | 0.105 ms / 0.0212 ms (2,954 MiB/s verify path) |
| 1 MiB blob put / fetch+BLAKE3 verify | 0.877 ms / 0.312 ms (3,204 MiB/s verify path) |
| GC-root port synthetic in-memory (8 paths, acquire+release) | 1.87 µs/cycle |
| Real Nix store GC-root acquire+release (1 path, `nix-store` CLI) | 69.14 ms/cycle |

### Real Nix planner and local execution (Lix 2.95.2 dev shell, custom temp stores)

| Case | Steps | Elapsed (runs) |
|---|---:|---:|
| Checked-in D1 fixture `graph` (`nix derivation show -r`, fresh eval) | 3 | 57.8 / 65.2 ms |
| Generated shell-only `w64` (`root` + 64 leaves) | 65 | 88.5 / 93.1 ms |
| Generated shell-only `w256` (`root` + 256 leaves) | 257 | 151.9 / 173.0 ms |
| Local `NixBuildExecutor` step `leaf` (custom temp store + artifact cache) | 1 | 236.2 ms, 296 B output, 1 GC-root lease |

## Interpretation and limits

- These are single-host, loopback/in-process measurements in an optimized
  release build. The campaign numbers use the test transport and a mock
  non-Nix executor that hashes/writes a 14-byte opaque action payload, so they
  measure coordinator scheduling, signed-lease/transport, worker admission,
  artifact publish/presence and campaign-state persistence overhead — not
  compiler/build time. A real distributed build adds remote Iroh latency,
  payload transfer and actual build execution.
- The unbatched campaign scaling shows a clear per-lease/state-persistence
  cost: 3 steps at ~2–3.5 ms/step, 65 at ~6–7 ms/step, 257 at ~19 ms/step.
  Batched leases (8 steps) and verified cache presence (all steps skipped)
  reduce the number of full campaign-state writes and lease rounds, which
  dominates this mock workload; this is consistent with the measured
  ~7.8× fewer leases and ~37–155× faster cached run, not a claim about real
  build throughput.
- The batched case used 2 builders × 16 slots / max_parallel 16 versus 4
  slots / max_parallel 8 unbatched, so its total speedup combines batching
  with additional configured slot capacity; only the lease-count comparison
  isolates batching.
- Pure scheduler numbers use wide leaf-plus-root DAGs; deep chains, mixed
  resource requirements and batch group fragmentation are covered by
  functional tests but not benchmarked separately. Graph digest/state timings
  include canonical JSON/BLAKE3/SHA-256 work on this host.
- Protocol numbers measure one lease message; per-step `BuildStepResult`,
  acknowledgements, larger batched leases and Iroh/TLS framing are not
  separately timed. Ed25519 timings are CPU-bound and expected to vary by
  host.
- Local artifact numbers use local temp filesystem storage and BLAKE3 content
  verification; they do not cover S3-compatible or HTTP cache serving (see
  [cache-benchmark.md](cache-benchmark.md)) or cross-host Iroh blob transfer
  (see the real-Iroh baseline in that document and the D0 spike). The real GC
  root case invokes `nix-store` CLI processes and is dominated by process
  startup (~35 ms per acquire or release for one path); the synthetic
  GC-root number measures only the in-process port wrapper.
- Nix planner numbers include `nix` CLI startup with fresh evaluation
  (`allow-import-from-derivation=false`, `eval-cache=false`) against temp
  stores; the generated `w64`/`w256` fixtures use shell-only derivations with
  no nixpkgs input and no real build outputs. The local `leaf` execution is a
  trivial shell derivation (296-byte output) and is dominated by Nix
  store/CLI and artifact-export/GC-root overhead, not representative of large
  closures or multi-output builds. CppNix is not installed on this host; Lix
  numbers are reported.
- Small sample counts (2–3 campaign runs, single run for pure/artifact/Nix
  measurements) are intended as a reproducible baseline, not statistical
  bounds; no RSS profiling is included in this suite. All fixtures/stores are
  temp directories cleaned up on drop; no public relay or network is used.
