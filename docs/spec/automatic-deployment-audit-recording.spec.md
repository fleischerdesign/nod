# Specification: Automatic Deployment Audit Trail Recording

## Status
Updated (ADR-013; signed v5 audit chain per ADR-061)

## Motivation
Deployments performed with `nod switch`, `nod test`, `nod boot`, and
`nod rollback` must automatically record their outcomes into the persistent
audit trail, allowing operators to inspect fleet history via `nod audit`.
The current trail is the daemon-private signed chain at
`<state-dir>/private/audit.jsonl` (ADR-061), not a per-user JSON history file.

## Acceptance Criteria

### AC1: Composition Root Default Binding
- `nod-engine::wiring` must bind the default daemon-first audit store
  (`DaemonAuditStore`) as `AuditStorePort` on the constructed `AppContext`.
- Without a mandatory system policy the embedded fallback is the same
  daemon-private signed layout (`LocalAuditStore`), opened lazily; with a
  mandatory system policy an unavailable daemon fails closed.

### AC2: Lifecycle Execution Recording
- `application::use_cases::deploy_fleet` records each completed, rolled back,
  or failed host into the audit store when `dry_run` is false.
- When `dry_run` is true, no entries shall be recorded to the audit store.
- Entries carry actor, run id, per-host duration and the operation outcome.

### AC3: Rollback Execution Recording
- The rollback path records the targeted host with outcome `"rolled_back"`
  into the audit store upon successful rollback.

### AC4: Error Propagation and Preflight
- A destructive operation performs an audit preflight before mutating; a
  persistence error from recording propagates as a typed error instead of
  being silently swallowed (daemon-backed stores check availability before
  destructive actions; a mandatory system policy makes failures fatal).
- Signed entries are hash-chained and Ed25519-signed by the daemon audit key.

### AC5: Quality Gate
- 100% test pass on `cargo test`.
- Zero warnings under `cargo clippy --all-targets -- -D warnings`.
- Code format verified by `cargo fmt --check`.
