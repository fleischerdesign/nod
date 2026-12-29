# nod — Service-Aware Rolling Upgrades Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-015](../adr/015-store-and-generations-management.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-026](../adr/026-universal-target-activation-contract.md),
> [ADR-029](../adr/029-post-activation-health-verdicts.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-054](../adr/054-rollout-gates-maintenance-windows-and-canary.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-067](../adr/067-ssh-free-execution-capability-routing-and-target-lock.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-079](../adr/079-signed-pull-permits-and-target-execution.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [deployment pipeline](deployment-pipeline.spec.md),
> [health verdicts](health-verdicts.spec.md),
> [rollout gates, windows and canary](rollout-gates-canary.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [GitOps rollout state/authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps pull permits](gitops-pull-permits.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [store and generations](store-and-generations-management.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [nix-update automation](nix-update-automation.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

`nod` rolls out host generations in dependency waves (ADR-025), with
deterministic GitOps plans, canary hold/health gates, rollout state/authority
and pull permits (ADR-054/076/078/079), and it can activate/rollback NixOS
generations. What it does not do is reason about **services/workloads** across
hosts during an upgrade:

- a host activation restarts every changed systemd unit at once; dependent
  services on other hosts or integrations may still be serving old/new mixes
  or receive traffic while a backend is restarting;
- there is no derived generic workload/service dependency graph (from NixOS/
  systemd and declared topology/integration edges) to order restarts and
  cohorts, avoid unnecessary restarts, or keep availability mid-upgrade;
- there is no explicit wave/cohort planning for services with drain/readiness/
  traffic-shift steps through an open traffic/ingress adapter, and no
  service-aware rollback/resume state;
- integration/application dependency ordering is not runtime-coupled today
  (ADR-088 `dependsOn` runtime/revision coupling is Phase B), so service-aware
  planning must state the boundary honestly rather than pretend coupling
  exists.

The proposed direction is **service-aware rolling upgrades**: derive a generic
workload/service dependency graph via adapters (NixOS/systemd and topology),
plan explicit service/host waves/cohorts, coordinate drain/traffic shifting
through open traffic/ingress adapters, enforce health gates and rollback, and
integrate with existing rollouts, approvals, audit and integration
dependencies—without a distributed consensus system, hardcoded vendor
schedulers/meshes or arbitrary scripts.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Deployment pipeline and rollout state/authority** (ADR-003/026/076/078,
  [deployment-pipeline.spec.md](deployment-pipeline.spec.md),
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md))
  remain the activation state machine, deterministic `plan_hash`, authority
  epoch/sequence, per-host resume/rollback and deployment locks. Service-aware
  planning extends the deterministic plan/state with workload/cohort metadata
  (versioned schema) and uses the same activation/rollback operations; it does
  not add a second rollout state machine or execution path.
- **DAG dependency rollouts** (ADR-025,
  [dag-dependency-rollouts.spec.md](dag-dependency-rollouts.spec.md)) provide
  host-level waves/dependsOn and cycle detection. The service graph adds
  workload-level ordering/cohorts inside/across those host dependencies, not
  a parallel host scheduler; conflicts/cycles fail plan validation.
- **Health verdicts, rollout gates/canary and maintenance windows**
  (ADR-029/054, [health-verdicts.spec.md](health-verdicts.spec.md),
  [rollout-gates-canary.spec.md](rollout-gates-canary.spec.md)) remain the
  probes, verdict rules, canary hold and policy windows. Service-aware upgrade
  gates consume the same health/probe contracts and existing canary/gate
  mechanisms; no duplicate health engine or policy windows.
- **GitOps pull permits and target execution** (ADR-079,
  [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md)) remain the
  signed permit/verification/activation boundary; traffic/drain actions and
  workload coordination are policy-gated typed steps/adapters whose state is
  reflected in rollout state, not unsigned scripts or new transport.
- **NixOS/systemd and store/generations** (ADR-015,
  [store-and-generations-management.spec.md](store-and-generations-management.spec.md)):
  NixOS activation/rollback and systemd unit state are authoritative; a
  workload-graph adapter reads unit dependency/listener/restart facts and can
  request declared workload restart/readiness operations only through
  validated capability/adapter ports. NixOS remains the source of truth for
  units; no second service manager.
- **Integrations/provider v2** (ADR-088,
  [integrations-and-provider-protocol.spec.md](integrations-and-provider-protocol.spec.md)):
  declared integration resources/checks are reused. ADR-088 states that using
  `dependsOn` for runtime/revision coupling is Phase B; service-aware upgrades
  integrate with that capability when available and must not claim runtime
  integration ordering today. Integration check results can feed health gates
  where already supported.
- **Fleet static analysis** (proposed) derives evaluation/topology/service/
  dependency facts and diagnostics; service-aware upgrades consume validated
  service/topology facts rather than parsing NixOS/unit files in domain.
- **Pre-rollout verification** (proposed) can validate candidate service
  scenarios before activation; service-aware upgrades reuse its evidence/gate
  contract as an optional preflight, not a required dependency.
- **Policy/approvals/audit** (existing governance/approvals/signed audit) govern
  drain/traffic changes, workload restarts, overrides and rollback; plan
  binding/approval covers cohort plans.
- **Update automation/bisect** (proposed) can consume the plan/evidence; no
  duplication here.

Existing limits preserved: no distributed consensus/leader election, no
global scheduler, no service-mesh/VPN/SSH, no arbitrary scripts/commands, no
vendor ingress/load-balancer/scheduler logic in domain, no public discovery,
no multi-writer state, no secrets in logs/state/audit, and honest limits where
platform/traffic adapters or redundancy are absent.

## Goals and non-goals

### Goals

1. Derive a generic **workload/service dependency graph** from NixOS/systemd
   facts and declared topology/integration facts through open adapters,
   normalizing dependency kinds (ordering/required/soft/part-of), listeners/
   endpoints, health probe references and restart impact without vendor
   specifics in domain.
2. Compute the **affected workload set** for a revision/plan (changed
   closures/units/configuration/services), avoiding restarts of unchanged
   workloads where the platform allows staged restart and stating when full
   host activation still restarts units.
3. Plan explicit **waves/cohorts** combining host dependencies with
   service/workload dependencies, readiness/drain requirements and availability
   constraints, deterministically incorporated into the rollout plan (versioned
   schema/plan hash).
4. Coordinate **drain and traffic shifting** through open traffic/ingress
   adapter descriptors (readiness, drain/undrain, weight/target changes,
   connection draining), idempotently and policy/approval-gated, with honest
   limitations when no adapter/redundancy exists.
5. Enforce **health gates and rollback semantics**: hold/stop before shifting
   to a failing cohort, restore traffic and roll back previous generation/
   workload state where supported, resume safely from durable state.
6. Integrate with existing **rollout waves/canary/health verdicts/approvals/
   audit**, deployment locks and (when Phase B exists) integration dependency
   ordering—without changing existing semantics when disabled.
7. Keep **state/consistency/idempotency** explicit: durable cohort/drain/
   traffic state, monotonic sequence/epoch binding, crash/restart recovery,
   no double-drain or double-activation, and bounded retries/limits.

### Non-goals and limits

- No distributed consensus, leader election, CRDT, global fair-share
  scheduling, dynamic membership or multi-writer state; existing
  coordinator-owned campaigns/epochs and per-host locks remain authoritative.
- No built-in load balancer, ingress controller, service mesh, scheduler,
  orchestrator, container runtime or cloud API; traffic/ingress and workload
  coordination are open descriptors/adapters (self-hosted or external), and
  vendor specifics stay outside core.
- No arbitrary scripts/hooks/shell commands in plans; steps are typed
  operations/declared adapter actions with policy/audit. `nod exec` remains
  separate argv-only capability; no SSH/PTY/new listener.
- No guarantee of zero downtime: it requires redundant capacity, working
  health/readiness checks and a configured traffic adapter; single-instance/
  stateful workloads or clients without retry may see interruption. State this
  honestly per plan/cohort.
- No service restart capability beyond what NixOS/systemd and validated
  adapters safely support; staged per-unit restart on a host may not avoid
  NixOS activation semantics for all units. When unsupported, plan uses host
  waves/cohorts and reports the limit.
- No automatic discovery of undeclared cross-host service dependencies or
  network traffic flows; graph edges come from declared/evaluated facts and
  adapters, and missing edges are documented as limits.
- No runtime integration dependency coupling before ADR-088 Phase B exists; no
  claim of integration revision ordering beyond existing declared checks.
- No unbounded drains/waits/retries; TTLs/limits apply and fail closed.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`WorkloadDescriptor`** — generic validated workload/service entity:
  workload id, kind descriptor id (open; built-in NixOS systemd service/unit
  adapter produces these), host ref, systemd unit name/selector descriptor
  (adapter-resolved), declared endpoints/listener refs, health probe refs
  (existing health/probe descriptors), restart/activation impact class
  (restart required / reload supported / unchanged—adapter reported),
  optional stateful/availability class label, dependency edges and source
  option/fact refs. No vendor names in domain.
- **`ServiceDependencyGraph`** — canonical sorted graph of workloads/endpoints
  and typed edges: ordering (`after`/`before`), requirement (`requires`/
  `wants`/`binds`), traffic dependency (service A routes to B), integration
  dependency refs (when declared/available), plus derived reverse edges and
  cycle detection. Edges carry provenance (fact/declaration/adapter) and
  confidence/limit markers; graph digest is deterministic.
- **`AffectedWorkloadSet`** — derived from plan/closure/unit/config diff and
  graph: changed workloads, dependents that may need restart/readiness wait,
  unchanged workloads to preserve, and unknown/unmapped items with reasons;
  excludes unrelated workloads from planned restarts where adapter supports
  staged operations.
- **`UpgradeCohort/WavePlan`** — explicit ordered waves of cohorts: host/
  workload set, prerequisites (previous cohort healthy), readiness/drain/
  traffic actions, health gate policy, rollback action set, concurrency
  limits, availability/impact note. Deterministic from graph/plan/revision/
  policy; timing/live health excluded from canonical hash. Integrates with
  existing host waves rather than replacing them.
- **`TrafficPolicyDescriptor` / `TrafficControllerDescriptor`** — open
  validated descriptor for traffic/ingress adapter: supported operations
  (drain/undrain, weight change, readiness query, connection drain status,
  target registration if applicable), endpoint/service selectors, limits,
  required capabilities. No hardcoded proxy/ingress vendor fields.
- **`DrainState/TrafficState`** — durable bounded record: target ref, planned
  state (`none|draining|drained|undrained|failed`), adapter descriptor id,
  idempotency key/sequence/epoch, observed readiness/drain observation refs,
  timestamps, last error; signed where protocol actions apply.
- **`ServiceUpgradeDecision`** — allow/hold/fail/rollback with typed reason
  (health verdict, readiness timeout, traffic adapter error, dependency
  unsatisfied, approval/policy denied, unsupported capability), bounded refs.

Ports:

- `WorkloadGraphPort` — derive workload entities/dependencies/listeners/health
  refs from NixOS/systemd and topology/integration facts via adapters; pure
  graph normalization/validation in domain; no file parsing in domain.
  Adapter examples: NixOS/systemd fact adapter (reusing static analysis/
  evaluator facts), topology adapter, optional external service-catalog
  adapter.
- `TrafficControllerPort` — `drain`, `undrain`, `shift/weight`, `readiness`/
  `observe` per open descriptor; adapters are self-hosted/external ingress or
  load-balancer integrations (non-core for vendor adapters), plus in-repo
  test adapter for conformance/proof. Must be idempotent/safe under retry.
- `WorkloadControlPort` — optional validated platform operations for staged
  workload restart/reload where supported by NixOS/systemd or runtime adapter
  (typed operations only; no shell); falls back to normal host activation/
  rollback when unavailable.
- Existing `HealthPort`/verdicts, `PolicyPort`, `ApprovalPort`, `AuditPort`,
  `RolloutStatePort`, `DeploymentLockPort`, `Build/Store/Activation` ports.
- Optional integration check/dependency port (ADR-088 extension/Phase B
  consumption; absent capability reported typed, not simulated).

### Open descriptors and protocol contracts

- **Generic workload/service graph**: edges derive from declared/evaluated
  systemd unit relationships (for example `requires`/`wants`/`after`/`binds`
  normalized via adapter) and fleet topology/integration facts; core does not
  parse unit files or hardcode NixOS-only semantics beyond descriptor output.
  Unknown edge/kind ids carried opaquely only if policy allows; unknown
  dependency kinds fail validation or are marked unknown (no unsafe ordering
  assumption). Graph is mapped to existing host waves; if service ordering
  contradicts host dependency waves, plan validation fails typed rather than
  silently ignoring.
- **Traffic adapters are open descriptors**: descriptor declares operations,
  selectors (service/endpoint/backend refs) and semantics; core treats
  traffic actions as typed policy-gated steps with idempotency keys/sequence
  and verification of observed state via `observe/readiness`. No proxy config
  syntax/vendor API in core; adapters perform vendor calls out-of-band and
  report typed outcomes. When no traffic adapter is configured, plan states
  host/activation-only mode and cannot claim availability preservation.
- **Drain semantics**: drain is not a shell hook; it is a declared adapter
  operation with bounded timeout and readiness/connection-drain checks. If the
  adapter cannot confirm drain/readiness, policy decides fail-closed hold/
  rollback vs explicit unrestricted mode (documented); default fail-closed.
- **Node protocol**: optional feature (working name `service-rollout-v1`) or
  extension of rollout permit/gate messages may carry bounded workload/cohort
  metadata and typed drain/workload-control requests/results on targets if
  required; canonical JSON, signed, tenant/trust-bound, replay-protected,
  feature-negotiated. Existing pull permits/activation remain authoritative;
  mixed peers refuse service-aware operations typed and fall back only if
  plan/policy explicitly allows host-waves-only mode (no silent downgrade).
- **Plan contract**: service-aware plan extension has explicit schema version
  and canonical digest included in the rollout plan/plan hash when enabled
  (versioned schema change); host waves/canary/gates/approvals remain existing
  structures. Timing/health observations never enter deterministic hashes;
  evidence refs/decisions are recorded separately.

### State, consistency and idempotency

- **Cohort/rollout state**: persist bounded service-aware plan metadata and
  per-cohort/per-target drain/traffic/workload state in the existing GitOps
  rollout state document/schema (versioned, atomic shared state writes,
  single-writer per rollout under deployment lock). State includes phase,
  cohort/wave index, completed cohorts, drain/traffic state per target with
  idempotency keys, health verdict/evidence refs, pending rollback/undrain
  steps and last error. Resume after crash restarts from last confirmed
  idempotent step; never double-drains/activates; conflicting/stale state
  fails typed (`service_rollout.state_invalid`).
- **Action idempotency**: every drain/undrain/shift/workload action has a
  stable idempotency key (rollout id/epoch/sequence/cohort/target/service/
  action) and monotonic sequence; adapters must accept replay/same-key and
  report observed state; an action result conflict fails typed. Retries are
  bounded with backoff; cancellation stops before next state transition and
  triggers rollback/undrain per policy, never leaves an unrecorded live change.
- **Rollback semantics**: previous generation/rollout state and traffic targets
  recorded before changes; rollback reverses traffic/undrain, restores/rolls
  back host generation via existing rollback operations under locks, verifies
  health and records evidence; if a traffic adapter or host is unreachable,
  rollback is best-effort, typed/visible, bounded retries, honest limit; no
  claim of guaranteed restoration of external traffic state without adapter.
- **No cross-coordinator mutable coordination**: one rollout authority/epoch
  owns a scope; no distributed consensus/global lock. Multiple coordinators
  use existing federation/ownership rules; conflicting cohorts/authority fail
  typed. Local adapter state is reconciled by observe/readiness, not assumed.
- **Health gate semantics**: after each cohort/before shifting traffic/
  proceeding to next wave, evaluate existing health verdicts/probes/canary
  modes; readiness must be confirmed per workload where adapter supports it;
  missing health data under required gate fails closed; observe mode records
  only (opt-in). Verdict decisions are recorded bounded in state/audit.
- **Limits**: max cohorts/services/edges/traffic actions/drain timeout/retry
  counts/plan size; preflight validation rejects unbounded/cyclic plans typed
  before any effect.

### Trust, security, policy, approvals and audit

- **Threat model**: malicious/buggy traffic adapter misrouting or draining
  wrong targets; spoofed adapter endpoint causing traffic hijack; compromised
  workload/host reporting fake readiness; dependency graph poisoning via facts
  (wrong ordering causes outage); stale/replayed drain/rollback action;
  policy/approval bypass for traffic changes; secrets/credentials in adapter
  config/logs; denial of service via stuck drain/unbounded retry; cross-tenant
  traffic controls. Mitigations: open descriptors bound to configured
  service/endpoint selectors, authenticated adapter identity/trust, signed
  permit/action envelopes with idempotency/epoch/nonce, readiness/health from
  trusted probes (attested where policy), fail-closed on unknown/missing
  observation, plan/approval binding, policy scoping/tenant binding, bounded
  timeouts/retries, audit, no secrets in plan/state/logs.
- **Policy/approvals**: service-aware plan enablement, traffic/ingress actions,
  staged workload controls, cohort concurrency, overrides and rollback are
  policy-controlled; destructive/traffic-affecting actions require approvals
  where policy demands, bound to capability/plan_hash/cohort scope/expiry;
  roles/labels are selectors not grants. Traffic adapter credentials stay in
  adapter private config/secret refs, never in plan/state/audit.
- **Audit**: cohort planned, drain/undrain/traffic shift requested/confirmed/
  failed, workload action, health gate hold, rollback, approval override and
  policy denials emit signed audit entries with actor chain/correlation/plan
  hash/epoch/cohort/evidence refs and bounded detail; no secrets or unbounded
  logs. Metrics/events cover observability separately.
- **Honest safety**: plan/report states availability assumptions (redundancy,
  traffic adapter coverage, unknown dependencies, stateful workloads, restart
  support); absence of a traffic adapter or health probe is explicit and
  cannot be silently treated as safe. Single-instance services may have
  downtime; no zero-downtime claim.
- **Isolation**: traffic controls scoped by tenant/trust domain; adapters
  receive only declared target selectors; no arbitrary target URL/name from
  untrusted input without policy/descriptor validation.

### CLI, catalog, MCP and schemas

- Working catalog/CLI operations: read-only `service_graph`/`rollout_plan_explain`
  (or plan preview fields), `service_rollout_status`; mutating operations
  remain existing rollout/apply/pull/approve capabilities extended with
  service-aware plan inputs/state, plus optional policy-gated traffic/drain
  and workload actions where exercised through rollout. If a distinct
  `service_rollout_*` operation is needed, it is added only to
  `application/catalog.rs` (single source) with read-only/destructive/open-
  world annotations; no shell/exec tools in MCP.
- Existing `nod plan`/GitOps plan preview shows service-aware waves/cohorts,
  affected workloads, drain/traffic requirements and limits without effect;
  `nod sync`/pull permits/activation reuse rollout execution with schema
  version bumps. CLI `--json` schemas committed/regenerated via
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
- Command-line flags/config parity follows existing patterns; no hidden
  default enablement. Machine envelopes/exit codes standard; MCP exposes
  read-only plan/status/explain and catalog-derived gated operations only.

### NixOS module and configuration

- Strict, off-by-default `[service_rollout]` (working name) config and matching
  module options configure enablement, workload-graph adapter descriptors,
  traffic/ingress adapter descriptors (paths/packages), health/gate policy
  refs, concurrency/drain/retry/timeout limits, failure behaviour and plan
  integration. References existing `[gitops]`, policy/health probes, identity/
  trust and deployment locks rather than duplicating them.
- Unknown fields, duplicate/unknown adapter ids, escaping paths, contradictory
  limits/modes and secret-like keys fail config/module evaluation typed.
  Module options stay generic; vendor ingress/load-balancer options live in
  adapter configs, not core module enums.
- Rollout compatibility: service-aware plan/state schema is versioned; enabling
  it requires matching nodes/adapters/state and rejects old/incompatible state
  typed; host-waves-only fallback is explicit config/policy only, never
  silent.

### Observability and errors

- Stable typed `service_rollout.*` errors (for example
  `service_rollout.unavailable`, `service_rollout.unsupported`,
  `service_rollout.graph_invalid`, `service_rollout.graph_conflict`,
  `service_rollout.traffic_adapter_failed`, `service_rollout.drain_timeout`,
  `service_rollout.readiness_failed`, `service_rollout.health_failed`,
  `service_rollout.policy_denied`, `service_rollout.state_invalid`,
  `service_rollout.rollback_failed`, `service_rollout.limit`,
  `service_rollout.version_mismatch`) mapped into existing `NodError`/
  protocol contracts with bounded, secret-free details.
- Events for cohort start/complete/hold, drain/undrain/traffic actions,
  workload actions, health gate outcomes, rollback and adapter failures;
  metrics for cohort duration, drained targets, readiness/drain failures,
  skipped/unsupported actions, rollback counts with bounded labels (no host/
  endpoint paths as high-cardinality labels; adapter/descriptor ids only).
- Progress/cancellation/streaming through existing contracts; stuck actions
  time out typed and leave state recoverable.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Workload graph model, derived graph and plan/cohort model

- Implement pure domain types/descriptors for workloads, edges, affected sets,
  cohorts/waves, traffic/health requirements, decisions and validation, plus
  fixture workload-graph adapters and existing fact/topology fixture inputs.
- Proof: unit tests for edge normalization/kinds, cycle/contradiction
  detection, graph digest determinism/order invariance, affected workload
  derivation from closure/unit diffs, unknown/unsupported kinds refusal,
  conflict with host DAG waves, plan/cohort canonical hash determinism;
  property/fuzz tests for graph/plan validation bounds.
- Acceptance: identical facts/plan produce identical service graph/cohort plan
  digests; cycles/contradictions fail before any effect; unchanged workloads
  are not marked for restart where fact says unchanged; no vendor/unit parsing
  in domain.

### Slice 2 — NixOS/systemd and topology graph adapters, plan preview integration

- Implement workload-graph adapter over evaluated NixOS/systemd facts and
  topology/integration facts; derive affected workloads and extend deterministic
  plan preview (`nod plan`/GitOps preview) with service-aware cohorts/limits
  without executing traffic/activation; version plan/schema changes.
- Proof: integration tests with multi-host/multi-service fixture flakes and
  mock systemd facts, plan preview shows cohorts, explain/limits, unchanged
  workloads and conflicts with host dependsOn; schema snapshot/config/module
  tests; determinism across ordering; no side effects in preview.
- Acceptance: plan preview exposes service-aware waves/cohorts/limits
  deterministically and binds to existing plan hash inputs; existing rollouts
  unchanged when disabled; unsupported platform capabilities are explicit.

### Slice 3 — Traffic/drain adapters, health gates and durable state/resume

- Implement in-repo test traffic/ingress adapter + conformance suite, drain/
  undrain/shift/readiness workflows with idempotency/sequence/timeouts,
  health/readiness gates using existing probe/verdict contracts, rollback/
  undrain semantics and persisted cohort/drain state in rollout state with
  resume/crash recovery.
- Proof: application/infrastructure tests for idempotent drain/undrain/retry,
  adapter failures/timeouts, readiness failure hold/rollback, health verdict
  hold, state crash/resume no double-drain/activation, epoch/sequence stale
  refusal, policy/approval/audit assertions, adapter credential isolation;
  failure injection matrix.
- Acceptance: failing cohort holds traffic/next wave fail-closed; resume
  continues from confirmed state; rollback restores traffic/previous
  generation where adapter/platform supports and reports best-effort limits;
  no secrets in plan/state/audit.

### Slice 4 — Full rollout integration, staged workload ops, integration Phase B
hook, VM proof and docs

- Integrate service-aware cohorts with existing host waves/canary/approvals/
  pull permits/state, optional typed workload-control adapter when supported
  (otherwise host activation), optional integration-dependency consumption
  when ADR-088 Phase B exists (absent capability typed), metrics/events/
  errors, VM/integration proof with test traffic adapter and multi-host
  services, docs/verification-matrix limits.
- Proof: VM/integration test with two/three NixOS hosts/services and test
  traffic adapter proving ordered upgrade/drain/readiness/rollback, no
  unnecessary restart of unchanged workload where supported, deny/approval/
  audit paths, crash/resume, mixed peer refusal; failure injection for
  adapter/health/traffic errors; benchmark/limits documentation.
- Acceptance: existing rollout semantics unchanged when off; all documented
  zero-downtime/unsupported limits match tests; no consensus/vendor/script
  execution in core; schema/CLI/MCP/NixOS docs updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Workload graph source and generic scope | Derive from validated NixOS/systemd + topology/integration facts via adapters; represent generic workloads/edges; no unit-file parsing/vendor enums in domain; unknown/undeclared dependencies are explicit limits. |
| Traffic/ingress integration | Open `TrafficControllerDescriptor`/port with declared drain/undrain/readiness/shift operations; in-repo test adapter proves boundary; real ingress/load-balancer adapters are non-core; no traffic adapter means host-waves-only mode and no availability claim. |
| Default rollout mode | Off; when enabled start observe/plan-preview only then policy/approval-gated execution; host-waves-only fallback explicit config, never silent; fail-closed when required drain/readiness cannot be confirmed. |
| Staged workload restart vs full activation | Use typed platform workload-control adapter only where NixOS/systemd can safely restart/reload; otherwise rely on host activation/cohorts and report that unchanged units/other units may still restart. |
| Cohort/wave algorithm and plan hash | Deterministic topological cohorts with configured max parallelism/availability constraints, integrated into versioned plan/plan_hash; timing/live health excluded; conflicts with host DAG fail typed. |
| Rollback guarantees | Record previous generation/traffic state before effects; rollback reverses drain/traffic and host generations through existing operations; best-effort/typed failure if adapter/host unreachable; never claim guaranteed restoration externally. |
| Integration runtime dependency coupling | Reuse ADR-088 Phase B when available; do not claim pre-Phase-B integration ordering; map integration check/probe results to existing health gates only where supported. |
| State/idempotency ownership | Extend existing rollout state document/schema under single-writer deployment lock; idempotency keys/sequence/epoch for drain/traffic/workload actions; bounded retries/timeouts; no consensus/CRDT. |
| Secrets/adapter credentials | Adapter credentials/secret refs stay in adapter/config private stores; never in plan/state/audit/logs; traffic controls tenant/domain scoped by explicit policy. |
