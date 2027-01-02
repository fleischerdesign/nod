# ADR-051: Governance Policy, Approvals, Plan Binding and Actor Audit

> **Accepted amendment (Policy v2, CFG-5a, 2027-01-02, maintainer direction;
> see [spec §23](../spec/nix-configuration-layer.spec.md#23-cfg-5-implementation-contract--policy-v2-commit-approvals-and-audit)):**
> the configuration layer (ADR-095 revision 2) requires rules that can also
> match the resolved option path and surface, not only hosts/tags/roles.
> Policy v2 rules gain optional `surfaces` (open surface ids/globs) and
> `option_paths` (patterns over resolved `OptionPath` segments, for example
> `services.nginx.*` or `boot.*`). Matching runs on paths and systems resolved
> from the proposal, never on the words typed. First-match order, fail-closed
> parsing, default effect and "a restricted scope never matches an empty host
> set" stay unchanged; v1 documents ignore `config` and keep byte-identical
> decisions. `config_propose` (branch write) stays separate from commit/merge
> and apply capabilities; `config_commit` approvals bind the bare 64-hex
> `ProposalDigest` while apply keeps binding the ADR-076 plan hash. CFG-5a
> implements this amendment for config write operations and records one signed
> audit entry per version-2 config commit; apply-side Policy v2, structured
> audit v6 and forms/service integration remain deferred (spec §23).
>
> Trigger recorded: maintainer direction 2027-01-01 (autonomous roadmap
> execution; own operations: existing nixfiles fleet) — recorded as
> maintainer direction, not as a verified need; nixfiles use of Policy
> v2/approvals is unverified. Honest caveat: this ADR refuses self-approval,
> so a single-maintainer fleet can only use `require_approval` with a second
> local identity, weakening the own-operations claim more than CFG-4 did.
> Implemented CFG-5a details: effect-dependent v2 path/system matching
> (allow requires every path within a pattern and every scoped system;
> deny/require_approval matches any overlapping path or scoped system),
> `config_commit` approvals bind the bare 64-hex `ProposalDigest`, agent
> approvers are refused for `config_*` capabilities with reason
> `agent_not_allowed`, and one signed audit entry (`operation = config`,
> `outcome = committed|failed`, bounded redacted canonical JSON detail) is
> recorded per version-2 config commit; signed audit format v5 and approval
> store v3 are unchanged. Apply-side Policy v2, structured audit v6 and the
> global agent-approval ban defer to CFG-5b.
>
> **CFG-5b-1 amendment implemented off by default on `develop` (2027-01-02; maintainer direction 2027-01-01,
> autonomous roadmap execution — recorded as maintainer direction, not as a
> verified need; nixfiles use of Policy v2/approvals/apply gate unverified;
> maintainer continued autonomous execution 2027-01-02; self-approval caveat
> unchanged):** apply-side Policy v2 for `deploy_apply` derives its subject
> from the gate record bound by `GitOpsPlan.plan_hash`, keeps one deploy
> approval bound to that existing plan hash, records one signed v5 audit entry
> (`operation = config`, `capability = deploy_apply`), and extends the
> agent-approver refusal to every capability with reason `agent_not_allowed`.
> Structured audit v6/ADR-061 amendment, the ADR-091 gate-digest wire field,
> forms/descriptor metadata, `secret` value kind and service integration defer
> to CFG-5b-2–5e; no new ADR. Contract: spec §23.2 F1–F6. ADR-060 (approvals
> v3) and ADR-061 (audit v5) stay unchanged.

> **Historical note (I8/I9):** SSH transport, `SshProfile`, and agentless/target-kind modes were removed by the Iroh migration; current remote transport is the nod node protocol over Iroh (optional TLS fallback). SSH references below are historical context. Approvals moved to the daemon-private `approvals.json` v3 with requests/assertions, policy became a strict system/local/platform conjunction with fail-closed reload, and audit became the signed v5 chain — see ADR-058–061.

- **Status:** Accepted
- **Date:** 2026-12-22
- **Deciders:** maintainers
- **Refines:** ADR-047 (machine interface contract), ADR-048 (daemon runtime and control protocol)
- **Related:** ADR-052 (enforceable daemon ownership), ADR-054 (rollout gates and maintenance windows), [governance-policy.spec.md](../spec/governance-policy.spec.md)

## Context

The capability catalog (ADR-047) makes every machine-facing operation callable
from the CLI, MCP and the daemon, but it only classifies operations by effect.
It does not answer who may invoke a capability, on which resolved hosts, with
what blast radius, or whether a destructive operation matches the plan an
operator reviewed. Audit entries record what happened but not the authenticated
actor or the run identifier that connects an audit row to its event stream.

Production fleets need granular, configurable governance without a second
implementation per adapter: one policy engine evaluated in the application
layer for CLI, MCP and daemon activities, approvals bound to a plan digest, and
identity recorded in audit entries.

## Decision

### 1. Pure governance domain and OS identity adapter

`domain/actor.rs` defines `Actor { uid: u32, user: String, groups: Vec<String> }`
and pattern matching for `*`, `user:<name>`, `uid:<n>` and `group:<name>`.
`Actor::unknown()` is the dependency-free placeholder; it matches only `*`.
Two actors are the same identity when their `uid` or `user` match.

`domain/governance.rs` defines the policy document, windows, decisions and
deterministic plan digests. It has no I/O. `infrastructure/identity.rs` is the
only adapter that reads the OS identity: the current process uses `geteuid`,
`getpwuid_r`, `getgroups` and the primary group; control-socket peers resolve
through the same `uid` lookup. `infrastructure/config/policy.rs` reads and
validates a TOML policy file.

### 2. Policy document

A policy is a TOML document with `deny_unknown_fields`, version `1`, a default
effect (`allow`, `deny` or `require_approval`), `approvers` actor patterns and
an ordered list of rules:

| Field | Meaning |
|---|---|
| `id` | Unique non-empty rule identifier |
| `actors` | Non-empty list of valid actor patterns |
| `capabilities` | Non-empty list of capability globs (`*` supported) |
| `scope` | Optional host restriction: `hosts` globs, `tags`, `roles` |
| `effect` | `allow`, `deny` or `require_approval` |
| `require_plan` | Require a plan hash for destructive operations (default `false`) |
| `max_hosts` | Maximum resolved host count |
| `windows` | Maintenance windows; empty means always open |
| `canary_hold_secs` | Minimum canary hold in seconds (ADR-054) |
| `require_canary_healthy` | Require a healthy canary before promotion (ADR-054) |

Rules are evaluated first-match in file order; no match falls back to the
document default. A scoped rule matches only when every resolved host matches
every specified dimension (hosts match at least one glob, tags intersect,
role equals one listed role). A restricted scope never matches an empty host
set; an unrestricted scope matches any set including empty. Operations without
hosts (daemon control, providers, audit) evaluate with an empty host list.

`WindowRule` has `days` (`Mon`..`Sun`, PascalCase), `start` and `end` in
`HH:MM` (start inclusive, end exclusive, same-day `end > start`) and an IANA
timezone. Any open window allows the request. A closed window returns
`Deny { code: "policy.window_closed", retry_at: earliest next_open }`.
`max_hosts` exceeded returns `policy.max_hosts`. Validation rejects unknown
fields, unsupported versions, invalid patterns, duplicate rule ids, empty
lists and malformed windows. An absent policy allows every request.

Policy path precedence: global CLI `--policy PATH` (environment `NOD_POLICY`)
wins over `.nod.toml` `[defaults].policy` (relative values resolve against the
config file's directory); otherwise no policy is loaded. The daemon CLI
accepts `--policy` and the NixOS module exposes `policyFile`, rendered as
`--policy`. The policy is loaded once per process in `commands/wiring.rs` and
bound into `AppContext` and `OperationsContext`.

### 3. Enforcement on every catalog operation

Every catalog operation calls `OperationsContext::authorize(capability,
resolved_hosts, now)` after resolving hosts and before any build or mutation.
Read-only operations and hostless operations are included. A permit carries
the authenticated actor and `PolicyConstraints { plan_required, max_hosts,
canary_hold_secs, require_canary_healthy }`.

Destructive operations accept optional plan binding and approval inputs:
`deploy_apply`, `sync_apply` and `integration_apply` take `plan_hash` and
`approval_id`; `rollback_apply` takes only `approval_id` because a rollback
cannot be bound to a forward plan. Plan operations return the digest:
`fleet_plan` returns `plan_hash`, `sync_plan` returns `plan_hash` on the
report, and `integration_plan` returns `plan_hash`.

Digests are `sha256:<hex>` over canonical JSON with sorted object keys and
deterministically sorted hosts/changes:

- Deploy: capability `deploy_apply`, action and sorted hosts
  `{ host, current_closure, target_closure }`, computed by the same plan
  builder used by `fleet_plan` and `deploy_apply`.
- Sync: revision, sorted hosts, strategy, batch size, concurrency, fail-fast
  and auto-rollback. `sync_plan` returns it; `sync_apply` recomputes it after
  fetch and drift evaluation and verifies before activation.
- Provider: provider name and planned changes (kind, owned, destructive,
  resource kind/id/attributes), sorted deterministically. Provider apply
  verifies before any write.

Enforcement order is deliberate: plan checks first, then the approval
requirement, then approval validation and atomic consumption immediately
before acting. `plan_required` without a supplied hash is `plan.required`; a
supplied hash that differs from the freshly computed digest is `plan.mismatch`
(no mutation); a rollback under `require_plan` is `plan.unsupported`. A policy
`require_approval` without an approval id is `policy.approval_required`.
`deploy_apply` recomputes the plan when the policy requires a plan, a plan
hash was supplied or an approval id was supplied. `sync_apply` recomputes
after fetching and evaluating. Provider apply computes the digest from the
current observe + plan.

Policy and plan failures map to `ApiError` with kind `refused`, exit code 3:
`policy.denied`, `policy.window_closed` (retryable, details `{ next_open }`),
`policy.max_hosts`, `policy.approval_required`, `policy.approval_invalid`
(details `{ reason }`), `plan.required`, `plan.mismatch` and
`plan.unsupported`.

### 4. Approvals

An approval is `Approval { id: UUID, capability, plan_hash: Option<String>,
created_by: Actor, created_at, expires_at, used_at: Option<Timestamp> }`.
Approvals are single-use. `plan_hash` is required for every capability except
`rollback_apply`, which must not carry one.

`nod approve --capability <id> --plan-hash <hash> [--ttl 15m] [--state-dir
PATH]` and `nod approvals [--state-dir PATH]` are CLI-only operator commands;
they are not catalog operations and are not exposed to MCP. `--ttl` accepts
`<n>s`, `<n>m`, `<n>h` or `<n>d` and defaults to 15 minutes. `approve`
requires a loaded policy, resolves the current process actor and rejects an
actor that does not match the policy's `approvers`.

Consumption validates, in order: existence, unused, not expired
(`expires_at <= now` is expired), capability matches, plan hash matches,
creator matches a policy approver pattern, and creator is not the same
identity as the requester (self-approval rejected). Failure reasons are stable
slugs: `not_found`, `used`, `expired`, `capability_mismatch`, `plan_mismatch`,
`not_approver`, `self_approval`, `io`.

`FileApprovalStore` writes `<state-dir>/approvals.json` (version 1, atomic
replace, mode 0644) and holds a blocking `flock` on `<state-dir>/approvals.lock`
across read/validate/claim/write, so two concurrent operations cannot reuse one
approval. The state directory is `NOD_STATE_DIR` when set, otherwise
`/var/lib/nod`.

### 5. Audit v3

`AuditEntry` gains `actor: Option<Actor>` and `run_id: Option<RunId>`, both
optional and defaulted on deserialization. The JSON audit store format is
version `3`; version 2 files remain readable and their new fields default to
null, while version 1 files are rejected as unsupported. All operation, sync,
provider and rollback audit records attach the actor and the run id where one
exists. `nod audit` renders actor and run id alongside host, operation,
outcome and revision; `audit_list` exposes the same fields in JSON.

### 6. Daemon policy deferral

The daemon evaluates policy for unattended activities before starting a sweep
or provider run, using its bound service actor and capability `sync_apply` or
`integration_apply` with an empty host list (so host-scoped rules do not match).
A deny, closed window, `require_approval` or `require_plan` does not start the
activity. The runtime emits `cycle_deferred { reason, until }`, reschedules the
sweep/provider to `next_open` when the policy provided one or to the normal
interval otherwise, and updates `next_sweep_at` or the provider's next run in
the snapshot. Approval and plan requirements in a daemon rule are treated as
deferrals because an unattended activity cannot satisfy them interactively.

## Consequences

- Policy is evaluated once in the application layer and applies uniformly to
  CLI, MCP and daemon paths; no adapter can bypass it.
- A destructive operation can be tied to the exact reviewed plan, and an
  approval cannot be reused, expired, replayed against another plan or granted
  by the requester.
- Audit rows identify who acted and which event/run they belong to.
- Hostless and host-scoped policy rules behave predictably; a scoped rule
  never silently applies to an empty host set.
- The policy file is strict TOML: typos fail at load time instead of silently
  widening permission.

## Rejected alternatives

- **Per-command checks** — duplicate logic across CLI, MCP and daemon paths and
  drift from the catalog.
- **Plan hashes generated by the caller** — a caller could hash an unrelated
  plan; the core recomputes from the same builder that produces the plan.
- **Reusable approvals** — one approval would authorize repeated operations;
  single-use consumption under a file lock keeps the bound plan meaningful.
- **Approvals as MCP tools** — approval creation is an operator action; MCP
  exposes only catalog operations.
- **A global approval/coordination service** — violates the agentless model;
  the shared state directory with an OS file lock is local and sufficient.
- **Silently treating unattended approval requirements as allowed** — a daemon
  cannot ask for approval; deferral makes the requirement observable.

## Implementation

Delivered by the governance phase: `domain/actor.rs`, `domain/governance.rs`,
`domain/ports/approval_store.rs`, `application/governance.rs`,
`application/operations/` authorization and destructive checks,
`infrastructure/identity.rs`, `infrastructure/config/policy.rs`,
`infrastructure/state/approval_store.rs`, `commands/approve.rs`, audit v3 in
`domain/audit.rs` and `infrastructure/storage/json_audit_store.rs`, daemon
deferral in `application/daemon/runtime.rs`, CLI `--policy`, `nod approve` and
`nod approvals`, and updated schema snapshots. See
[governance-policy.spec.md](../spec/governance-policy.spec.md).
