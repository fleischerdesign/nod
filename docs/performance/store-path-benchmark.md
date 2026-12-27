# Core store-path distribution Iroh benchmark baseline

Measured on **2026-12-27** on `hom-wrk-01` (`develop` tree including slice 9 follow-up,
optimized `--release` profile, Nix dev shell). **Historical caveat:** these
measurements predate the shared per-path export cache added by later serving
fixes; source export call counts and amplification below describe the measured
per-stream-export baseline and were not re-benchmarked after that cache.
Related: [ADR-084](../adr/084-store-path-distribution.md),
[store-path-distribution spec](../spec/store-path-distribution.spec.md),
[store-distribution operations guide](../operations/store-distribution.md),
[verification matrix](../verification-matrix.md) and the historical
[D4 benchmark](distributed-build-benchmark.md).

## Environment

| Item | Value |
|---|---|
| Host | `hom-wrk-01` |
| Kernel | `Linux 6.18.68 #1-NixOS SMP PREEMPT_DYNAMIC x86_64` |
| CPU | Intel(R) Core(TM) i7-9700KF CPU @ 3.60GHz, 8 logical CPUs |
| Memory | 46 GiB RAM |
| Rust / Nix | `rustc 1.97.1 (8bab26f4f 2026-07-14)`, Lix `2.95.4` |
| Network | Loopback only: direct local Iroh and a local self-hosted `iroh-relay`; no public relay or WAN |

## Reproduce

```bash
nix develop -c cargo test --release -p nod-infrastructure \
  --test store_path_benchmark -- --ignored --nocapture
```

The test is `#[ignore]` so the normal gate does not run it. It prints one
`STORE_PATH_BENCH <json>` line per case.

## Methodology

- **Real multi-endpoint Iroh transport**: every case uses two real Iroh
  endpoints and the `nod-node/1` node protocol with `store-path-v1` messages
  (`NodeProtocolServer` + `StorePathIrohClient`), real signed closure pages and
  signed per-path manifests, FastCDC v1 chunking, staging/temp files on disk,
  and `StoreDistributionService` pull/serve logic. No network transport mock is
  involved. The synthetic scale cases use a deterministic filesystem/memory Nix
  store port (`BenchNix`) so path counts and payload sizes can be scaled without
  Nix CLI process startup dominating; the real-Nix cost case separately measures
  real `nix-store` export/import on a custom store.
- **Bytes**:
  - `bytes_downloaded` / `bytes_missing` are raw NAR/chunk payload bytes from
    `StorePullReport` (the bytes of missing path NARs only).
  - `source_wire_sent_bytes` / `target_wire_received_bytes` are deltas of the
    Iroh endpoint socket counters (`send_ipv4`/`send_ipv6`/`send_relay` and
    `recv_data_*`), including QUIC framing, base64/JSON protocol framing,
    requests, closure/manifest pages and handshake overhead.
  - `wire_overhead_ratio` is target received data bytes divided by raw payload
    bytes.
- **Fixtures**:
  - `chain_1000_cold`: 1000 chained paths × 100 KiB = 102,400,000 raw bytes
    (~97.7 MiB); cold target.
  - `chain_1000_delta_near_seeded`: same closure with 999 paths already validly
    present in the target; only the root path is missing.
  - `many_small_paths_1000`: 1000 chained paths × 4 KiB = 4,096,000 raw bytes.
  - `huge_single_path_100mib`: one 100 MiB path (104,857,600 raw bytes, 408
    chunks at default FastCDC parameters).
  - `parallel_chunk_bounds`: 8 paths × 4 MiB with chunk request batch size 2;
    compares `max_parallel_chunks=1` vs `8`.
  - `parallel_path_bounds`: 16 independent 1 MiB fan-out leaves plus one
    small root referencing all leaves; compares `max_parallel_paths=1` vs
    `8` with real concurrent path scheduling.
  - `resume_after_mid_chunk_drop`: 16 MiB single path; first chunk stream is
    dropped after one chunk and the target retries after quarantine expiry.
  - `direct_vs_loopback_relay`: 8 MiB path over direct loopback vs a local
    self-hosted `iroh-relay` with loopback-bound endpoints (`relay_only`).
  - `real_nix_100mib_export_import_cost`: a real 100 MiB file added to a custom
    Nix store; measures real `nix store dump-path` export and
    `nix-store --serve --write` import through `LocalStorePathNix`.
- **Cleanup**: per-case temp directories and staging/temp files are confined
  under `tempfile::TempDir` paths; the real-Nix custom store is made writable
  before removal.

## Results (`--release`, 2026-12-27)

### Synthetic store + real Iroh endpoints (pre-shared-export-cache baseline)

| Case | Raw bytes | Elapsed | Throughput | Source wire bytes | Wire ratio | Notes |
|---|---:|---:|---:|---:|---:|---|
| `chain_1000_cold` | 102,400,000 | 7.60 s | 12.85 MiB/s | 161,989,616 | 1.58× | 131.6 paths/s; 1143 chunks; source exported 2000 calls / 204,800,000 B (2× NAR, manifest + chunk stream per path); target imported 1000 paths |
| `chain_1000_delta_near_seeded` | 102,400 | 39.8 ms | 2.46 MiB/s (payload; closure 1000-path metadata dominates) | 471,832 | 4.61× | 999 already present, 1 missing, 1 chunk, 2 source exports; delta raw bytes are 0.1% of cold |
| `many_small_paths_1000` | 4,096,000 | 5.93 s | 0.66 MiB/s | 27,862,179 | 6.80× | 1000 × 4 KiB; 5.93 ms/path; 168.7 paths/s; per-path protocol/export overhead dominates |
| `huge_single_path_100mib` | 104,857,600 | 1.92 s | 52.13 MiB/s | 143,430,580 | 1.37× | 408 chunks; source exported 8 NAR streams = 838,860,800 B (manifest + chunk streams each re-export the NAR); target imported 1 path |
| `parallel_chunk_bounds` (`max_parallel_chunks` 1 vs 8) | 29,705,212 | 848.5 ms / 668.2 ms | 33.39 / 42.40 MiB/s | — | — | 2-entry chunk request batches; ~1.27× speedup; source re-export CPU/disk and default source `max_concurrent_exports=4` limit parallel gain |
| `parallel_path_bounds` (`max_parallel_paths` 1 vs 8) | 16,781,312 | 391.8 ms / 245.3 ms | 40.85 / 65.23 MiB/s | — | — | 16 independent 1 MiB leaves + small dependent root; **1.60× speedup** from bounded concurrent path scheduling (bounded by source export cap and per-path setup) |
| `resume_after_mid_chunk_drop` | 16,777,216 | 206.7 ms (resume; first failed attempt 54.0 ms) | 74.83 MiB/s | — | — | First error `store.unavailable`; resume reused 1 staged chunk, downloaded 54 chunks / 16,216,120 B; source exports 3 calls / 50,331,648 B |
| `direct_vs_loopback_relay` (8 MiB) | 8,388,608 | 119.0 ms direct / 174.0 ms relay | 67.25 / 45.97 MiB/s | 11,494,367 / 11,506,832 | 1.37× | Local self-hosted relay-only loopback path |

### Real Nix custom-store export/import cost

| Case | NAR bytes | Export | Import | Total |
|---|---:|---:|---:|---:|
| `real_nix_100mib_export_import_cost` | 104,857,712 | 398.9 ms (250.7 MiB/s) | 1,221.1 ms (81.9 MiB/s) | 1.62 s |

`import_ms` includes the real `nix-store --serve --write` import and
verification path; `export_ms` includes `nix store dump-path` and streaming
SHA-256/NAR verification.

## Interpretation and limits

- **Bytes transferred are delta-focused**: the 999-present delta case
  downloaded only 102,400 raw bytes (one path), while still fetching and
  verifying the 1000-entry signed closure graph. Wire bytes are larger than raw
  NAR bytes because chunks travel as base64 JSON over the node protocol
  (roughly 1.37×–1.58× for large payloads; up to ~6.8× for tiny 4 KiB paths
  where metadata/handshake/closure overhead dominates).
- **Source export amplification was measured before the export cache**: the
  historical run had every manifest/chunk stream request re-export the path
  through `export_nar` (a temporary file per stream, then chunked). The
  100 MiB single-path case showed 8 export calls / ~8× NAR bytes because 408
  chunks required 7 chunk-request batches plus the manifest export; the
  1000-path case showed 2× (manifest + chunk stream per path). Current core
  serving shares one verified temporary NAR per `(path, nar_hash, nar_size)`
  across overlapping manifest/chunk streams and cleans it up when the last
  stream closes, so these export counts are a historical baseline and were
  not re-measured; the cost was CPU/disk overhead, not a correctness failure.
- **Bounded path-level pull parallelism is implemented**: independent ready
  missing paths run concurrently up to `max_parallel_paths` (default 2,
  validated 1..=16, clamped to `max_concurrent_transfers`) in deterministic
  path order; references are satisfied before referrers using deterministic
  Kosaraju SCC condensation, where only cycle groups run sequentially before
  parallel scheduling resumes for unlocked dependents. On the 16-leaf
  independent fan-out, `max_parallel_paths=1` → `8` improved 391.8 ms → 245.3 ms
  (~1.60×, 65.23 MiB/s); remaining limits are the source
  `max_concurrent_exports=4` cap and per-path manifest/export setup. The
  dependent root still waits for all leaves, so chain workloads remain
  sequential as required by dependency order.
- **Closure planning is disk-backed with bounded spool/metadata budgets**:
  verified closure entries stay in a JSONL spool plus fixed-width offset index;
  delta states, dependency counts, ready bitset and reverse edges are
  disk-backed, and reverse edges are external-sorted in bounded 8,192-record
  runs (16-way merge). The scheduler keeps at most `max_parallel_paths`
  in-flight entries, one decoded entry per streaming check and the bounded
  largest-size list; final local verification streams 1,024-entry batches
  against the spool. Cumulative spool and plan metadata are bounded by
  `max_closure_spool_bytes`/`max_plan_metadata_bytes`. Residual memory includes
  SCC adjacency/reverse vectors for the closure (within configured closure
  limits), plus the in-flight/frontier working set and fixed read/sort buffers.
  A synthetic 100,000-entry deep-chain + wide-DAG + cycle test exercises this
  planner in `crates/nod-application/src/store_path/plan.rs`.
- **Parallel chunk streams help modestly**: with 2-entry batches, 8 parallel
  chunk streams were ~1.27× faster than 1 on 8 × 4 MiB paths; in the historical
  run source export serialization/re-export cost and the default
  `max_concurrent_exports=4` server cap bounded the benefit (concurrent
  export-limit `Busy` responses are retried within the same pull while
  preserving staged progress). The shared export cache was added after this
  measurement.
- **D4 baseline caveat**: the distributed-build D4 benchmark measured mock
  orchestration and trivial fixtures, not real store-path transfer. These
  numbers are a new loopback baseline over real Iroh endpoints with synthetic
  scale fixtures plus real Nix export/import cost; they are not directly
  comparable to D4 and are not WAN/SLA claims. No public relay, SSH, external
  network or inbound TCP listener is used.
- **CppNix vs Lix**: `real_nix_100mib_export_import_cost` ran with Lix 2.95.4;
  CppNix-specific behavior is covered by format tests and remains a CI
  constraint for CPPNix-only fixtures.
