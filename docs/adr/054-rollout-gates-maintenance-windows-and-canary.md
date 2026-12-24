# ADR-054: Rollout Gates, Maintenance Windows and Staged Promotion

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-005 (fleet concurrency), ADR-025 (DAG dependency rollouts), ADR-028 (GitOps reconciler semantics), ADR-051 (governance policy)
- **Related:** ADR-029 (post-activation health verdicts), ADR-053 (observability), [rollout-gates-canary.spec.md](../spec/rollout-gates-canary.spec.md)

## Context

ADR-051 introduced policy constraints for maintenance windows and canary
promotion (`windows`, `canary_hold_secs`, `require_canary_healthy`), but only
the schema and evaluation existed. Deployments promoted every remaining wave
as soon as the first canary wave finished, without a hold, a health gate or a
maintenance-window check. Operators had to emulate staged environments with
manual runs, and a failed canary could not be expressed as a promotion stop
that deliberately leaves the canary deployed for inspection.

## Decision

### 1. Maintenance windows

Policy windows are enforced by the existing `authorize` step for every catalog
operation (ADR-051). A closed window returns kind `refused`, code
`policy.window_closed`, retryable `true`, with `details.next_open` carrying the
earliest next opening time across the rule's windows. Human error output
includes `next_open`. `policy.window_closed` is the only policy refusal with
`retryable: true` and exit code 3.

The daemon evaluates policy before a scheduled sweep or provider run (ADR-051)
and, for a closed window, defers the activity to `next_open`, emits
`cycle_deferred { reason, until: Some(next_open) }`, and updates the snapshot's
`next_sweep_at` (or provider next run). An approval or plan requirement in an
unattended daemon rule is likewise a deferral rather than a start.

### 2. Canary gate inputs and policy combination

`DeploymentOptions` and `SyncOptions` gain `canary_hold_secs: u64` (default 0)
and `require_canary_healthy: bool` (default false). The machine-facing inputs
`DeployApplyInput` and `SyncRunInput` use concrete fields with serde defaults
(`canary_hold_secs: u64`, `require_canary_healthy: bool`), so existing payloads
that omit them deserialize as zero/false. The CLI exposes
`--canary-hold-secs SECS` and `--require-canary-healthy` on `switch`, `test`,
`boot`, `sync` and `daemon`. The NixOS module exposes `canaryHoldSecs`
(default 0) and `requireCanaryHealthy` (default false) under
`options.nod.node.gitops`, rendered into strict node config `[gitops]`
(ADR-075; no longer daemon ExecStart flags).

Policy constraints and caller options combine as a minimum and an additive
requirement: effective hold is `max(caller_hold, policy.canary_hold_secs)`,
and effective health requirement is `caller_require_healthy ||
policy.require_canary_healthy`. Policy can tighten a rollout but never weaken
it. The same combination applies to `deploy_apply`, `sync_apply` and daemon
sweeps.

### 3. Canary promotion gate in deployments

After the first wave of a `canary` rollout completes without a failed host and
without an existing abort, `DeployFleetUseCase` evaluates the gate on the first
host of that wave (the canary):

1. If `canary_hold_secs > 0`, sleep for that duration and re-observe the
   canary's health through `DeployerPort::observe_health` with the host's
   resolved profile. A failed observation becomes
   `HealthVerdict::Unverified { reason: "health re-observation failed: ..." }`.
2. If `require_canary_healthy` is true, the gate passes only when the verdict
   is `Some(HealthVerdict::Healthy)`. `Degraded`, `DegradedPreExisting`,
   `Unverified`, `PendingReboot` and a missing verdict all fail. If the
   requirement is false, the gate passes regardless of the verdict (the detail
   still reports the health label when one exists).
3. Emit exactly one `gate_evaluated { run_id, gate: "canary", passed, detail }`
   with the final verdict after any hold. The detail names the canary host,
   whether a hold elapsed and the health label when available.
4. On failure, stop promotion of remaining waves, set `aborted = true` and
   `abort_reason = Some("canary gate failed: <detail>")`. The canary stays
   deployed: the gate does not roll it back automatically, so an operator can
   inspect it. `DeploymentOutput` gains `abort_reason: Option<String>` (present
   as `null` when absent); the `deploy_apply` operation returns a deployment
   error whose details contain the full output (including `abort_reason` and
   outcomes). Human rendering can still show the summary.

A wave that itself fails is handled by the existing failure and rollback
policy; the gate is not evaluated after a failed wave.

### 4. Canary gate in sync cycles

`SyncReconcilerUseCase` builds its deployment options from the sync options
and policy constraints, so a canary cycle evaluates the same gate and emits the
same `gate_evaluated` event with the cycle/deployment run id. When the gate
fails:

- the cycle is marked failed (`applied = false`, `error = Some("canary gate
  failed: ...")`), records failure backoff as for any failed cycle, and keeps
  the canary outcome reported as `Deployed` (it is deliberately not rolled
  back);
- every changed host not present in the deployment outcomes is reported as
  `Skipped` with detail `not promoted: <reason>`;
- the failure is reported through the sync operation error envelope with the
  report in details.

### 5. Staged promotion

Staged environments are composed from existing primitives rather than a new
environment registry: DAG `dependsOn` and wave ordering (ADR-025), the canary
promotion gate, and policy rules for scope batches, approvals, plan binding and
maintenance windows. A stage is a scope selection plus a policy decision; no
separate environment model is stored.

## Consequences

- A canary can be held for a configured period and must remain healthy before
  the rest of the fleet is promoted.
- A failed gate aborts promotion visibly, reports the reason in the output and
  event stream, and leaves the canary in place for inspection instead of
  silently rolling it back.
- Maintenance windows are enforced consistently for interactive and unattended
  activities; the daemon defers instead of failing repeatedly.
- Existing CLI/MCP payloads and options remain valid because the new fields
  default to zero/false.
- Policy constraints can only make a rollout more conservative.

## Rejected alternatives

- **Automatic rollback on gate failure** — hides the failed canary and mixes
  two failure policies; leaving it deployed lets the operator inspect it while
  promotion stops.
- **A separate environment/stage registry** — duplicates existing scope,
  dependency and policy mechanisms; composition is enough for this phase.
- **Treating `DegradedPreExisting` as healthy** — a required healthy gate is
  strict; any non-`Healthy` verdict fails the gate.
- **Emitting a gate event before the hold** — the verdict would be stale; one
  event after the hold carries the final decision.
- **Allowing CLI flags to weaken a policy requirement** — policy is a floor;
  combining with `max`/`||` prevents a caller from bypassing it.

## Implementation

Delivered by the rollout-gate phase: canary fields on `DeploymentOptions`,
`SyncOptions`, `DeployApplyInput` and `SyncRunInput`; gate evaluation in
`application/use_cases/deploy_fleet.rs`; sync mapping in
`application/use_cases/sync_reconciler.rs`; `abort_reason` on `FleetSummary`
and `DeploymentOutput`; CLI flags in `src/config/options.rs`; module options in
`modules/nixos/default.nix`; schema snapshots. See
[rollout-gates-canary.spec.md](../spec/rollout-gates-canary.spec.md).
