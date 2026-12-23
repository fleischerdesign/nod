# ADR-061: Tamper-Evident Signed Audit Chain and Verification

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-003 (deployment state machine / observability), ADR-013 (automatic deployment audit recording), ADR-051 (governance policy and actor audit)
- **Related:** ADR-048 (daemon runtime), ADR-058 (agent actors), ADR-060 (private state layout), ADR-068 (audit forwarding), [signed-audit-chain.spec.md](../spec/signed-audit-chain.spec.md)

## Context

Audit v3 entries were plain JSONL written to a per-user history file (and
later a daemon-private file) with no integrity protection. Anyone able to
write the file could edit a deployment outcome, reorder entries or truncate
the tail, and `nod audit` had no way to detect it. Audit entries also carried
only an actor, not the full actor chain or the request/plan/approval context
needed for correlation across nodes (I6), and CLI-only mutating commands were
not recorded at all. H4 made the daemon log tamper-evident and verifiable;
I6 extended entries and started forwarding signed records.

## Decision

### 1. Entry format version 5

`AuditEntry` schema version `AUDIT_ENTRY_VERSION = 5` carries the existing
fields (`at`, `host`, `operation`, `outcome`, optional `revision`,
`duration_ms`, `detail`, `actor`, `run_id`) plus:

- `actor_chain: Vec<Principal>` for platform/peer/delegated operations;
- `correlation_id: Option<String>`;
- `executor`, `capability`, `plan_hash`, `approval_id`;
- signed fields `version`, `seq`, `prev_hash`, `hash`, `signature`, `key_id`.

`operation` is an open validated `AuditOperation` (trimmed, non-empty,
<=128 chars, no whitespace/control characters); typed constructors cover core
operations (`deploy`, `rollback`, `sync`, `provider`, `reconcile`, `agent`,
`approval`, `store`, `cli`, `command`, `policy`, `identity`, `authority`,
`audit`) while plugins/CLI capabilities may record any validated id. All
public timestamps remain RFC 3339 UTC.

### 2. Hash chain and Ed25519 signatures

The daemon-private store writes `<state-dir>/private/audit.jsonl` (mode
`0600`) under a mutex plus `flock` on `<state-dir>/private/audit.lock`,
appending one canonical JSON line and calling `sync_data`. On first start it
generates an Ed25519 signing key in `<state-dir>/private/audit.key` (mode
`0600`) and publishes the verification key document at
`<state-dir>/audit.pub` (mode `0644`, version 1, `algorithm: "ed25519"`,
`key_id`, `public_key` hex).

For each entry:

- `seq` starts at 1 and increments; `prev_hash` is the fixed 64-zero genesis
  hash for the first entry and the prior entry's `hash` thereafter.
- `hash` is SHA-256 over the canonical JSON of the entry's signed fields
  (`version`, `seq`, `prev_hash`, `key_id`, timestamp, host, operation,
  outcome, optional fields, actor/actor_chain) excluding `hash` and
  `signature`.
- `signature` is Ed25519 over the hash bytes; `key_id` is the SHA-256 hex of
  the public key.
- After each append the store writes a signed head anchor
  `<state-dir>/private/audit.head` containing `{version, seq, hash, key_id,
  signature}` to detect tail truncation. Entry text fields are size-bounded
  before writing.

`AuditService` (daemon) assigns the timestamp and actor fields, clears any
caller-supplied signed fields before signing, rate-limits audit records to
100/s per process with `rate_limited` on overflow, and enqueues each signed
entry into the offline forwarding service when configured (ADR-068).

### 3. Verification

`nod audit --verify` requires a running local daemon and calls the
`audit.verify` control method. Verification walks entries in file order and
checks parseability, signed-field presence, version 5, contiguous sequence
numbers, `prev_hash` linkage, `key_id`, recomputed `hash`, Ed25519 signature,
and the head anchor (missing head, head mismatch or head ahead of the log
means truncation/tamper). It returns `{valid, entries, first_invalid?}` with
stable reasons (`corrupt_entry`, `missing_signed_fields`, `unsupported_version`,
`reordered_or_duplicate`, `sequence_gap`, `prev_hash_mismatch`, `key_id_mismatch`,
`hash_mismatch`, `signature_invalid`, `head_invalid`, `truncated`,
`head_mismatch`, `missing_head`). Human output shows the first invalid index,
sequence and reason; the machine envelope uses operation `audit_verify`.

### 4. Storage location and CLI-only commands

The signed log lives only at `<state-dir>/private/audit.jsonl` (private
`0700`/`0600`); legacy per-user JSON history files and shared audit files are
not used. Embedded CLI (no daemon) falls back to the same private layout only
when no mandatory system policy is active (ADR-060); a mandatory system policy
makes daemon-backed audit required and unavailable audit fails closed
(`audit.unavailable` at policy refusal level / preflight). `nod audit` reads
via the daemon-first signed store; human output includes actor and run id.

`audit_cli_command` records mutating CLI-only leaves as `AuditOperation::cli()`
with the actor and detail naming the CLI capability id and effect class; with
a mandatory system policy an audit write failure fails the command, otherwise
it is logged as a warning.

## Consequences

- Modification, reordering, deletion or tail truncation of the audit log is
  detectable by `nod audit --verify` without trusting the file writer.
- Entries carry enough context (actor chain, correlation id, executor,
  capability, plan hash, approval id) to follow an operation from requester to
  executor and across forwarded batches.
- The signing key stays in private state; operators and auditors only need
  the public key document and log to verify.
- The daemon is required for `--verify`; there is no honor-system local verify
  without the managed identity, and the CLI cannot fabricate or silently drop
  privileged audit entries.
- One signing key per state directory; rotating it (a future enhancement) must
  preserve verification of older entries, so key id is stored on every entry.

## Rejected alternatives

- **Plain JSONL with a checksum** — an attacker who can append can recompute a
  checksum; asymmetric signatures are needed for verifiability by third parties.
- **Reuse the node identity key as audit key** — one compromised key would
  affect both transport identity and audit integrity; the audit key is
  separate, private and published only as a public key.
- **Store the chain head only in the log** — tail truncation would go
  undetected; a separately signed head anchor detects it.
- **Write audit entries from clients with their own signatures** — clients do
  not hold the daemon's audit key and could claim arbitrary timestamps/actors;
  the daemon assigns them and signs centrally.
- **Keep a legacy per-user history file for compatibility** — dual logs split
  the truth and leave an unverified path; the current layout replaces it.

## Implementation

`domain/audit.rs`, `domain/ports/audit_store.rs`,
`application/audit.rs`, `infrastructure/state/audit_store.rs`
(`PrivateAuditStore`, `LocalAuditStore`), `infrastructure/state/daemon_audit.rs`,
`commands/audit.rs` (`--verify`), `node/local_api.rs`
(`audit.record|list|verify|info`), `nod-node::daemon::runtime.rs` and
`commands/cli_policy.rs`. See
[signed-audit-chain.spec.md](../spec/signed-audit-chain.spec.md).
