# Cache engine, HTTP vs native and Iroh cache-peer benchmark baseline

Measured on **2026-12-24** on the I10c-2 working tree based on `112dabc`
(`nod` workspace, Rust `1.97.1`, optimized `--release` profile, Nix dev shell).
Historical baseline: cache manifests/index now use the shared
`StorePathManifest` and redb index schema v2 (ADR-084) and `store-path-v1`
cache scope; the measurement methodology/fixtures below remain attributed to
this date. Core store-path transport is benchmarked in
[store-path-benchmark.md](store-path-benchmark.md).

## Environment

| Item | Value |
|---|---|
| Host | `hom-wrk-01` |
| Kernel | `Linux 6.18.68 #1-NixOS SMP PREEMPT_DYNAMIC x86_64` |
| CPU | Intel(R) Core(TM) i7-9700KF CPU @ 3.60GHz, 8 logical CPUs |
| Memory | 46 GiB RAM |
| Rust / Nix | `rustc 1.97.1 (8bab26f4f 2026-07-14)`, Lix `2.95.4` |
| Network | Loopback only (HTTP/TCP) and direct/local Iroh loops; no public relay or network |

## Reproduce

```bash
nix develop -c cargo test --release -p nod-testkit \
  --test cache_benchmark -- --ignored --nocapture
nix develop -c cargo test --release -p nod-testkit \
  --test cache_peer_iroh benchmark_direct_vs_local_relay_tier0_fetch \
  -- --ignored --nocapture
nix develop -c cargo test --release -p nod-application --lib \
  cache_peer::fetch::tests::benchmark_rollout_policy_selection_and_canary_partition \
  -- --ignored --nocapture
```

The cache benchmark prints one JSON line prefixed `CACHE_BENCH` per phase.
The Iroh benchmark prints `BENCH` and the rollout policy benchmark prints
`BENCH`. The tests are `#[ignore]` so the normal gate does not run them.

## Methodology

- **Engine fixture**: synthetic valid NARs with deterministic pseudo-random
  payload bytes, local sharded chunk storage + redb index, FastCDC
  `min=32 KiB/avg=128 KiB/max=512 KiB`, zstd level 3, an in-memory fake Nix
  import adapter that verifies NAR size and counts imported bytes. This
  measures cache/storage/reassembly/HTTP behavior without Nix CLI process
  startup; the fake import reads the staged NAR once and records bytes.
- **Large path**: one 8 MiB payload NAR (~8.39 MB). Cold push measures first
  ingest; warm push repeats the same store path/content; duplicate dedup
  pushes the same NAR bytes under three additional store paths (four logical
  paths total) and reports logical bytes over physical used bytes.
- **Pull**: cold fetch into a fresh target (manifest/chunk read, chunk
  decompression/reassembly, temp NAR write and fake import); warm pull repeats
  the fetch with the path present in the target local-store view (local-store
  skip).
- **Many small paths**: 200 distinct ~4 KiB payload paths pushed sequentially,
  then 100 fetched sequentially.
- **Closure**: 64 chained references (each path references the previous),
  fetched as one `closure: true` call.
- **Concurrent clients**: 32 distinct 256 KiB payload paths fetched
  sequentially and then in 8 concurrent Tokio clients (4 paths per client).
- **HTTP vs native**: raw loopback HTTP/1.1 GET of the pre-generated zstd NAR
  variant from the opt-in cache HTTP frontend (stock-compatible route) versus
  in-process native cache peer fetch (`CachePeerService::fetch`) of the same
  8 MiB path into a fresh target. HTTP measures wire-byte transfer to the
  client buffer; native includes manifest/chunk lookup, chunk decode/NAR
  reassembly, temp write and fake import. They are reported separately rather
  than as an apples-to-apples wire comparison.
- **RSS**: `VmRSS` from `/proc/self/status`; deltas include allocator retained
  memory and test harness allocations, so they are upper bounds.
- **Real Iroh baseline**: the existing ignored test builds a real 3-chunk Nix
  fixture closure in custom stores and fetches it over direct loopback Iroh
  and a local self-hosted relay; times include Nix CLI import.
- **Rollout policy baseline**: 200k pure source-selection decisions,
  10,000 chunks over 4 peers capped at 64 chunks/peer in 40 rounds.

## Results (`--release`, 2026-12-24)

### `CACHE_BENCH` — cache engine / HTTP

| Phase | Result |
|---|---|
| Large push cold (8,388,920 B NAR, 65 chunks) | 111.63 ms, 71.67 MiB/s; bytes_stored 8,389,734; RSS delta +9,112 KiB |
| Large push warm/idempotent | 72.77 ms, 109.94 MiB/s; bytes_deduplicated 8,388,920 |
| Duplicate content across 4 paths | 33,555,680 logical B; 8,423,114 physical used B; **3.98× dedup ratio**; duplicate used delta 25,035 B; 195 chunks / 25,169,202 B deduplicated; 218.53 ms |
| Large pull cold (Tier 2) | 84.60 ms, 94.57 MiB/s; 65 chunks; 8,388,920 imported B; RSS delta +8,576 KiB |
| Large pull warm local-store skip | 0.32 ms; 1 local-store skip; 8,388,920 B skipped |
| Many small paths push (200 paths, 883,200 B total) | 1,056.28 ms; 5.28 ms/path; 189.3 ops/s; 0.80 MiB/s; RSS delta +64 KiB |
| Many small paths fetch (100 paths, 441,600 B total) | 159.45 ms; 1.59 ms/path; 627.1 ops/s; 2.64 MiB/s |
| Closure fetch (64 chained paths, 4,214,272 B) | 109.28 ms; 36.78 MiB/s; 77 chunks fetched; 64 imported; no local skips |
| Concurrent clients (32 × 256 KiB, 8 clients) | Sequential 118.31 ms / 67.70 MiB/s; concurrent 97.29 ms / 82.32 MiB/s; **1.22× speedup**; RSS delta +5,392 KiB |
| HTTP loopback GET (pre-generated zstd variant, 8,389,734 B wire) | 4.48 ms avg; 1,785.5 MiB/s wire |
| Native in-process fetch (same 8 MiB NAR, fresh target) | 83.08 ms avg; 96.29 MiB/s NAR; RSS end 58,620 KiB (delta from base +51,168 KiB) |

### `BENCH` — real-Iroh and rollout-policy baselines

| Metric | Result |
|---|---|
| Direct loopback Iroh Tier 0 fetch (3-chunk real Nix fixture) | 594.81 ms |
| Local self-hosted relay Tier 0 fetch (same fixture) | 593.21 ms |
| Rollout source-selection policy | 1,549 ns/operation over 200k iterations |
| Chunk assignment (10,000 chunks, 4 peers, 64/peer cap, 40 rounds) | 1 ms total; max bucket 64; modeled wave hit ratio 9000 bps |

## Interpretation and limits

- These are loopback measurements on one host with an optimized release build;
  they are a reproducible baseline, not WAN/relay/SLA throughput claims.
- The HTTP number (pre-generated variant GET) and native fetch number include
  different work (HTTP wire read versus local chunk reconstruction/fake import)
  and are not a substitution comparison. Stock Nix `nix copy` and native Iroh
  behavior are verified functionally in the VM tests; real Nix import cost
  dominates the tiny 3-chunk Iroh fixture (~0.59 s for both paths).
- Synthetic NAR payloads are incompressible pseudo-random bytes, so zstd wire
  size is close to NAR size; real Nix closures may compress differently.
- S3-compatible storage is covered by functional conformance/integration tests
  but is not included in this local benchmark baseline.
- Long-running soak/leak tests and public-relay WAN benchmarks remain future
  work; the ignored harnesses can be extended without changing the gate.
