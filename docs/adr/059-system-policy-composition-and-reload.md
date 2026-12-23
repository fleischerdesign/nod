# ADR-059: Mandatory System Policy Composition and Atomic Fail-Closed Reload

- **Status:** Accepted
- **Date:** 2026-12-23
- **Deciders:** maintainers
- **Refines:** ADR-051 (governance policy, approvals and actor audit), ADR-047 (machine interface contract)
- **Related:** ADR-058 (agent actors), ADR-060 (approvals and state layout), ADR-068 (platform policy layer and remote trust), [policy-composition-and-reload.spec.md](../spec/policy-composition-and-reload.spec.md)

## Context

ADR-051 evaluated one TOML policy file per process, selected by `--policy` or
`.nod.toml [defaults].policy`. A local operator could therefore disable, omit
or overwrite a policy that an administrator or platform intended to enforce,
and a running daemon or MCP server kept its startup copy until restart. The
later I6 work also needed a signed, versioned, expiring platform policy layer
on nodes without putting platform logic in the domain: the source of the
policy is generic, only the signature trust anchor is configured.

Three properties were missing: a mandatory system baseline that local policy
cannot weaken, a composite evaluation that is strictly conjunctive, and an
atomic reload that keeps the last known-good policy when a changed file is
invalid or stale.

## Decision

### 1. PolicySet composition

`PolicySet { system: Option<PolicyDocument>, local: Option<PolicyDocument>,
platform: Option<SignedPolicyLayer> }` is the evaluation unit. Documents are
evaluated in order: system, local, platform. Each document keeps ADR-051's
semantics (strict TOML with unknown fields rejected, version 1, ordered
first-match rules, document `default`, approvers, capabilities, actor
patterns, optional scope, effects, `require_plan`, `max_hosts`, windows and
canary constraints).

Evaluation is a strict conjunction across all present documents:

- Every document that matches a request must allow it; a hard deny from any
  document is returned immediately, in document order with system first.
- If no hard deny applies but one or more matching rules have closed
  maintenance windows, the request is refused with `policy.window_closed` and
  `next_open` set to the latest next opening across the closed windows, so the
  request cannot be retried before every document's window has opened.
- Constraints combine as tightenings: `require_plan` is OR-ed, `max_hosts`
  takes the minimum, `canary_hold_secs` takes the maximum, and
  `require_canary_healthy` is OR-ed. Local policy cannot relax system or
  platform constraints; platform policy cannot widen the local baseline.
- `PolicySet::approvers()` comes from the highest-precedence document present
  (system if present, else local). `principal_is_approver` uses the system
  approvers when a system policy exists, otherwise the union of local and
  platform layer approvers for remote/platform approval assertions.
- Remote node/platform principals use the explicit-grant rule from ADR-068:
  policy default effects never grant peer access by themselves; at least one
  document must contain a matching allow/require-approval rule and every
  document with a matching rule must permit the request.

Principal patterns extend actor patterns with `platform:<tenant>/<subject>`,
`platform:<tenant>/*`, `platform:*`, `node:<hex>`, `node:*` and
`role:<role>` (ADR-068). Actor patterns include `agent:<name>` and `agent:*`
from ADR-058.

### 2. Sources and precedence

- **System baseline**: the file loader uses the fixed system path
  `/etc/nod/policy.toml`. The NixOS module installs `daemon.policyFile` there
  (mode `0644`) when configured, and also passes `--policy` for the daemon's
  local layer. When the local path resolves to the same canonical file or a
  byte-identical copy of the system policy, it is deduplicated so one document
  is not applied twice.
- **Local policy**: `--policy` / `NOD_POLICY` (global CLI flag) beats
  `.nod.toml [defaults].policy` (relative to the config file directory);
  neither configured means no local document. `nod mcp` resolves the flake
  root first and discovers `.nod.toml` from there, so a foreign working
  directory cannot silently remove or replace the flake policy.
- **Signed platform layer**: a `SignedPolicyLayer { version, policy, tenant,
  trust_domain, issued_at, expires_at, nonce, signer, signature }` verified
  against configured policy trust anchors (node config `policy.trust_anchors`,
  falling back to trust state anchors). It is persisted in
  `<state-dir>/private/platform-policy.json` (version 1, mode `0600`). Updates
  require a strictly greater version and a fresh nonce; expired, not-yet-valid
  (beyond 60 s clock skew), stale-version or wrong-tenant/domain layers are
  rejected. The platform layer is loaded at daemon startup and on reload; a
  stored invalid or expired layer fails closed.

Node configuration contributes only `policy.trust_anchors` to policy
loading, as the signer anchors for the signed platform layer; policy file
paths are not node configuration. The complete set of policy sources is the
fixed system path `/etc/nod/policy.toml` (installed by the NixOS module from
`daemon.policyFile` when set), the local `--policy`/`NOD_POLICY` >
`.nod.toml [defaults].policy` file, and the signed platform layer verified
against those anchors.

### 3. Atomic, fail-closed reload

- `FilePolicyLoader` re-reads the effective local and system files and returns
  a new `PolicySet`. Parse or validation errors fail the load; no partial
  document is installed.
- The CLI/MCP governance wrapper (`Governance::reload_policy`) is invoked per
  MCP tool call: an invalid policy fails the call before the operation runs,
  while a valid changed policy applies to the next call without restarting the
  process.
- The daemon owns a `policy_slot: RwLock<Option<Arc<PolicySet>>>`. Startup
  loads the system+local set and composes the verified platform layer. A
  control `reload` or SIGHUP reloads providers, re-reads policy through the
  loader and recomposes the platform layer, swapping the slot only after the
  complete new set validates. A reload failure emits `daemon_reload_failed`,
  logs the error and leaves the previous slot active (last-known-good).
- Daemon activities (`sync_apply`, provider runs) evaluate the live slot
  before starting; a deny, closed window, approval requirement or plan
  requirement becomes a `cycle_deferred` with the reason and retry/next-open
  time instead of failing repeatedly (ADR-051/054).

## Consequences

- Local operators cannot silently weaken a mandatory system baseline, and
  platform policy can only tighten or define rules for platform principals.
- A bad policy edit during operations fails the reload atomically; running
  processes keep enforcing the last known-good set and the failure is
  observable (`daemon_reload_failed`, MCP error envelope).
- MCP and daemon policy changes take effect without restart while remaining
  fail-closed on parse, signature, expiry or version errors.
- Policy evaluation cost is per-document (linear in the small number of layers
  and rules); the measured baseline for a matching deny rule is recorded in
  `docs/performance/iroh-baseline.md`.
- The signed platform layer stays generic: nod knows Ed25519 signatures,
  version/nonce and tenant/domain bindings, not any SaaS identity or storage
  product.

## Rejected alternatives

- **Merge policy files into one document** — loses layer provenance and makes
  it impossible to give system approvers higher precedence or keep signed
  platform policy distinct from local edits.
- **Allow local policy to override system deny** — defeats the point of a
  mandatory baseline and lets a compromised local account widen authority.
- **Last-writer-wins reload or clearing the policy on parse error** — an
  invalid or truncated file would silently disable governance; atomic
  last-known-good keeps enforcement continuous.
- **Re-read policy only on process restart** — long-lived daemons and MCP
  servers would keep stale rules after an operator fixes or tightens policy.
- **Hardcode platform policy in domain** — violates the vendor/SaaS-agnostic
  boundary; only generic signed documents and trust anchors belong in core.

## Implementation

`domain/governance.rs` (`PolicySet`, `SignedPolicyLayer`, constraints merge,
approver precedence, peer evaluation), `domain/trust.rs` (principal patterns),
`domain/actor.rs` (`agent:` patterns),
`application/governance.rs` (authorization, destructive checks),
`infrastructure/config/policy.rs` (system+local loading, dedupe),
`application/remote_security.rs` (platform layer verify/load/update),
`infrastructure/state/platform_policy_store.rs`, `nod-engine::wiring`
(`Governance::reload_policy`) and `nod-node::daemon::runtime` (policy slot,
SIGHUP/reload, deferral). See
[policy-composition-and-reload.spec.md](../spec/policy-composition-and-reload.spec.md).
