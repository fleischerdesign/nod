# ADR-086: Retry Failed `store.pull` Journal Records Under the Same Idempotency Key

- **Status:** Accepted
- **Date:** 2026-12-28
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface), ADR-079 (signed pull permits and target pull execution), ADR-084 (store-path distribution), ADR-085 (restart-safe activation, rollback, journal recovery and stale rollout reconciliation)
- **Related:** [store-path-distribution.spec.md](../spec/store-path-distribution.spec.md), [ssh-free-execution-and-routing.spec.md](../spec/ssh-free-execution-and-routing.spec.md), [store-distribution.md](../operations/store-distribution.md)

## Context

During the nod 6.0.2 rollout and revert, a single transient `store.pull`
failure could poison automatic GitOps retries for 24 hours
(`retention_secs = 86400`). Successful GitOps pulls carry deterministic
idempotency keys derived from the target, path and closure digest:
`gitops-deploy:<host>:<path_token>:<digest16>:<sources_token>`,
`gitops-pull:<path_token>:<digest16>:<sources_token>` for executor-local
pulls, and `<key>:local-request` on the outer capability request. Pull
permits use deterministic `gitops-permit*` keys.

Two journal layers retained the failure:

- The inner `StoreDistributionService::begin_pull` journal recorded the pull
  as `JournalState::Failed` and, on a retry with the same key and request
  digest, returned the recorded typed error instead of re-executing.
- The outer `LocalCapabilityHandler::begin_journal` journal recorded the
  capability request as `JournalState::Failed` and replayed it as
  `capability.idempotency_replay_failed`.

The executor-local pull path also appended `:local-request` to the key for its
outer capability request while generating a fresh UUID operation id per call,
so a matching idempotency key could hit `IdempotencyConflict` before any
failed-record semantics ran.

A transient source outage, disk-space condition, restart or rollback
therefore left the same closure blocked until the 24-hour retention expired
or an operator edited the operation journal. Re-running the same GitOps
deployment could not recover even after the underlying condition cleared.

## Decision

### 1. Focused domain transition

`OperationJournal::restart_failed(operation_id, now)` in
`crates/nod-domain/src/idempotency.rs` is the only new state transition:

- It accepts only `JournalState::Failed`; any other known state returns a
  typed `JournalError::InvalidState` and an unknown operation id returns
  `JournalError::NotFound`.
- It transitions the existing record to `JournalState::InProgress`, clears
  `result` and `error`, refreshes `recorded_at` and `expires_at` from the
  journal retention window, and preserves `operation_id`, `idempotency_key`,
  `peer` and `capability`.
- It mutates the existing entry in place and never creates a duplicate
  operation record. The ordinary `begin` behavior for `Completed`,
  `Cancelled`, `InProgress` and key/operation conflicts is unchanged.

### 2. Inner pull journal retry

In `StoreDistributionService::begin_pull`
(`crates/nod-application/src/store_path/pull.rs`), when `OperationJournal::begin`
returns `JournalOutcome::Duplicate(record)` with `record.state == Failed`,
the pull holds the existing journal lock, calls `restart_failed` on the
record, saves the journal, registers the operation id in `active_ops` and
returns `PullBegin::Proceed(Some(PullJournalKey { operation_id }))`. The pull
then executes the existing `pull_inner` path, including staging resume,
cleanup and verified re-download; no recorded error is replayed.

Preserved semantics:

- `Completed`: replays the recorded `StorePullReport` with
  `idempotent_replay = true` and no source refetch.
- `Cancelled`: still returns `store.cancelled` without refetching.
- Live `InProgress` (same process, active operation): still returns
  `store.busy`.
- Stale `InProgress` (for example after a crash): still resumes under the
  same key while staged chunks remain.

### 3. Outer capability journal retry

In `LocalCapabilityHandler::begin_journal`
(`crates/nod-infrastructure/src/execution.rs`), when a duplicate record is
`JournalState::Failed`, it is reopened **only** when both the recorded
capability and the incoming request capability are `builtin::STORE_PULL`.
Under the existing journal lock the record is reopened with `restart_failed`,
the journal is saved, and `begin_journal` returns `Ok(None)` so
`execute_capability` proceeds through normal `execute_inner`. The advertised
capability check still runs before `begin_journal`, and `execute_inner`
still performs policy/authorization, argument validation, trust checks,
closure verification and the pull itself.

All other capability failures stay fail-closed: a failed record for
`exec.activate`, `exec.command`, or any other capability continues to replay
`capability.idempotency_replay_failed` with the recorded message. Completed
`store.pull` results still replay their recorded JSON result with zero
duration; `Cancelled` and `InProgress` handling is unchanged.

For executor-local `store.pull` requests
(`ExecutionRouter::pull_closure_locally`), the outer capability request
operation id is derived deterministically from the local request key,
closure, digest and ordered sources (`store_pull_local:<blake3>`) so retries
are duplicate requests under the same key instead of fresh random operation
ids that would conflict with the retained failed record.

### 4. Security and idempotency boundaries

- The journal lock and save-before-execute ordering are unchanged at both
  layers; concurrent retries either observe the reopened `InProgress` record
  as busy or replay the completed result.
- A different `operation_id` reusing an existing idempotency key still fails
  with `IdempotencyConflict`; reopening does not weaken key/operation binding.
- Re-execution is not a replay bypass: policy, approvals, capability effective
  checks, source trust/identity, closure signatures/digests and disk/staging
  preflight all run again, and staging resume/cleanup uses the existing
  verified state.
- `result` and `error` are cleared on reopen so a subsequently completed
  retry cannot expose stale failure details, and the retention window restarts
  from the retry timestamp.
- No configuration fields, protocol messages, catalog operations or wire
  schemas change; catalog/MCP counts remain unchanged.

## Consequences

- A transient `store.pull` failure no longer blocks the same closure for the
  24-hour journal retention window; the next GitOps deployment, pull permit or
  local pull attempt with the same key can recover automatically.
- Completed replay, cancelled replay, live busy and stale resume semantics for
  `store.pull` remain intact, and failed replay for every other capability
  remains fail-closed.
- Domain, application, infrastructure and GitOps-level regression tests cover
  the new transition, inner retry with a deterministic `gitops-deploy:...`
  key, outer capability retry, policy re-authorization and unchanged failure
  replay for other capabilities.

## Honest limits

- Only failed `store.pull` records are retryable. A failed `exec.activate`,
  `exec.command` or other capability record still requires explicit handling
  or retention expiry.
- Reopening applies only to a duplicate matching `operation_id` and
  `idempotency_key`. Executor-local `store.pull` requests derive their
  operation id deterministically so retries are duplicates under the same
  key; other callers that reuse an idempotency key with a fresh operation id
  still receive `IdempotencyConflict` and are not rewritten by this decision.
- This ADR introduces no automatic background retry loop; callers still
  drive retries under their existing GitOps/rollout or CLI retry behavior.
- If the process crashes after a failed record is reopened to `InProgress`,
  normal startup recovery (ADR-085) or stale in-progress resume applies; no
  new crash-recovery log is introduced.
- Reopening re-executes the full pull rather than resuming from the exact
  failed step; verified staged chunks and local store paths are reused by the
  existing delta/staging logic, but closure/metadata planning runs again.
