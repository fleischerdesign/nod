# Iroh transport and coordinator performance baseline

Measured on **2026-12-23** on the `develop` checkout at commit **`043c66e`**
(`nod` workspace, Rust `1.97.1`, optimized `--release` profile, Nix dev shell).

## Environment

| Item | Value |
|---|---|
| Host | `hom-wrk-01` |
| Kernel | `Linux 6.18.66 #1-NixOS SMP PREEMPT_DYNAMIC x86_64` |
| CPU | Intel(R) Core(TM) i7-9700KF CPU @ 3.60GHz, 8 logical CPUs |
| Memory | 46 GiB RAM |
| Rust | `rustc 1.97.1 (8bab26f4f 2026-07-14)` |
| Transport | Loopback Iroh direct (UDP/QUIC), local in-process caches; no public relays or network |

## Reproduce

```bash
nix develop -c cargo test --release -p nod-coordinator \
  --test performance -- --ignored --nocapture
nix develop -c cargo test --release -p nod-infrastructure \
  --test performance -- --ignored --nocapture
```

The ignored tests print one JSON line prefixed `PERF_BASELINE` and `PERF_BLOB`.
Normal `cargo test` runs do not execute them (they stay `#[ignore]`), so the
quality gate is not slowed by performance measurements.

## Methodology

- **Transport round-trip**: 200 sequential 1 KiB request/response exchanges on
  one Iroh stream between two loopback endpoints; report mean/p50/p95/max in
  microseconds.
- **Stream throughput**: one-way 64 MiB transfer in 64 KiB stream frames on a
  fresh stream; report MiB/s and elapsed milliseconds.
- **Concurrent streams**: 16 multiplexed streams, each performing 16
  request/response exchanges; report total elapsed milliseconds.
- **Coordinator capability latency**: 100 sequential `exec.probe` requests
  through `CoordinatorWorker`/`ExecutionRouter` to a harness node over direct
  Iroh; report mean/p50/p95/max in microseconds.
- **Concurrent coordinator operations**: 32 concurrent `exec.probe` requests
  against the same node connection; report elapsed milliseconds.
- **Audit overhead**: acceptance/verification of one batch of 1024 node-signed
  audit records by `AuditForwardService`; report milliseconds.
- **Policy overhead**: 10,000 `PolicySet::evaluate` calls for a matching deny
  rule; report nanoseconds per call.
- **Large blob transfer**: one 16 MiB BLAKE3-addressed blob transferred between
  two loopback Iroh endpoints through `IrohArtifactDataPlane` / `iroh-blobs`
  with 4 parallel fetches; report MiB/s, elapsed milliseconds and process RSS
  delta (VmRSS from `/proc/self/status`, includes test allocations and cache
  copies, not an isolated heap measurement).

## Results (`043c66e`)

### `PERF_BASELINE` — transport, coordinator, audit, policy

| Metric | Result |
|---|---:|
| Transport round-trip mean / p50 / p95 / max | 60.8 / 61 / 72 / 129 µs |
| Stream throughput (64 MiB, 64 KiB frames) | 587.1 MiB/s (109.0 ms) |
| Concurrent streams (16 × 16 round trips) | 2.95 ms total |
| Coordinator capability latency mean / p50 / p95 / max | 728.2 / 728 / 740 / 792 µs |
| 32 concurrent coordinator operations | 6.36 ms |
| Audit batch acceptance (1024 signed records) | 72.1 ms |
| Policy evaluation | 104.0 ns/call |
| Process RSS end / delta during baseline | 30,256 KiB / +22,676 KiB |

### `PERF_BLOB` — large iroh-blobs transfer

| Metric | Result |
|---|---:|
| Blob size | 16 MiB (16,777,216 bytes) |
| Transfer elapsed | 58.7 ms |
| Throughput | 272.5 MiB/s |
| Process RSS end / delta | 88,708 KiB / +54,408 KiB |

## Interpretation and limits

- Numbers are loopback measurements on one host with the optimized release
  build; they are a reproducible regression baseline, not WAN/relay throughput.
  Relay path throughput and latency are covered functionally by the local-relay
  transport and VM tests but not benchmarked here.
- RSS deltas include the 64 MiB stream payload allocation and the 16 MiB blob
  plus cache copies; the process allocator retains memory, so these are upper
  bounds for steady-state working set.
- The audit measurement is dominated by 1024 Ed25519 verifications and canonical
  JSON validation; batching fewer records lowers latency proportionally.
- No long-running soak/leak test is included; a future soak test can reuse these
  ignored harnesses with repeated iterations.
