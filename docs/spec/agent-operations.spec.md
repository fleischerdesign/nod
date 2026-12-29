# nod — Agent-Native Nix Operations Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-047](../adr/047-machine-interface-contract.md),
> [ADR-048](../adr/048-daemon-runtime-and-control-protocol.md),
> [ADR-049](../adr/049-mcp-adapter.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-058](../adr/058-per-agent-credentials-and-actor-binding.md),
> [ADR-059](../adr/059-system-policy-composition-and-reload.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-062](../adr/062-cli-policy-coverage-and-mcp-surface.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [capability model](capability-model-and-open-taxonomies.spec.md),
> [MCP server](mcp-server.spec.md),
> [CLI policy/MCP surface](cli-policy-and-mcp-surface.spec.md),
> [approvals and state layout](approvals-and-state-layout.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [distributed build core](distributed-build-core.spec.md).

## Context and motivation

Agents already use `nod` through the CLI and the catalog-driven MCP server:
they can discover the capability catalog, run read-only observation/planning
operations, request approvals and execute typed operations. The current
surface has strong boundaries—one operation catalog, one envelope/exit-code
contract, policy/approval/audit, agent credentials with `agent:` actors, and
no shell/exec/SSH/repl MCP tools—but agents still assemble multi-step work
ad hoc from individual tool calls. That leaves several gaps:

- there is no declarative, reviewable, reproducible **agent operation
  plan/runbook** descriptor; sequences live only in a client's prompt or
  code and cannot be validated, diffed, approved or replayed as a unit;
- least-privilege scoping is per operation call rather than derived from a
  reviewed plan and bound to a canonical plan hash;
- dry-run/simulation, explanation and "draft a change" flows are not
  first-class typed surfaces and can be conflated with apply;
- prompt-injection and supply-chain threats from untrusted observations,
  provider outputs, logs or repository content are not modelled explicitly;
- agent attribution exists in credentials/audit, but a plan-level correlation
  across steps, approvals, target operations and signed audit is not
  formalized.

The proposed direction is **agent-native Nix operations**: declarative,
open, non-shell runbook plans over the existing typed catalog, with typed
observe/explain/draft-change/plan/apply flows, plan-hash-bound least
privilege, dry-run/simulation, escalation to approvals, signed audit
attribution and an explicit threat model. It stays agent-vendor agnostic:
one descriptor/interfaces consumed by MCP, CLI or any agent client.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Capability catalog and operations** ([ADR-047](../adr/047-machine-interface-contract.md),
  ADR-062, [cli-policy-and-mcp-surface.spec.md](cli-policy-and-mcp-surface.spec.md)):
  every plan step names an existing catalog operation id and schema version;
  no shell commands, no second tool list, no alternate executor. New
  operations are added only to `application/catalog.rs` and typed operation
  handlers.
- **MCP server** ([mcp-server.spec.md](mcp-server.spec.md), ADR-049): remains
  a thin catalog-driven stdio adapter. It still exposes no shell/exec/SSH/
  repl/dashboard tools and no arbitrary command execution; new read-only
  plan/observe/explain/status tools and approval-gated apply operations follow
  existing annotations, envelopes, progress and per-call policy reload.
- **Governance, approvals and audit** (ADR-051/058–062,
  [approvals-and-state-layout.spec.md](approvals-and-state-layout.spec.md),
  [signed-audit-chain.spec.md](signed-audit-chain.spec.md)): existing policy
  conjunction, `agent:` actor tokens, daemon-mediated single-use approvals,
  plan binding and signed audit entries with `actor_chain`, `correlation_id`,
  `plan_hash`, `approval_id`, `run_id` are the enforcement/attribution path.
  This specification adds plan-level descriptors and hash binding, not a new
  policy engine.
- **Plan hashes** (GitOps `plan_hash` from ADR-076, build `plan_hash` from
  ADR-080/082, build-free previews and remote closure diff): apply steps
  reference the underlying operation's plan hash where the operation requires
  one; the agent plan hash binds the full reviewed sequence and parameters and
  does not replace the operation plan hash.
- **Existing `nod agent` commands** (ADR-058) manage agent credentials
  (`add|list|revoke|rotate`, hashed private store, owner binding). They are
  distinct from operation plans; this proposal does not rename or overload
  credential semantics (final CLI namespace is an open decision).
- **Execution boundaries** (ADR-067, `nod exec`): `exec.command` remains an
  opt-in, argv-only, policy/approval-gated, audited capability that is not
  MCP-exposed. Agent plans cannot introduce arbitrary shell/scripts; if an
  existing capability is exposed to MCP/CLI, the plan can use it only through
  the same catalog authorization path.
- **Idempotency/state** (operation journal, `store.pull` idempotency keys,
  GitOps rollout state, build campaign state): agent runs reuse existing
  journals/keys and do not add a separate state machine for underlying
  operations.

Existing limits respected: no public discovery/DHT, no SSH, no inbound TCP
listener, no SaaS/tenant/IdP/billing logic, no vendor/agent-specific logic in
domain/application, and no MCP shell/exec surface.

## Goals and non-goals

### Goals

1. Define a versioned, open **agent operation plan descriptor** (DAG of typed
   catalog steps) that is pure data, schema-validated, deterministic and
   reviewable—not a script or expression language.
2. Provide typed **observe, explain, draft-change, plan and apply** flows over
   the same catalog operations, with a deterministic plan hash and explicit
   separation between read-only preview/simulation and mutating apply.
3. Bind **least-privilege authorization** to the plan: capability/operation
   set, target scope, inputs, budgets and approval requirements are computed
   from the descriptor and enforced through existing policy/approvals.
4. Support **dry-run/simulation** using read-only catalog operations and
   existing plan/diff/build-free previews, with honest labels for predictions
   versus applied effects.
5. Escalate to **approvals** (including external approver/assertion paths
   through existing ports) when policy requires; a plan cannot self-approve.
6. Attribute every step to the authenticated agent actor with plan hash,
   approval id, correlation/run ids and signed audit, including failures and
   escalations.
7. Define and mitigate the **prompt-injection/supply-chain threat model**:
   untrusted data is never authority; descriptors cannot execute shell; MCP
   remains free of shell/exec; output/secret redaction and bounds apply.
8. Stay agent-vendor agnostic: the descriptor and operations are consumed by
   MCP, CLI or any client; no vendor SDK, agent runtime or platform logic in
   core.

### Non-goals and limits

- Not an LLM runtime, prompt store, chat protocol or agent orchestration
  framework; nod does not evaluate models or store hidden chain-of-thought.
- Not a new workflow engine with loops, arbitrary code, shell steps, dynamic
  scripting or unbounded branching; only bounded DAGs of catalog operations.
- Not a replacement for GitOps 2.0 reconciliation, build campaigns, integration
  reconciliation, policy or approvals; plans invoke them through their typed
  operations.
- No automatic rollback for operations that are not reversible; compensation
  steps must be explicit catalog operations and are best-effort, with honest
  failure semantics.
- No new authorization model, secrets exposure, or shell/exec MCP tool.
- Not a guarantee that an agent's prose explanation is correct; `explain`
  returns structured facts/evidence refs and predictions are labelled.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (names illustrative):

- **`AgentOperationPlan`** — versioned descriptor with id, title/description
  (documentation text, treated as data), optional metadata, typed `inputs`
  schema (JSON Schema subset validated by shared machinery), `steps[]`,
  declared `outputs` (bounded value references), `budgets` (max steps/hosts/
  time/concurrency/retries, all bounded), optional `requires_approval`
  hints/notes. No script field, no shell command, no inline secret values;
  references to secrets use validated names/secret descriptors, never values.
- **`PlanStep`** — id, `operation_id` (must exist in catalog with a schema
  version), typed `parameters` with bounded references to inputs/prior step
  outputs, target selector (existing `TargetSelection`-compatible syntax or
  explicit scope), `depends_on` (DAG), `execution_mode` (`read_only` or
  `mutating`, validated against catalog metadata), optional `idempotency_key`
  derivation, optional `approval_hint`/`condition` restricted to typed
  predicates over bounded outputs (no arbitrary expressions), and per-step
  timeout/retry bounds within plan budgets.
- **`PlanCapabilityClosure`** — deterministically derived set of required
  capabilities/operations, selectors, hosts count bound and mutation effects
  from catalog metadata; used for least-privilege policy requests and
  pre-execution authorization.
- **`AgentPlanHash`** — canonical SHA-256 over descriptor id/version, schema
  version, resolved inputs, canonical target scope, ordered steps with
  operation schema versions and parameters, derived capability closure,
  budgets and any referenced underlying `plan_hash` values. Excludes
  timestamps, live load and nondeterministic outputs. Underlying plan hashes
  captured by read-only plan steps are explicit inputs to the hash/approval
  for mutating steps.
- **`RunRecord`** — run id, actor chain/agent credential id, plan hash,
  approval id(s), per-step status/outcome, bounded output summaries, errors,
  correlation id and timestamps; no secret values, no raw provider payloads,
  no unbounded logs.
- **`ExplainView`** — structured facts with evidence references (closure
  diff paths/digests, health verdicts, policy decisions, audit ids, SBOM/
  impact/provenance references when available), confidence/limitations and no
  model-generated imperative authority.
- **`SimulationRequest/Result`** — bounded what-if descriptor over read-only
  plan/diff/preview outcomes, explicitly labelled as predicted/not applied.

Ports: `AgentPlanSourcePort` (descriptor files/registry/API; local/remote
adapters), `PlanCompilerPort` (validate + resolve inputs/targets + compute
closure/hash using catalog metadata), `OperationExecutorPort` (existing
application operations via `OperationsContext`, never shell), `SimulationPort`
(optional what-if adapter), `ApprovalPort`/`PolicyPort`/`AuditPort` (existing
governance ports), `RunStorePort` (private run state/journal adapter),
`ExplainEvidencePort` (read-only adapters over existing inspection/evidence
services). Adapters resolve descriptors, invoke the same typed operations as
CLI/MCP, and bridge audit/approval/daemon control.

### Open descriptors and protocol contracts

- **Descriptor kind/version** is open/validated (for example
  `nod.agent.plan/v1`) with strict JSON/TOML parsing (`deny_unknown_fields`),
  bounded strings/collections and secret-like key rejection in metadata.
  Unknown operation ids, schema versions, capabilities or step kinds fail
  validation typed; no guessing or downgrade.
- **Catalog-derived compilation**: the compiler reads the single catalog to
  validate operation input/output schemas, read-only/destructive/open-world/
  approval metadata and capability mappings; it never maintains a parallel
  allowlist. A plan with a mutating step is classified mutating as a whole.
- **No dynamic code**: parameter values are literals or bounded references
  (inputs/prior outputs); conditions are small typed predicates, not
  templates that can synthesize commands. No loops recursion, includes from
  untrusted URLs, or shell interpolation.
- **Plan transport**: descriptors can be local files, repository artifacts
  pinned to a source revision/digest, or daemon/catalog-provided records;
  optional signing/attestation of descriptors can reference the provenance
  direction without making provenance mandatory for basic use. Protocol
  messages, if added for daemon-routed plan registry/status, use the existing
  `nod-node/1`/local UDS control protocol with signed/authenticated requests
  and feature negotiation (working optional feature name `agent-plan-v1`);
  no new listener or transport.
- **Versioning**: plan schema, run state and any protocol feature are
  versioned; incompatible descriptors/state fail typed without silent
  migration or partial execution. Descriptor references to operation schema
  versions are explicit; catalog upgrades that change a step's schema make an
  old plan fail validation/revalidation rather than reinterpret inputs.
- **MCP/CLI binding**: MCP tools and CLI leaves are generated/wired from the
  same catalog operations (including new plan operations) with identical
  request/response schemas and policy classification.

### State, consistency and idempotency

- **Plan immutability**: compiled plan documents are canonical and
  content-addressed by `AgentPlanHash`; stored plans/run records contain no
  secrets. A changed plan (inputs/steps/targets/underlying plan hashes) yields
  a new hash and requires new approval where bound.
- **Apply semantics**: apply re-validates the descriptor/plan hash, checks
  policy and approvals immediately before each mutating step, and invokes the
  underlying typed operation with an idempotency key derived deterministically
  from `(run_id, step_id, plan_hash)` where the operation supports one.
  Underlying operation semantics remain authoritative (for example
  `store.pull` idempotency journal, deployment state machine, GitOps rollout
  authority/resume, build campaign state). Steps that are not idempotent are
  marked and never auto-retried without explicit policy.
- **Failure and resume**: a failed step stops dependent steps by default;
  independent steps may continue only if the descriptor explicitly declares
  bounded `continue_on_error` semantics and the operation supports it. Resume
  revalidates plan hash/approvals/expiry and underlying state; no step is
  inferred as succeeded without its recorded outcome; compensation steps are
  explicit and audited. Partial failure is reported honestly, never rolled
  back implicitly.
- **Concurrency/locks**: runs for the same plan/target use existing
  deployment/rollout/ownership/operation locks; plan execution adds no new
  multi-writer authority. Concurrent duplicate apply of the same plan hash is
  rejected/busy or replayed only when every underlying operation is safely
  idempotent.
- **State layout**: run records/journals live in private state (`private/`)
  when they carry actor/approval/run correlation; shared non-secret plan
  documents, if stored, follow shared layout and atomic writes. Bounded
  retention/pruning is explicit and rebuildable; no hidden unbounded history.

### Trust, security, policy, approvals and audit

- **Policy**: every step's capability is authorized by existing policy
  conjunction (system/local/platform) with actor `agent:<name>`/actor chain.
  A plan may narrow requested scope but never grant capabilities; effective
  closure is checked before apply and rechecked per call (policy reload).
  Plans cannot call `approve`, `agent add/revoke/rotate`, policy/signing or
  other CLI-only administrative operations; those remain daemon-control/CLI
  boundaries.
- **Approvals**: operations with `require_approval` policy (and optionally
  block-level plan approval) require single-use daemon-mediated approval
  bound to capability + `plan_hash` (and underlying plan hash where relevant)
  and TTL; self-approval is refused by existing rules. Approval requests can
  be created by an agent with reason/plan preview; approval consumes
  atomically. External MFA/assertion paths reuse existing signed platform
  approval assertion ports; no OIDC/MFA logic in core.
- **Audit attribution**: every mutating step emits signed audit through the
  daemon with agent actor/actor_chain, capability, `plan_hash`, `approval_id`,
  correlation/run id and outcome (success/failure/denial); plan/observe/
  explain/read-only calls are audited per existing mutating-CLI/daemon/audit
  rules and emit events. Audit never stores secrets or full observation
  payloads; bounded summaries/digests only.
- **Projection/explain honesty**: `explain` returns structured facts with
  evidence references and explicit missing/estimated markers; client/model
  prose is outside nod's authority. Explanations cannot be cited as approval
  or plan; mutating flows always go through typed plan/apply.
- **Threat model (normative)**:

| Threat | Mitigation |
|---|---|
| Prompt injection in repo files, provider outputs, logs, SBOM/explain evidence, tool results | Treat all operation outputs as untrusted data; nod never executes instructions from data; only typed plan descriptors compiled against the catalog can cause effects; MCP/CLI descriptions are documentation, not executable prompts. |
| Compromised/overprivileged agent token | Agent credentials remain hashed, owner-bound, revocable/rotatable; policy conjunction and plan capability closure limit scope; mutating steps approval-gated as configured; audit actor attribution and separation of approver identity. |
| Malicious/tampered plan descriptor | Strict schema validation, catalog-only operation ids, no shell/code, bounded budgets and secret-free fields; optional signed/pinned descriptor provenance; plan hash binds reviewed content; approval binds hash. |
| Confused deputy / scope expansion | Resolve selectors before hash/approval; policy re-evaluated per call; no implicit `--all` expansion; target host count and capability closure bounded; underlying operations enforce own authorization/authority. |
| Replay or stale plan/approval | Single-use expiring approvals; plan hash includes inputs/underlying plan hashes; TTL/freshness revalidation at apply; underlying authority epochs/sequences remain authoritative. |
| Secret exfiltration through outputs/argv/logs/MCP | No secret values in plan/descriptor/run state; secret references only; existing redaction/argv-only rules; outputs bounded; MCP lacks shell/file exfiltration primitives beyond catalog scope. |
| Supply-chain compromise of plan source or provider adapter | Source descriptors pinned to revision/digest; provider protocol v2 strict manifest equality/pinned binaries; optional provenance/attestation binding for high-assurance deployments. |
| Destructive operation or partial failure | Explicit read-only vs mutating classification, dry-run first, approvals, locks, idempotency and honest partial-failure reporting; compensation only explicit catalog operations. |

- **Secrets**: descriptors/plans/run records/audit/events/logs contain only
  secret identifiers/references where required; no values in argv/env/logs.
  Agents do not receive secret material through observe/explain outputs unless
  an existing audited operation explicitly returns non-secret metadata.

### CLI, catalog, MCP and schemas

- New catalog operations (working names; finalized in ADR) covering:
  observe/list (read-only), explain (read-only), draft/validate/plan
  (read-only except optional saved plan artifact), plan status (read-only),
  apply (mutating, approval-gated), cancel (mutating, bounded; underlying
  cancellation semantics), and plan registry listing if implemented.
  Every operation is added to `application/catalog.rs` and typed operations;
  annotations
  (`read_only`/`destructive`/`idempotent`/`open_world`) derive from catalog
  metadata. Existing agent credential CLI commands stay separate; final CLI
  grouping (`nod agent ...` vs a new namespace) is an open decision.
- **MCP**: read-only observe/explain/plan/status tools exposed normally;
  apply/cancel exposed only as catalog operations with correct annotations,
  policy/approvals, and no shell/exec/SSH/repl. MCP resources continue to
  serve `nod://guide`/`nod://capabilities`; descriptor content is data. No new
  transport (stdio only, no HTTP/SSE, no MCP Tasks claim unless separately
  added).
- **CLI**: `--json` uses the standard envelope/exit-code contract; plan/
  explain/dry-run support `--json-stream` where existing streaming applies;
  offline validation/planning works with no daemon where operations are local/
  read-only; daemon-first routing for mutations follows existing patterns.
- **Schemas**: all DTOs get committed JSON Schema snapshots regenerated with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`; schema version bumps
  are explicit. Policy classification covers every new CLI leaf in the
  exhaustive table (`cli_policy.rs`); catalog/MCP tests assert deterministic
  tool ordering, annotations and absence of forbidden tools.

### NixOS module and configuration

- A strict, off-by-default node config section (working name `[agent_ops]` /
  `[operations]`; finalized in ADR) with matching NixOS module options:
  enablement, descriptor search paths/pinned sources (absolute paths only),
  limits (max steps/hosts/time/output bytes/retention), optional enabled
  operation allowlist/policy reference, daemon plan-registry settings and
  approval defaults. No vendor/agent-specific names or options; no model
  configuration in nod.
- Config rejects unknown fields, relative durable paths, invalid descriptor
  kinds/limits and dangerous combinations (for example apply enabled without
  policy). Off by default; plans/validate/explain do not require daemon unless
  they need daemon-only data. Module renders ordinary node config keys; no
  new systemd unit, listener or secret env.

### Observability and errors

- Stable typed errors (`agent_ops.*` or equivalent finalized prefix):
  `descriptor_invalid`, `step_invalid`, `plan_stale`, `plan_mismatch`,
  `capability_denied`, `approval_required`, `step_failed`, `budget_exceeded`,
  `resume_mismatch`, `unsupported_operation`, `daemon_unavailable`; details
  bounded and secret-free.
- Events for plan compiled/validated/approved/denied/step started/succeeded/
  failed/cancelled and simulation completed; metrics for plan/step outcomes,
  approval waits/denials, duration buckets and budget exhaustion with bounded
  labels (operation id/plan hash prefix, never secret/high-cardinality host
  data beyond existing patterns); progress via existing operation progress and
  MCP progress tokens.
- Conditions for plan validation/approval/step progress use existing event/
  progress contracts; no hidden chain-of-thought or raw model output stored.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof before
implementation is claimed; docs/agent-guide and schema snapshots are updated
with the code that changes the contract.

### Slice 1 — Descriptor model, compiler, capability closure and plan hash

- Pure domain descriptor/step/validation/capability-closure/hash types; catalog
  metadata adapter; no execution. Provide an example descriptor fixture set
  and deterministic canonical encoding.
- Proof: unit tests for schema validation/unknown operation/unknown field/
  secret-like metadata/bounded budgets; property tests for canonical plan hash
  determinism and sensitivity to every bound field; DAG cycle/duplicate id/
  schema-version mismatch; fuzz harness for descriptor parsing.
- Acceptance: identical descriptor+inputs+targets yield identical plan hash;
  mutating vs read-only classification matches catalog metadata; no shell
  field accepted; invalid/unsupported descriptors fail typed.

### Slice 2 — Observe, explain, draft-change, plan and dry-run/simulation

- Read-only catalog-backed flows: structured observe/list, explain with
  evidence references (closure diff/health/policy/audit; optional provenance/
  SBOM refs when available), draft-change output as a proposed descriptor/
  preview without writes, plan validation/hash, dry-run/simulation over
  read-only operations. Add read-only catalog/MCP/CLI surfaces and schema
  snapshots.
- Proof: unit/integration tests over fake adapters and real catalog;
  golden/envelope tests for CLI/MCP schemas/annotations; tests that read-only
  flows perform no mutations/audit only as read; injection fixtures proving
  untrusted tool output is never interpreted as a step/command; deterministic
  plan hash tests.
- Acceptance: observe/explain/plan callable over MCP/CLI as read-only; dry-run
  changes no state; explanations reference evidence and mark missing data;
  no new tools violate the MCP no-shell boundary.

### Slice 3 — Apply orchestration, least privilege, approvals, audit and resume

- Mutating apply over existing typed operations: policy/approval binding to
  plan hash, per-step capability closure enforcement, idempotency keys,
  run records/private journal, cancellation, failure/resume semantics,
  signed audit attribution and approval escalation. Cover both CLI and MCP
  catalog operations with annotations/policy classification.
- Proof: integration tests for allow/deny/require-approval/self-approval,
  approval expiry/single-use, plan mismatch/tamper, target scope expansion
  denial, policy reload mid-plan, duplicate apply/idempotent replay, partial
  failure and resume; failure-injection tests for step failure/crash between
  steps/audit failure/approval store failure; a VM test exercising a
  read-only-to-plan-to-approved-apply flow against a test node; schema
  snapshot regeneration and CLI policy coverage tests.
- Acceptance: no mutating step executes without policy authorization and
  required approval bound to plan hash; every mutating step has signed audit
  with actor chain/plan/run correlation; failure leaves truthful state and no
  hidden retries; no shell/exec path introduced.

### Slice 4 — Hardening, descriptor provenance and client conformance

- Optional descriptor signing/pinning using the provenance direction,
  simulation adapter contract, budgets/rate limits, conformance suite for
  MCP/CLI clients, expanded injection/supply-chain fixtures, offline/daemon
  tests, documentation of agent guide/limits, performance/soak baseline as
  appropriate.
- Proof: adversarial descriptor/operation-output fixtures; fuzz for plan
  parsing/conditions/run-state; MCP/CLI conformance tests; failure injection
  for corrupt run state and expired/revoked credentials; VM/demo flow with
  policy escalation and audit verification (`nod audit --verify`).
- Acceptance: security threat-model cases covered by tests; no regression in
  MCP no-shell assertions or catalog counts/schema snapshots; limits and
  migration documented; verification matrix updated for any new VM/integration
  coverage.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| CLI/MCP naming vs existing `nod agent add/list/revoke/rotate` credentials | Keep credentials untouched; choose a distinct plan-operation namespace/subcommand in the ADR (for example `nod agent plan|...` only if unambiguous, otherwise `nod automation`/`nod ops`), avoiding capability/operation id collisions. |
| Is apply exposed through MCP? | Yes as a catalog operation with correct destructive/open-world annotations, policy and approval binding; keep read-only tooling and `--read-only` MCP mode strict; never expose shell/exec. |
| Descriptor provenance/trust | Start with local pinned descriptors (revision/digest) and strict validation; optional signed descriptor provenance via the supply-chain direction for high-assurance use, not mandatory. |
| Model explanations vs nod explain | nod returns structured facts/evidence + limitations; any model-generated narrative remains client-side and is never an authorization input. |
| Simulation fidelity | Use read-only catalog operations and existing plan/diff/build-free previews; optional simulation adapters must label predictions and never claim exact runtime effects. |
| Plan scope (single host vs multi-host/integration/recovery) | Allow resolved target selectors within existing selectors and bounded host budgets; approvals/authority remain per underlying operation; start with fleet deploy/GitOps/build/integration/read-only ops and add recovery/secret ops only after their specs land. |
| Automatic rollback/compensation | No implicit rollback; descriptors may declare explicit catalog compensation steps (best-effort, audited) and underlying operations keep their own rollback semantics. |
| Run-record retention/privacy | Bounded private retention with summaries/digests; no secrets/raw prompts/model output; operator-configurable retention policy. |
| Multi-agent concurrency on one plan | Rely on underlying locks/authority and reject concurrent duplicate apply unless fully idempotent; no new distributed lock/consensus in plan runner. |
