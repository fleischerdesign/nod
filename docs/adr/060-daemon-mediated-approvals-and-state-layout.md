# ADR-060: Daemon-Mediated Approvals and the Private/Shared State Layout

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-051 (governance policy, approvals and actor audit), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-058 (agent credentials), ADR-059 (policy composition), ADR-061 (signed audit chain), ADR-068 (platform approval assertions), [approvals-and-state-layout.spec.md](../spec/approvals-and-state-layout.spec.md)

## Context

ADR-051 stored approvals in a shared `<state-dir>/approvals.json` (version 1)
guarded by a blocking `flock` on `<state-dir>/approvals.lock`, so a requester
could both write and consume an approval with only file-system group access.
That layout let the approval file sit in the group-writable directory, offered
no pending-request workflow for cross-user approval (a requester asking another
user to approve), and made it hard to keep approval consumption, consumed
platform assertions and request state atomically consistent. H3 moved approval
administration behind the local daemon and separated daemon-private state from
shared operational state; I6 extended the same private store with consumed
platform-signed approval assertions.

## Decision

### 1. Daemon-mediated approvals and requests

`application::approval::ApprovalService` owns validation and approver
authority; the persistence adapter owns the atomic document. It supports:

- Direct approval creation by an approver (`nod approve --capability ...`)
  and approval of a pending request by id (`nod approve --request <id>`).
- Pending request creation by a requester, exposed as the catalog operation
  `approval_request` and through `nod approve` callers/control method
  `approval.request`. A request stores requester actor, capability, optional
  plan hash, reason, creation/expiry time and `pending`/`approved` status.
- Request approval validates that the request is still pending and unexpired,
  that the approver is not the requester (`SelfApproval`), that the approver
  actor matches the active policy's approvers, and that capability/plan scope
  supplied at approval time matches the pending request. Approving a request
  transitions it atomically and creates an approval with the same id.
- Approval creation requires a loaded policy; the actor must match a policy
  `approvers` pattern (system policy wins when present, per ADR-059).
- TTL defaults to 900 s and must be within 1..=604800 s (7 days). Pending
  requests are bounded (20 per requester, 200 per store).
- An approval is single-use and atomically validated/consumed at the point of
  use. Validation order: existence, unused, unexpired, capability match, plan
  hash equality, approver pattern in active policy, approver distinct from
  requester (same identity includes agent identity, ADR-058).
- Capability and plan-hash rules derive from catalog descriptor metadata
  (`ApprovalTargetPolicy`): `deploy_apply`, `sync_apply` and `integration_apply`
  require a plan hash; `rollback_apply` and `integration_rollback` forbid one;
  open/plugin operation ids accept an optional plan hash and reject empty
  values. Operations that do not accept approvals are refused with
  `unsupported_capability`.
- Plan verification always runs before approval consumption; a bad plan hash
  cannot burn a valid approval.
- Platform-signed approval assertions are verified and consumed once in the
  same private persistence layer (`consumed_assertions`), with the assertion's
  approval id, capability, plan hash, expiry and consumption time (ADR-068).
- Stable error reasons map to `policy.approval_invalid` details (`not_found`,
  `used`, `expired`, `capability_mismatch`, `plan_mismatch`, `not_approver`,
  `self_approval`, `unsupported_capability`, `plan_required`,
  `plan_unsupported`, `invalid_ttl`, `pending_limit`, `policy_required`,
  `invalid_input`, `unavailable`, `io`, and platform assertion reasons such as
  `requester_mismatch`, `invalid_signature`, `unknown_anchor`).

The approvals store is the daemon-private document
`<state-dir>/private/approvals.json` (format version 3, mode `0600`, atomic
temp-file + rename, daemon single writer) holding approvals, requests and
consumed assertions. There is no shared-file approval store, no
`approvals.lock` and no legacy migration path; a legacy layout file is
rejected.

### 2. Daemon-first with embedded fallback

`DaemonApprovalStore` consumes approvals through the local daemon control
methods (`approval.consume`, `approval.create`, `approval.list`) and falls
back to the same private-store layout only when the daemon is unavailable and
no mandatory system policy is loaded. With a system policy (ADR-059), an
unavailable daemon fails closed with `daemon.unavailable`. Programmatic
cross-user use happens through the daemon: an operator approves a pending
request, the requester consumes it, and both actors/actions are audited.

### 3. Private/shared state layout

One current on-disk layout is supported:

| Path | Mode | Contents |
|---|---|---|
| `<state-dir>` root | `0750` | not group-writable, so group members cannot rename the private directory |
| `<state-dir>/private` | `0700` | daemon-only state |
| `<state-dir>/private/node.key` | `0600` | node Ed25519 private key (or configured identity key path) |
| `<state-dir>/private/identity-state.json` | `0600` | enrollment/trust/rotation/revocation state |
| `<state-dir>/private/operation-journal.json` | `0600` | bounded idempotency journal |
| `<state-dir>/private/approvals.json` | `0600` | approvals, pending requests, consumed assertions |
| `<state-dir>/private/agents.json` | `0600` | hashed agent credentials |
| `<state-dir>/private/audit.jsonl`, `audit.key`, `audit.head`, `audit.lock` | `0600` | signed audit chain, key, head anchor and lock |
| `<state-dir>/private/authority-state.json` | `0600` | authority epoch, desired-state revision, lease |
| `<state-dir>/private/platform-policy.json` | `0600` | signed platform policy layer |
| `<state-dir>/private/pull-permits.json` | `0600` | target pull-permit queue, result/latest state and watermark (ADR-079) |
| `<state-dir>/audit.pub` | `0644` | public audit verification key document |
| `<state-dir>/shared` | `2770` (setgid) | group-writable operational state |
| `<state-dir>/shared/state.json` | `0660` | reconciler state document |
| `<state-dir>/shared/gitops-rollout.json` | `0660` | persisted GitOps rollout state (ADR-078) |
| `<state-dir>/shared/sync.lock` | `0660` | GitOps writer PID lock |
| `<state-dir>/shared/runtime.lock` | `0660` | daemon runtime-instance PID lock |
| `<state-dir>/shared/events.jsonl` (+ `.1..3`) | `0660` | event journal, rotated at 8 MiB |
| `<state-dir>/shared/integrations/` | `2770` | provider state/ownership/lock files (`0660`) |
| `<state-dir>/shared/coordinator-state.json` | `0660` | coordinator observation snapshot |
| `<state-dir>/shared/artifacts/` | group-writable | content-addressed artifact cache (default under `shared`) |

Atomic writes use a unique temporary file in the same directory followed by
rename; shared files always get `0660` regardless of umask and private files
`0600`. Old pre-layout files at the state root (`state.json`, `sync.lock`,
`events.jsonl`, `approvals.json`, `approvals.lock`, `providers/` (legacy root)
`shared/approvals.json`) are detected and rejected; operators must migrate out
of band.

## Consequences

- Approval creation, request and consumption are serialized and atomic in one
  daemon-owned document; two concurrent consumers cannot both succeed.
- Cross-user approval works without granting either user write access to the
  private directory: both go through the daemon socket with peer credentials.
- Credential, approval, audit and identity material is no longer readable by
  the shared-state group; shared state remains accessible to the service group
  for observation and provider coordination.
- A mandatory system policy closes the embedded fallback: without the daemon
  there is no way to consume approvals, so the operation fails closed.
- The legacy shared approval file and migrations are gone; tests reject old
  layouts rather than guessing.

## Rejected alternatives

- **Keep a shared-file approval store for embedded use** — it puts approval
  authority in a group-writable file and creates two implementations; the same
  private layout is reused for the documented fallback instead.
- **Let the daemon hold approvals only in memory** — a daemon restart would
  lose pending requests and used-approval state, allowing replay; private
  persistence keeps single-use semantics across restarts.
- **Require a quorum or multi-approver workflow now** — out of scope for this
  milestone; single distinct approver is enforced and the approver patterns /
  request model leave room for a later extension.
- **Allow self-approval when the actor has another role** — identity, not
  role count, determines separation of duties; `same_identity` rejects the
  same user or same agent identity.
- **Let a caller choose the capability/plan on consume without checking the
  approval binding** — approvals would become bearer tokens for any
  destructive operation; binding is validated on both creation and consumption.

## Implementation

`domain/ports/approval_store.rs`, `application/approval.rs`,
`application/governance.rs` (`enforce_destructive`),
`application/operations/approval.rs`, `infrastructure/state/approval_store.rs`,
`infrastructure/state/shared.rs` (layout, atomic writers),
`infrastructure/state/daemon_approval.rs`, `commands/approve.rs`,
`node/local_api.rs` (`approval.create|request|list|consume`) and
`commands/daemon.rs` (wiring). See
[approvals-and-state-layout.spec.md](../spec/approvals-and-state-layout.spec.md).
