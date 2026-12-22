# ADR-056: Performance Instrumentation and Bounded Parallel Queries

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-047 (machine interface contract), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-053 (observability metrics), [performance-concurrency.spec.md](../spec/performance-concurrency.spec.md)

## Context

Several fleet query paths probed, built or compared hosts one at a time even
though deployments and reconciliation already had a `--concurrency` budget.
`fleet_status`, `fleet_plan`, `fleet_diff` and `fleet_drift` therefore scaled
linearly with host count and with per-host latency, and no report told an
operator how long a host or a cycle took. Adding parallelism needed a shared
bounded primitive and deterministic output ordering so results did not depend
on completion order or flood a large fleet.

## Decision

### 1. Optional timing fields

Timings are optional and measured with a monotonic clock:

- `HostOutcome` (internal), `HostOutcomeDto` (machine output/events) and
  `SyncHostReport` gain `duration_ms: Option<u64>`; deploy outcomes and sync
  host reports record per-host wall-clock duration when measured.
- `SyncReport` gains `fetch_ms`, `evaluate_ms`, `deploy_ms` and `total_ms`
  (`Option<u64>`): fetch covers revision check/fetch/integration, evaluate
  covers host probing and closure evaluation, deploy covers the deployment
  phase, and total covers the cycle. The fields are populated before notify
  hooks run, so a hook sees the timings.
- `DeploymentFinished` gains top-level `duration_ms: Option<u64>` alongside the
  per-host outcome durations.
- `RuntimeMetrics.last_cycle_duration_ms` records the last sweep duration;
  the event bus also derives it from `SyncReport.total_ms` when present.
- Audit entries use the per-host `duration_ms` when available and fall back to
  the operation/cycle duration.

All new timing fields are `Option<u64>` with `#[serde(default)]`: older
payloads without the field deserialize as `None`, and serialization emits
`null` when the value is absent.

### 2. Shared bounded map

`application/concurrency.rs` provides `map_bounded(items, limit, f)` and
`elapsed_ms(started)`. `map_bounded` uses a semaphore with `limit.max(1)`
permits, preserves input order regardless of completion order, holds at most
one result slot per input, and returns an empty vector without spawning work
for empty input. `DEFAULT_QUERY_CONCURRENCY` is `4` for query operations with
no caller-supplied concurrency option. `elapsed_ms` converts elapsed
milliseconds to `u64`, saturating at `u64::MAX`.

### 3. Parallelized query paths

- `fleet_status` probes reachability concurrently with the default bound of 4,
  preserving the selected host order; a probe error is reported as offline as
  before.
- `fleet_plan` and `GeneratePlanUseCase` build toplevel closures concurrently
  using `options.concurrency` (the operation uses the default 4; callers of
  the use case can pass their own limit).
- `fleet_diff` builds and compares hosts concurrently with the default bound
  of 4. All bounded tasks run, and the operation returns the first error in
  input order if any host failed; successful results stay in input order.
- `fleet_drift` checks hosts concurrently with the default bound of 4,
  preserving input order and keeping per-host errors in their row.
- `sync` host inspection and deployment already use `options.concurrency`
  (default 4) and continue to do so; `daemon_fleet_status` remains a
  concurrent query with deterministic host sorting.

Deterministic ordering is preserved everywhere: outputs are ordered by the
input/selected host order (or sorted by host where the operation already did
so), not by completion order.

### 4. Measurement

On a synthetic 8-host fleet with a 20 ms mock evaluation per host, the plan
path measured:

| Configuration | Wall time | Max in flight |
|---|---|---|
| Sequential (`concurrency = 1`) | 169.143821 ms | 1 |
| Bounded parallel (`concurrency = 4`) | 42.348653 ms | 4 |

Tests with mock ports use barriers/counters to prove that at most `limit`
operations are in flight and that more than one runs concurrently, without
relying on timing sleeps, and verify input-order preservation for
out-of-order completion.

## Consequences

- Fleet observation and planning scale with the configured concurrency instead
  of host count while staying deterministic.
- Operators and agents get per-host and per-cycle durations in reports,
  events, metrics and audit entries; missing measurements are explicit nulls
  rather than zeros.
- Large fleets do not spawn unbounded in-flight work; the semaphore bounds
  active operations and result storage is proportional to the input.
- Existing payloads remain compatible because new timing fields default to
  null.

## Rejected alternatives

- **Unbounded `join_all`** — a large fleet would issue all probes/builds at
  once and overload builders or the network; a shared semaphore bound is
  predictable.
- **Completion-order results** — output would vary between runs and break
  deterministic reports and tests; input-order slots keep it stable.
- **Required timing fields or zero defaults** — zero is indistinguishable from
  an unmeasured legacy payload; optional nullable fields are honest.
- **A separate benchmark command** — measured tests and the instrumentation
  cover the real paths without adding a command surface.

## Implementation

Delivered by the performance phase: `application/concurrency.rs`,
`map_bounded` in `fleet_status`/`fleet_plan`/`fleet_diff`/`fleet_drift`,
`GeneratePlanUseCase` parallel builds, timing fields on `HostOutcome`,
`HostOutcomeDto`, `SyncHostReport`, `SyncReport` and `DeploymentFinished`,
`RuntimeMetrics.last_cycle_duration_ms`, duration-aware audit recording and
updated schema snapshots. See
[performance-concurrency.spec.md](../spec/performance-concurrency.spec.md).
