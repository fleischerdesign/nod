# ADR-090: Availability-Aware Fleet Verification and Late Host Convergence

- **Status:** Accepted
- **Date:** 2026-12-29
- **Deciders:** maintainers
- **Refines:** ADR-028 (GitOps reconciler semantics), ADR-029 (health verdicts), ADR-078 (rollout state/authority/resume), ADR-089 (revision-pinned integration workers and rollback)
- **Related:** ADR-004 (config cascade), ADR-076 (deterministic plan/hash), ADR-075 (optional GitOps workers), [health-verdicts.spec.md](../spec/health-verdicts.spec.md), [gitops-rollout-state-and-authority.spec.md](../spec/gitops-rollout-state-and-authority.spec.md)

## Context

A nod fleet mixes machine classes. Servers (`cld-ops-01`, `cld-edge-01`,
`hom-srv-01`) are expected to be online continuously. Client machines
(`mob-nb-01`, `hom-wrk-01`) sleep, travel and are offline for hours or days.

The reconciler previously had one time-based waiver:
`SyncState::verified_fleet_healthy` advanced `last_verified_rev` when every
selected host was reachable and fresh-healthy **or** offline longer than
`gone_after_secs` (default 24 h). In the v7.0.0 rollout a sleeping client
kept `last_verified_rev` at `0196dae9` while `last_applied_rev` and the
checkout were `7fdcbf58`. The daemon's integration snapshot only loads
declarations from a checkout matching `last_verified_rev` (ADR-089 §2), so
the coordinator's periodic integration reconciliation stalled for up to 24 h
or until an operator intervened. Shrinking the timeout would not fix the
model: a laptop can sleep longer than any threshold, and a server offline
for even a short time should still block verification.

## Decision

### 1. Declare availability in the host profile

Add `HostAvailability { always-on, intermittent }` (default `always-on`) to
the host profile, not to free-form roles/tags:

- `options.nod.availability` in the NixOS module (`lib.types.enum
  [ "always-on" "intermittent" ]`, default `"always-on"`), flowing through
  `config.nod` to `NodConfig.availability` (camelCase JSON; absent/old flake
  JSON defaults to `always-on`);
- optional per-host override `[hosts.<name>] availability` in `.nod.toml`
  (`HostOverrides.availability`), applied by the config store like
  `roles`/`tags` through one shared discovery helper on every sync,
  reconciler, rollback, `sync status --drift` and startup self-check path
  (so the ADR-004 cascade holds: CLI > `.nod.toml` > flake > defaults);
- no `[fleet]`/`FleetDefaults` default: like roles and tags, availability is
  a property of the machine, not a fleet-wide knob.

Roles and tags remain open metadata/selectors; they cannot be relied on for a
closed policy rule because they are free-form, typo-prone and not part of the
typed domain model.

### 2. Verification rule: excuse absence, never excuse an observed defect

`last_verified_rev` (and `complete_rollback_when_all_healthy`) uses:

| Host availability | Condition | Verification |
| --- | --- | --- |
| `always-on` | reachable + fresh `Healthy` | allows |
| `always-on` | offline (any duration), missing memory, `misconfigured`, stale/unhealthy | blocks |
| `intermittent` | offline or missing memory | absence/pending, allows |
| `intermittent` | `misconfigured` | blocks (observed defect) |
| `intermittent` | reachable + fresh `Healthy` | allows |
| `intermittent` | reachable + stale/unhealthy/missing verdict | blocks |

`gone_after_secs` is retired from verification and rollback verification. It
remains only for the `gone` status label and the offline probe backoff memory.
A host retired from the fleet is removed from selection or reclassified; it
is not quietly waived by age.

### 3. Fleet-settled and applied semantics

A cycle's `applied` is true only when the selected fleet is *settled* and no
host failed. A report is settled when it succeeded (`deployed`/`unchanged`),
or when it is unreachable and the host is declared `intermittent`
(absent/pending). A misconfigured host is reported as `failed` (observed
defect) for either availability, and an unreachable `always-on` host is not
settled. Consequently:

- an absent intermittent host no longer makes `applied` false, and
  `record_deployed`/`last_applied_rev` advance with the fleet that answered;
- an unreachable or misconfigured always-on host blocks both `applied` and
  verification, and no completed rollout is recorded/kept for an unsettled
  fleet;
- a present intermittent failure/misconfiguration blocks as an observed
  defect and remains a failed cycle/backoff with existing per-host
  auto-rollback handling.

The reconciler fast path (unchanged revision, proven applied, not recovered)
still probes offline hosts on their backoff schedule so a returning host
triggers a full check. A selected host with no probe memory is treated as
unobserved/due and its reachability is probed before any health claim (an
unreachable intermittent host becomes pending absence, not a fake reachable
`Unverified` defect); stale non-reachable memory for retired/unselected hosts
is pruned so it cannot force discovery/probing every cycle. When none came back
and verification is due it refreshes stale reachable hosts and re-evaluates the
availability-aware marker even with offline intermittent hosts; a blocking
always-on/misconfigured host still yields `verified=false` and does not call
`record_deployed`/`record_success` (backoff/failure memory is preserved). An
idle cycle that observes nothing preserves the marker and never creates one.

### 4. Integration snapshots stay verified-revision gated

The daemon integration snapshot gate remains `head == last_verified_rev`
(the safety property "declarations only from a verified revision" is kept,
not loosened to `last_applied_rev`). Because verified now advances as soon as
always-on hosts verify, absent intermittent clients no longer hold the
snapshot or integration workers back. An already-loaded snapshot keeps running
while an always-on outage later blocks advancing a new verified revision; a
new verified revision swaps the snapshot atomically as before.

### 5. Late returning intermittent host: catch-up to head

When the revision is unchanged, `last_verified_rev == head`, a completed
rollout record exists for `head`, and the only drifted hosts are intermittent,
the next sync cycle catches the returning host up directly to the head's
declared closures:

- only those hosts are built/activated/health-verified; before-hosts and
  after-hosts integration phases are **not** executed again;
- no new rollout state, plan hash or authority epoch is created, and the saved
  rollout's `phase` stays `completed` (and revision/plan/plan_hash/authority
  epoch/started_at/plan snapshot/integrations are unchanged);
- existing saved rollout host entries are updated (`pending`/`unreachable` ->
  `deployed`/`rolled_back`/`failed`, closures, health, detail, timestamps);
  if the saved rollout has no entry/does not match the host, the host is
  deployed without creating or modifying a rollout record;
- pull-executed targets reuse the saved rollout's plan hash/revision/authority
  epoch and per-host sequence watermarks as permit context, with a merge store
  that persists only the returning hosts' entries/permits/watermark while
  preserving the completed rollout's phase/plan; crash mid-catch-up resumes
  from the saved host state on the next cycle;
- on settled success the host's health is recorded and `record_deployed(head)`
  plus the verified predicate run (`record_success` updates the same verified
  revision without duplicating history); if another selected host keeps the
  fleet unsettled (for example an offline always-on host), the deploy does not
  claim applied/verified, leaves the in-progress retry marker set and clears
  nothing. A late success or failure never rewinds
  `last_verified_rev`/`verified_history`, never auto-rolls back always-on
  hosts, and never turns the completed rollout record into a failed or
  in-progress rollout. On failure the cycle records failure/backoff, reports
  the failed host, records the failed/rolled-back host entry, and re-establishes
  the durable `in_progress` retry marker so the fast path cannot report a
  false applied/verified result after backoff expires; the next cycle retries
  full reconciliation/catch-up, and success or a new head clears the marker.
  There is no integration rollback path.

Non-intermittent drift or a changed revision uses the normal rollout path.

### 6. Status visibility

`SyncHostStatus` gains `availability` and `pending` (with serde defaults:
`always-on`, `false`), and a defaulted `detail` carrying the reachability
reason (`Unreachable`/`Misconfigured` detail or `deferred: ...`) separately
from `error` for declared-closure failures; `HostStateEntry` gains optional
`availability` and `pending`. `nod sync status` shows per-host availability
and distinguishes pending/absent intermittent hosts from blocking
always-on/misconfigured hosts and failed hosts, rendering reachability detail
under the host. `SyncState` schema remains version 3; availability is read
from the current host profile, not persisted in state.

## Alternatives considered

- **Shorter `gone_after_secs`:** still time-based and still wrong in both
  directions: a laptop asleep longer than the window is labelled gone, while
  a server offline for a short time blocks beyond what the window implies; it
  cannot distinguish a laptop from a server.
- **Reachable-only verification:** never verifies when a client is asleep, so
  the integration snapshot and verified history stall exactly as in v7.0.0.
- **Gate the daemon snapshot on `last_applied_rev`:** publishes unverified
  declarations and breaks the safety property that a verified revision is the
  only source of rollout-coupled declarations.
- **Encode availability in roles/tags:** free-form metadata is not a typed
  contract, is easy to misspell or omit, and overlaps with selection labels.

## Consequences

- A sleeping client is pending, not blocking; the fleet's verified marker and
  daemon integration snapshot advance as soon as always-on hosts verify.
- An always-on host that is offline, missing, stale/unhealthy or misconfigured
  still blocks verification and rollback verification regardless of duration;
  it must return or be removed/reclassified.
- A present intermittent host with an observed defect (misconfigured,
  failing, unhealthy, stale) still blocks; absence is never evidence of
  health.
- Late returns converge without a new rollout/authority epoch and without
  rewriting verified history; `nod sync status` exposes availability and
  pending vs blocking/failed state.
- Additive machine-surface change: `sync status` DTOs gain optional/defaulted
  fields and schema snapshots change; old JSON remains accepted.
- Compatibility note: older coordinators reject `config.nod.availability`
  because `NodConfig` is strict (`deny_unknown_fields`). Upgrade the
  coordinator/daemon before rolling out a nixfiles revision that declares
  `availability`, or it will fail config deserialization for that host.

## Limits and edge cases

- Verified means "always-on hosts observed healthy; absent intermittent hosts
  were absent", not that a sleeping laptop has been proven healthy.
- A permanently decommissioned client declared `intermittent` stays silent
  rather than blocking; retire it from selection to stop tracking it.
- Late catch-up failure does not roll back always-on hosts or integrations
  that already completed for the verified revision; it backs off and retries.
- A saved completed rollout with a mismatched/absent host entry deploys the
  host without touching rollout state. For a pull-executed target, no
  coordinator-side watermark is persisted in that case: the target may accept
  the catch-up permit sequence (for example 1) while the next normal rollout
  starts from saved watermark 0, so the target can reject one permit with
  `gitops.permit_stale_sequence`. That failed rollout persists the advanced
  watermark and the following retry issues the next sequence and succeeds.
  This is bounded to one normal-rollout retry cycle and never creates or
  corrupts a rollout entry; hosts with a matching saved entry keep their
  watermark across catch-up.
- `gone_after_secs` no longer waives anything; operators relying on it to
  hide long-offline servers must select/reclassify them explicitly.
