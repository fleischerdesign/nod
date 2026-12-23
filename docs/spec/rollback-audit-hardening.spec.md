# Spec: Audit Error Propagation, Rollback Fleet Semantics, Generation Flag (B2-B4)

**Module (current):** `crates/nod-infrastructure/src/state/audit_store.rs`,
`crates/nod-application/src/use_cases/rollback.rs`,
`src/commands/rollback.rs`, `src/config/options.rs`.
**References:** ADR-003 (observability), ADR-006 (target selection),
ADR-061 (signed audit chain). **Historical note:** original paths
(`src/infrastructure/storage/json_audit_store.rs`) were replaced by the
daemon-private signed audit store; the acceptance criteria remain binding.

## B2 — Audit persistence must not silently lose outcomes

### Problem (audit BLOCKER B2)
The original JSON audit store swallowed read errors and ignored write errors,
recording success even when disk-full/permission/IO failures discarded the
outcome. `AuditStorePort::record` returns `Result<(), NodError>` so persistence
failures propagate.

### Acceptance Criteria
- **AC-B2.1** — Append/record returns a typed error on read/write failures
  (never silently swallowed).
- **AC-B2.2** — `record` propagates the append/signing/storage error instead
  of unconditionally returning `Ok(())`.
- **AC-B2.3** — Corrupt existing history is **not** silently truncated and
  overwritten; it surfaces as an error and is preserved for inspection.
- **AC-B2.4** — Tests cover successful append/readback, unreadable/unwritable
  or unwritable path yielding `Err` from `record`, and corrupt input
  yielding an error rather than truncation. Missing files read as empty
  history.

Current implementation: `PrivateAuditStore` (daemon) and `LocalAuditStore`
(lazy embedded fallback) validate sizes, sign/hash each entry, append with
`flock` + `sync_data` and fail on corrupt lines or I/O; the daemon-first
wrapper adds preflight availability checks.

## B3 — Rollback must not silently operate on a subset of the matched fleet

### Problem (audit BLOCKER B3)
`rollback.rs` selected via the plural selector and then used `targets[0]`;
rolling back `--all` on a fleet silently rolled back only one host.

### Decision
Rollback supports **exactly one host** (`TargetSelection::select_exact_one` /
catalog scope `single_host`). Matching 0 or >1 hosts is an error; no silent
truncation. The CLI help and specs state single-host semantics.

### Acceptance Criteria
- **AC-B3.1** — The rollback command resolves exactly one target and errors on
  0 or >1 matches.
- **AC-B3.2** — Multi-match reports a clear error ("rollback supports exactly
  one host target ..."), never a silent `[0]` selection.
- **AC-B3.3** — `--all`/`--tag`/`--role` remain accepted but the single-target
  rule is enforced; help text states one host.
- **AC-B3.4** — Tests cover single match success, multi-match error and empty
  match error.

## B4 — Remove the inert `--generation` flag

### Decision
The flag promised generation-targeted rollback that does not exist; it was
removed rather than left inert. The rollback `commands::rollback::execute`
signature has no generation parameter.

### Acceptance Criteria
- **AC-B4.1** — No `generation` field exists on `Commands::Rollback`.
- **AC-B4.2** — `main.rs` does not destructure/forward a generation flag.
- **AC-B4.3** — Help/spec text does not advertise `--generation`.
- **AC-B4.4** — CLI parsing tests reflect the removed field.

## Out of Scope
- Fleet rollback (multi-host) — future feature; B3 only prevents silent
  truncation.
- Generation-targeted rollback — future feature; B4 removed the inert flag.

## Verification (all gates must pass)
- `cargo test` — existing + new B2/B3/B4 tests pass.
- `cargo clippy --all-targets -- -D warnings` — zero warnings.
- `cargo fmt --check`.
