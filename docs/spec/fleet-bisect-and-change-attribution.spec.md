# nod — Fleet Bisect and Change Attribution Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-012](../adr/012-remote-closure-diff-preview.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-015](../adr/015-store-and-generations-management.md),
> [ADR-020](../adr/020-fleet-graph-and-inventory-export.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-029](../adr/029-post-activation-health-verdicts.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [remote closure diff preview](remote-closure-diff-preview.spec.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [fleet graph and inventory export](fleet-graph-and-inventory-export.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [health verdicts](health-verdicts.spec.md),
> [GitOps rollout state/authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [signed audit chain](signed-audit-chain.spec.md),
> [SBOM and impact analysis](nix-sbom-and-impact-analysis.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [flake input mirror and registry](flake-input-mirror-and-registry.spec.md),
> [distributed evaluation cache](distributed-eval-cache.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [service-aware rolling upgrades](service-aware-rolling-upgrades.spec.md),
> [nix-update automation](nix-update-automation.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md),
> [generation checkpoints/DR](generation-checkpoints-disaster-recovery.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md).

## Context and motivation

When something changes or breaks across a fleet, operators and agents currently
assemble the explanation ad hoc from generations, GitOps rollout state, health
verdicts, signed audit, closure diffs and flake input history. `nod` records
most of the primitives—deterministic plans, revisions, rollout/authority state,
closure diffs, health verdicts, signed audit, flake inputs—but it cannot answer
reliably:

- *Why did host/service X change after this rollout?* (which flake input
  update, source revision, closure path diff, config/policy change or
  integration change caused it);
- *Which change introduced this regression?* and *was it reproducible?*;
- *Search across a time window/history* for the change that first produced a
  symptom, with evidence rather than guesses.

There is no continuous fleet bisect or change-attribution capability: no
canonical timeline/candidate ordering, no bounded search plan or regression
oracle, no reproducible evidence record, and no safe sandbox-only automated
bisect. Operators also risk being handed opaque conclusions or automation that
mutates live infrastructure.

The proposed direction is **fleet bisect and change attribution**: read-only
"why did this change/break" explanation by default, deterministic candidate
ordering and bounded bisect plans over recorded history (revisions, flake
input updates, closure diffs, rollout/health/audit history and optional
isolated verification environments), reproducible evidence recording, and
automated bisect that mutates only isolated sandboxes under policy/approval—
with no history rewriting and no vendor forge logic in core.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Flake/lockfile and closure diff** (ADR-012/014,
  [flake-and-lockfile-management.spec.md](flake-and-lockfile-management.spec.md),
  [remote-closure-diff-preview.spec.md](remote-closure-diff-preview.spec.md))
  remain source/input inspection and semantic closure/package/unit diffing.
  Attribution consumes their results as change candidates/evidence; it does
  not reimplement diff tools or lockfile parsing.
- **GitOps plan/rollout state/authority and generations** (ADR-015/076/078,
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md),
  [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md),
  [store-and-generations-management.spec.md](store-and-generations-management.spec.md))
  provide revisions, `plan_hash`, epochs/sequences, successful/failed
  rollouts, host generations and rollback history. Attribution reads them and
  records reports; it never rewrites rollout/generation/audit history.
- **Health verdicts and signed audit** (ADR-029/061,
  [health-verdicts.spec.md](health-verdicts.spec.md),
  [signed-audit-chain.spec.md](signed-audit-chain.spec.md)) provide regression
  symptom data and who/when/what operational history. Attribution treats them
  as evidence (with timestamps/correlation), verifies signed audit where used
  and does not modify or "correct" entries.
- **SBOM/impact analysis** (proposed,
  [nix-sbom-and-impact-analysis.spec.md](nix-sbom-and-impact-analysis.spec.md))
  provides component/dependency/service impact and vulnerability context for
  suspect changes; attribution does not duplicate SBOM extraction/vulnerability
  matching and states unknown advisory data honestly.
- **Pre-rollout verification environments** (proposed,
  [pre-rollout-verification-environments.spec.md](pre-rollout-verification-environments.spec.md))
  provide the only execution environment for automated bisect/reproduction:
  exact closure/revision sandboxes, declarative scenarios/checks and signed
  evidence. Automated bisect mutates only those isolated environments, never
  live hosts; it reuses their provisioner/scenario descriptors/evidence.
- **Fleet static analysis and service-aware upgrades** (proposed) supply
  explainable change/fact/dependency/service context for attribution and
  candidate classification; no duplicate rule engine or service graph.
- **Flake input mirror/eval cache** (proposed) provide pinned source snapshots/
  lock bindings and deterministic evaluation results needed to reconstruct
  historical candidates offline; they do not provide the attribution search.
- **Provenance/checkpoints** (proposed) can supply verified closure/source/
  evidence references and historical restore baselines for sandbox candidates;
  attribution reports reference them rather than copying trust decisions.
- **Policy/approvals/audit and capability catalog** (ADR-051/060/061/063):
  read-only explanation uses policy-gated read operations; automated sandbox
  bisect, environment creation and overrides require existing policy/approvals/
  audit; reports/evidence are content-addressed artefacts, not authority.

Existing limits preserved: no history rewriting, no public discovery/DHT/SSH,
no new inbound listener, no vendor forge/CI logic in core, no consensus/multi-
writer history, no secrets in outputs/evidence, strict schema/versioning, and
honest limits when historical data/evidence is incomplete.

## Goals and non-goals

### Goals

1. Provide **read-only explanation** ("why did this change/break") over
   existing generations, revisions, flake input history, closure diffs,
   rollout/health/audit state, integration/static-analysis facts and SBOM/
   impact data, producing an explainable attribution report with evidence
   references and uncertainty—never mutating live state or history.
2. Build a **canonical change timeline/candidate set** with deterministic
   ordering from recorded authority/rollout sequence/epoch and revision/plan
   identity (timestamps as supporting metadata, not sole ordering) so results
   are reproducible across nodes/runs.
3. Define a **bounded bisect/search plan** over candidate changes with
   explicit budgets (candidates, steps, builds/time/bytes/cost), deterministic
   split order, stop conditions and clear inconclusive/ambiguous outcomes.
4. Provide a **regression oracle** contract: either evaluate a recorded/
   declared predicate over available evidence (read-only) or run a declarative
   verification scenario in an isolated verification environment
   (pre-rollout direction) when policy allows sandbox execution.
5. Record **reproducible signed evidence**: attribution/bisect report content-
   addressed and bound to query/scope, candidate sequence/set digest, oracle/
   scenario descriptor, evidence refs, budgets/results, environment/provisioner
   descriptors and outcome; outputs state what was proven vs inferred.
6. Support **automated bisect only in isolated sandboxes** with explicit
   policy/approval, resource/TTL bounds, no production secrets/live host
   mutation, evidence/audit, cancellation and cleanup—never rewriting git
   history/rollout records or invoking arbitrary scripts.
7. Integrate with SBOM/impact, static analysis, pre-rollout verification,
   provenance and rollout/audit history without creating a second history,
   forge, scheduler or evidence stack.

### Non-goals and limits

- Not a git-history rewriting/checkout automation tool, Git forge integration
  or CI system; no force-push, rebase, bisect of live repository history, or
  vendor API in core. Candidates come from recorded pinned revisions/source
  snapshots/bundles; forge interaction belongs to update/forge adapters (if
  any) and is out of scope here.
- Not a guarantee of causality: attribution identifies likely culprit changes
  with evidence and confidence/caveats; correlation, non-reproducible bugs,
  flaky/external causes, missing history or missing oracle may yield
  inconclusive/ambiguous results.
- Automated bisect never mutates live hosts, production traffic, shared
  mutable state, audit logs or repository history; only ephemeral isolated
  verification environments created through the provisioner port and cleaned
  up (best effort with honest orphan reporting).
- Not an oracle factory: external/hardware/network-dependent tests may be
  unsupported; skipped/unknown predicates never count as passing/failing.
- No secrets or secret values in queries/reports/evidence/logs; no production
  credential use in sandboxes by default; policy may allow short-lived test
  leases per pre-rollout rules only.
- No unbounded search/builds/retries or historic replay of arbitrary code
  outside isolated environments; no claim of solving all flaky failures.
- No consensus/multi-writer report history or distributed bisect coordination;
  reports are immutable artefacts, optional continuous observation is bounded
  local/coordinator-scoped.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G12 (verify before effect) and G13 (honest limits) are central.

### Domain model and ports

Pure domain types (working names):

- **`AttributionQuery`** — validated bounded request: scope (host/service/
  fleet/revision window), symptom/predicate descriptor ref (health verdict
  condition, scenario ref, explicit observation query), time/authority window
  (epoch/sequence/revision bounds, optional timestamps as hints), desired
  evidence kinds, mode (`explain|plan_bisect|run_bisect`), budgets and optional
  baseline/target revision ids. No shell/expression strings; predicate is a
  validated open descriptor.
- **`ChangeCandidate`** — canonical descriptor for a candidate change category
  (open validated `change_kind` descriptors; core kinds include source revision,
  flake input update, closure path/package diff, configuration/plan/policy
  change, integration desired-state change, build/verification evidence change):
  candidate id, sequence/order key (recorded authority/rollout sequence/epoch,
  revision/plan digest), subject refs (host/service/closure/input paths),
  change summary refs (closure diff/SBOM/impact input digests, lock diff,
  static-analysis report), source snapshot/lock binding, evidence refs and
  provenance metadata. Candidates are immutable data, no raw secret content.
- **`ChangeTimeline`** — deterministic canonical set/order of candidates in
  scope with digests/sources, completeness markers (missing history/revisions/
  records) and bounds/truncation; order rule versioned and documented.
- **`BisectPlan`** — deterministic bounded search plan: candidate range/split
  policy (for example binary split/halves with stable tie-breaks), oracle
  predicate descriptor, required evidence/environment profile, budgets (max
  steps/candidates/builds/wall time/bytes/concurrency), stop conditions
  (culprit found, range exhausted, budget exceeded, inconclusive/unsupported),
  policy/approval refs for sandbox execution. Plan digest excludes live
  timings.
- **`BisectStep/Result`** — step number, candidate subset digest, predicate/
  evidence refs, outcome (`pass|fail|inconclusive|unsupported|error`),
  environment/evidence ids, duration metadata, bounded reason; deterministic
  reduction state. Budget exhaustion produces explicit partial/inconclusive
  result, not a guess.
- **`AttributionReport`** — canonical signed evidence artefact: query digest,
  timeline/candidate-set digest, method (`explain|bisect`) and plan/step
  digests, findings/candidate rankings (suspect candidates with reason codes,
  supporting/contradicting evidence refs, confidence/uncertainty classification
  and missing-data caveats), culprit result if determined, changed entities/
  impact summaries (SBOM/impact/static analysis refs), environment/evidence
  refs, budgets/outcomes, producer/verifier identity/signature, timestamps.
  Report digest content-addressed; no secrets/unbounded logs.
- **`RegressionOracleDescriptor`** — open validated descriptor for a predicate:
  recorded-evidence predicate kind (health verdict event, observation
  comparison, audit event, rollout outcome) or verification scenario ref/
  environment profile; declares required evidence, reproducible flag and
  unsupported conditions. External oracle adapters must produce typed outcomes.
- **`AttributionPolicy`** — modes (read-only explanation allowed, sandbox
  bisect requires approval/policy), scope/tenant/trust-domain access, allowed
  evidence/oracle kinds, budgets, retention, continuous observation limits,
  override/approval semantics.

Ports:

- `ChangeHistoryPort` — read-only adapters over generations/rollout state,
  signed audit, health verdicts, flake/lock history and source snapshots,
  closure diff, SBOM/impact, static analysis and verification evidence;
  returns bounded candidate/evidence records. No adapter mutates history.
- `RegressionOraclePort` — evaluate recorded-evidence predicates offline over
  provided evidence; and/or request sandbox execution via the pre-rollout
  verification environment port (which owns provisioning/checks/cleanup).
- `VerificationEnvironmentPort` (reused from pre-rollout/elastic builders) —
  only for isolated sandbox runs under policy/approval; no direct provider
  logic in this direction.
- `AttributionReportStorePort` — content-addressed immutable report/evidence
  storage with bounds/retention (may reuse generic evidence/artifact store).
- `AttributionPlannerPort`/pure domain planner — deterministic timeline/
  candidate ordering, bisect split/selection and budget accounting.
- Existing policy/approval/audit/identity/trust, scheduler/daemon event hooks
  and capability/catalog ports.

Adapters: local history readers (state/audit/generations/health/rollout/
flake data), remote read-only peer operations where policy allows, SBOM/
impact/static-analysis/provenance readers, pre-rollout verification
environments for sandbox oracle, content-addressed report store, fake evidence
adapters for tests, optional external predicate adapter (non-core) with
conformance fixtures.

### Open descriptors and protocol contracts

- **Change kinds, oracle predicates and report schemas are open validated
  descriptors.** Unknown kinds/predicates fail typed unless an adapter is
  configured; adapters emit canonical typed candidate/evidence/outcome data.
  No vendor forge/webhook/issue-tracker logic in domain; optional external
  notification adapters consume immutable reports, not core.
- **No history rewriting/source mutation**: adapters only read recorded state/
  evidence and pinned source snapshots/bundles. Candidate reconstruction uses
  source-snapshot/lock digests (flake input mirror/eval cache/store-path) not
  mutable branch checkouts; historical data missing/unverifiable is marked
  incomplete, not fabricated.
- **Deterministic ordering versioned**: candidate order uses explicit recorded
  ordering keys (authority epoch/sequence, rollout sequence, plan/revision
  identity) with stable digest tie-breakers; wall-clock timestamps are
  metadata and timezone/clock skew is bounded. Changing ordering rule bumps
  timeline/plan version; reports record the rule/version.
- **Node protocol**: read-only explanation may call existing read-only
  catalog/peer operations under policy; an optional bounded feature (working
  name `attribution-v1`) could fetch signed reports/candidate refs/evidence
  availability over `nod-node/1` canonical JSON with identity/tenant binding
  and bounds. No new listener/SSH/discovery; automated sandbox execution uses
  the pre-rollout/elastic provisioner protocol boundary, not a new transport.
- **Report/evidence canonicalization**: deterministic canonical JSON, versioned
  schema, signature covering canonical bytes excluding signature; report binds
  query/timeline/plan/predicate/evidence digests; consumers verify
  signature/trust/freshness and can re-check evidence refs. Reports are
  evidence, not provenance transparency-log entries/rollout authority.
- **Oracle execution contract**: sandbox oracle only via declarative scenario
  descriptors from pre-rollout verification; outcome mapping is explicit
  (`passed->pass`, `failed->fail`, `skipped/unsupported->inconclusive/
  unsupported`, `error->error`), never inferred from logs or shell exit codes.

### State, consistency and idempotency

- **Read-only explanation**: no state mutation except bounded optional report
  storage/audit; repeated explanation with same query/evidence set yields
  canonical identical report content/digest. No locks needed beyond read
  consistency of evidence snapshots; if history is changing, report records
  the observed snapshot boundary (revision/epoch/audit head) so results are
  reproducible.
- **Sandbox bisect lifecycle**: plan/run id keyed by query+timeline+predicate+
  budgets+policy version/idempotency key; repeated identical request reuses
  existing in-progress/completed report per policy; conflicting same key fails
  typed. Each sandbox environment is created by the pre-rollout/elastic
  lifecycle with TTL/quotas/cancel/cleanup; reports record environment ids and
  evidence; crash/restart resumes planning from recorded step results or marks
  run interrupted/inconclusive; no double sandbox execution beyond configured
  retry budget.
- **Immutability/retention**: candidate/timeline snapshots and reports are
  content-addressed immutable data; storage bounded TTL/bytes/pins; refresh
  recomputes a new report rather than mutating old ones (old reports remain
  auditable until retention); indexes rebuildable. No consensus/multi-writer
  history.
- **Continuous observation (optional)**: a daemon hook may precompute
  read-only attribution reports on new rollout/health/audit events within
  bounded queue/rate/retention, off by default, local/coordinator scoped; no
  distributed coordination, alerts/paging or automatic remediation. Events
  missing/out-of-order still yield bounded/incomplete timeline markers.
- **Budget accounting**: max candidates/steps/builds/environment seconds/
  bytes/concurrency enforced before each step and in adapters; budget exceeded
  stops with typed status and partial evidence; no silent escalation.
- **Evidence consistency**: signed audit/health/rollout refs verified where
  trusted; unverifiable/unsigned records included only as untrusted/unknown
  evidence with caveat or excluded per policy; never silently upgraded.

### Trust, security, policy, approvals and audit

- **Threat model**: tampered/forged audit/rollout/health/evidence leading to
  wrong attribution; malicious or poisoned candidate/source snapshots;
  untrusted external predicate/notification adapter; oracle executing untrusted
  code/secrets in sandbox; cross-tenant data leakage via explanation/report;
  denial of service via unbounded search/builds; approval bypass for sandbox
  runs; report tampering/replay; privacy leakage via closure/package metadata
  or private source refs; false certainty from incomplete history.
  Mitigations: verify signed records/sources/provenance where trust required,
  candidate data from verified pins/digests, open descriptor validation/bounds,
  sandbox isolation/secret hygiene from pre-rollout, policy/approval/tenant
  scoping, budget/rate limits, immutable signed reports, explicit confidence/
  incomplete markers and audit.
- **Verification before use**: verify evidence signatures/trust/revocation,
  subject/digest bindings (revision/plan/closure), report signature/content
  digest and environment evidence before relying on them; mismatch fails typed
  or marks untrusted/inconclusive, never silently accepted. Read-only
  explanation respects read policy on targets/evidence; remote reads are
  audited where sensitive.
- **Policy/approvals**: explanation defaults read-only with policy-based access
  scoping; sandbox bisect/run requires explicit policy and approval where
  configured (bound to capability/query/timeline/predicate/budget/environment
  profile/expiry), audited; sensitive source/evidence access restricted by
  tenant/trust domain; overrides approval-gated and audited. No shell/exec
  escalation. Roles/labels are selectors not grants.
- **Secret/privacy hygiene**: no secrets/credentials/private keys in query,
  candidates, reports, evidence or logs; metadata classification/redaction
  from existing descriptors; source URLs/private paths omitted/redacted by
  default; sandbox checks use pre-rollout secret policy (no production secrets
  default). Reports are shareable evidence per policy but may include private
  closure/service metadata—classification required.
- **Audit**: report creation/verification, sandbox plan/start/step/stop/
  cancellation/cleanup, approval/override, denied policy access and continuous
  observation triggers emit signed audit entries via existing audit with actor
  chain/correlation/query/report digests and bounded detail; no secrets. Pure
  read-only status/metrics not audit-spammed.

### CLI, catalog, MCP and schemas

- Working read-only operations: `attribution_explain`, `attribution_search`
  (timeline/candidates), `attribution_report_show`/`verify`, `bisect_plan`
  preview; mutating `bisect_run`/`bisect_cancel` (sandbox only) and optional
  `attribution_observe` policy/approval/audit gated in
  `application/catalog.rs` (single source). CLI explanation works locally over
  local state/evidence without daemon; remote reads/sandbox runs follow daemon/
  coordinator/provisioner conventions.
- Exploration output: explainable report shows candidate changes, evidence
  refs, what is proven/inferred, missing history/oracle and limits; JSON
  schemas committed/regenerated via
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. MCP exposes read-only
  explanation/status/report tools and catalog-derived gated sandbox run where
  policy allows; no shell/exec/SSH/repl tools, no forge/history-rewrite tool.
- Existing `nod diff`/plan/status commands remain; attribution links/refs can
  be shown in explanation/status where schemas are versioned; no hidden
  default daemon scanning. Commands/flags for budgets/oracle refs use typed
  descriptors/IDs, not arbitrary scripts.

### NixOS module and configuration

- Strict, off-by-default `[attribution]` (working name) node/coordinator
  config and module options configure enablement, allowed history/evidence
  sources and oracle descriptors, read/sandbox policy refs, default budgets,
  report store/retention, continuous observation limits and pre-rollout
  environment references. Reuses existing `[gitops]`, audit/health, policy,
  state layout and provisioner/adapter config rather than duplicating keys.
- Unknown fields, duplicate/invalid oracle/history adapter descriptors,
  escaping paths, unbounded budgets and secret-like keys fail config/module
  evaluation typed. Module options stay generic; no forge/vendor options.
- Rollout compatibility: explanation needs no protocol/schema change beyond
  report DTO version; sandbox bisect requires matching pre-rollout/provisioner
  features and schema; old reports/state rejected typed, no silent migration.

### Observability and errors

- Stable typed `attribution.*`/`bisect.*` errors (for example
  `attribution.unavailable`, `attribution.history_incomplete`,
  `attribution.oracle_unsupported`, `attribution.predicate_invalid`,
  `attribution.evidence_untrusted`, `attribution.policy_denied`,
  `attribution.report_invalid`, `attribution.limit`,
  `bisect.budget_exceeded`, `bisect.approval_required`,
  `bisect.environment_failed`, `bisect.cleanup_failed`,
  `attribution.version_mismatch`) mapped into existing `NodError`/protocol
  contracts with bounded, secret-free details.
- Events for explanation started/completed/incomplete, candidate/timeline built,
  bisect planned/step outcome/budget stop/cleanup, report verified/denied;
  metrics for reports, candidate counts, step counts, sandbox duration,
  inconclusive rate, budget stops and denials with bounded labels (no revision/
  host paths as metric labels; digests/refs in reports/audit).
- Progress/cancellation/streaming for long searches/sandbox steps through
  existing contracts; cancellation cleans up sandbox environments per
  pre-rollout policy and leaves explicit interrupted evidence.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Read-only timeline, candidate model and explanation report

- Implement pure domain types for query/candidates/timeline/report/oracle
  descriptors, deterministic ordering/bounds, canonical report digest/
  verification and fixture history/evidence adapters (generations, rollout,
  health, audit, lock/closure diff fixtures, SBOM/impact refs).
- Proof: unit tests for deterministic ordering/tie-breaks/across reordered
  inputs, canonical report digest/signature/tamper, missing-history/
  truncated markers, secret-like field rejection, predicate descriptor
  validation, read-only guarantee (no state writes except report/audit);
  property/fuzz tests for query/report decoding.
- Acceptance: same fixture history/query yields identical report/digest;
  reports explain candidate changes with evidence refs and incomplete/unknown
  caveats; no history mutation or forge logic; no secrets.

### Slice 2 — Local history readers and "why did this change/break" explain

- Implement read-only history adapters over real local state/audit/rollout/
  health/generation/flake/closure-diff/SBOM-impact/static-analysis APIs and
  CLI/MCP read-only explain/search/report verify with schema snapshots and
  policy classification; no sandbox execution yet.
- Proof: integration tests over fixture state trees/audits/rollouts/health
  records and closure/input fixtures; signed audit verification/tamper
  rejection; policy/tenant read isolation; offline explanation; schema tests;
  determinism across ordering/restart; no writes to history verified by
  filesystem/state assertions.
- Acceptance: explanation answers change/regression questions over local
  recorded data with evidence and limits; read-only operation leaves
  state/rollouts/audit unchanged; untrusted/missing evidence marked honestly.

### Slice 3 — Bounded bisect planning and sandbox oracle via verification envs

- Implement deterministic bisect planner/budgets/stop conditions, recorded-
  evidence oracle evaluation and sandbox oracle through pre-rollout
  verification environment port (reusing provisioner/scenarios/evidence),
  policy/approval/audit gating, idempotent run state, cancel/cleanup and
  report binding; sandbox mutates only isolated environments.
- Proof: unit/property tests for split order/budget accounting/inconclusive
  outcomes/no guess on skipped; integration tests with fake verification env
  and evidence for pass/fail/error/unsupported, approval required/deny,
  crash/resume, cancel/cleanup/orphan, duplicate/conflicting runs, stale
  approval/plan binding; failure injection for environment/oracle failures.
- Acceptance: automated bisect touches only isolated sandboxes and records
  signed evidence/audit; stopped/inconclusive results never claim a culprit;
  approval/policy enforced; cleanup bounded/reported.

### Slice 4 — Continuous observation, cross-evidence depth, proof and docs

- Optional off-by-default daemon/coordinator observation hook with bounded
  queue/rate/retention, report verification API, SBOM/impact/static-analysis/
  provenance/checkpoint evidence enrichment, cross-host/tenant isolation,
  VM/integration proof (recorded history + sandbox bisect), docs/verification-
  matrix limits and benchmarks.
- Proof: integration/VM test over a rollout/generation/health/audit history
  fixture with real local artifacts and verification sandbox oracle proving a
  regression candidate end-to-end; failure-injection matrix (tampered audit,
  missing snapshot, unavailable oracle, budget exhaustion, provisioner
  failure, cleanup failure, cross-tenant read denial); continuous hook bounds/
  no-audit-spam tests; leak scan.
- Acceptance: all documented limits/unsupported oracle/history cases recorded;
  default read-only/off; schema/CLI/MCP/NixOS docs updated; no history
  rewriting/forge logic in core; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Default mode and mutation boundary | Read-only explanation by default; automated bisect opt-in/sandbox-only with policy/approval; never mutate live hosts, repository history, rollout/audit records or shared state. |
| Candidate ordering/timeline | Deterministic order from recorded authority/rollout sequence/epoch + revision/plan digests with stable tie-breaks; timestamps supporting metadata only; rule versioned; missing history marked incomplete. |
| Candidate source/history | Recorded pinned revisions/source snapshots/lock/closure/plan/evidence via existing adapters/mirror/cache; no git history rewriting or forge API integration in core. |
| Bisect algorithm/budgets | Deterministic split policy with explicit max candidates/steps/builds/time/bytes/concurrency; budget exceeded returns partial/inconclusive, never a guessed culprit. |
| Oracle execution and reproducibility | Recorded-evidence predicates read-only; execution only through pre-rollout verification scenarios/environments; skipped/unsupported/error mapped honestly; reproducibility flag recorded. |
| Continuous observation | Off by default; optional bounded local/coordinator daemon hook on rollout/health/audit events with rate/queue/retention limits; no distributed coordination/alerting/auto-remediation. |
| Evidence trust/privacy | Verify signed audit/evidence/provenance where required; untrusted evidence excluded or explicit caveat; classify/redact private source/closure metadata; no secrets in reports/logs/sandbox default. |
| External integrations/notifications | Optional non-core adapters consume signed immutable reports; no vendor webhook/forge/issue logic in core; no automatic external writes without explicit policy/approval. |
| Retention and sharing | Reports/candidates content-addressed immutable with bounded retention/pins; export/verify offline; sharing requires policy/tenant scope and classification. |
