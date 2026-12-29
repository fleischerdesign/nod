# nod — Nix-Aware Update and Security Automation Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-015](../adr/015-store-and-generations-management.md),
> [ADR-020](../adr/020-fleet-graph-and-inventory-export.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-050](../adr/050-fleet-ownership-and-deployment-locks.md),
> [ADR-054](../adr/054-rollout-gates-maintenance-windows-and-canary.md),
> [ADR-059](../adr/059-system-policy-composition-and-reload.md),
> [ADR-060](../adr/060-daemon-mediated-approvals-and-state-layout.md),
> [ADR-061](../adr/061-signed-audit-chain-and-verification.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-077](../adr/077-builder-pool-fanout-source-pinning-and-distribution.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [single-batch flake evaluation](single-batch-flake-evaluation.spec.md),
> [Nix SBOM and impact analysis](nix-sbom-and-impact-analysis.spec.md),
> [flake input mirror and registry](flake-input-mirror-and-registry.spec.md),
> [distributed evaluation cache](distributed-eval-cache.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [service-aware rolling upgrades](service-aware-rolling-upgrades.spec.md),
> [fleet bisect and attribution](fleet-bisect-and-change-attribution.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [GitOps rollout state/authority](gitops-rollout-state-and-authority.spec.md),
> [GitOps pull permits](gitops-pull-permits.spec.md),
> [rollout gates/canary](rollout-gates-canary.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [offline/air-gap operations](offline-airgap-operations.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

Nix flakes make input updates reviewable in principle: `flake.lock` records
locked revisions/hashes and `nod inputs`/`nod update` inspect/update them
(ADR-014). In practice, fleet operators still lack **Nix-aware update and
security automation**:

- discovering that a flake input/package/source has newer or security-relevant
  updates, and understanding what that means for affected hosts/services,
  closures, vulnerabilities and rollout plans, requires stitching together
  lockfiles, closure diffs, SBOM/vulnerability data and manual checks;
- there is no reviewable **change proposal** artifact binding the candidate
  lockfile/input change to semantic impact, CVE/advisory context, verification
  scenarios and rollout plan preview, with policy gates/approvals;
- forge/PR automation is either manual or vendor-specific; core should produce
  proposals and integrate through an open adapter port, never embed a forge
  SDK or auto-write tracked repositories without explicit review;
- there is no bounded scheduling/grouping/rollback/attempt model for repeated
  update discovery and proposals, nor signed provenance/audit evidence of why
  an update was proposed/verified/deferred.

The proposed direction is **Nix-aware update and security automation**: update
discovery for flake inputs/packages producing reviewable change proposals,
semantic closure/impact/CVE summaries, policy gates, verification-environment
and rollout-plan evidence, grouping/rollback/scheduling, provenance/audit—
extending flake/lockfile management, SBOM/impact and pre-rollout verification
without duplicate engines. It never performs automatic unreviewed writes and
never leaks secrets; forge integration exists only as an open adapter port.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Flake/lockfile management** (ADR-014,
  [flake-and-lockfile-management.spec.md](flake-and-lockfile-management.spec.md))
  remains input inspection, `flake.lock` parsing and the operator-invoked
  `nod update`/`nix flake update` write path. This direction reads lock/source
  state and emits reviewable candidate changes/proposals; it does **not**
  change existing `nod update` semantics or let automation silently run it. A
  user-approved apply still goes through existing lockfile update mechanisms/
  the proposal sink boundary.
- **Flake input mirror and evaluation cache** (proposed) provide pinned source
  bundles/snapshots and deterministic candidate evaluation results for offline/
  reproducible discovery/summary; update automation consumes their digests,
  not a second source-fetch/cache layer.
- **SBOM, vulnerability and impact analysis** (proposed,
  [nix-sbom-and-impact-analysis.spec.md](nix-sbom-and-impact-analysis.spec.md))
  owns SBOM extraction, vulnerability source adapter ports/matching and
  semantic impact/blast-radius. Proposals include **summaries/references** from
  those services (with unknown-data caveats); no second scanner/DB or impact
  engine.
- **Pre-rollout verification environments** (proposed) own declarative
  scenarios, ephemeral runtimes and signed evidence; update automation requests
  verification runs/evidence for a candidate and embeds refs/status in the
  proposal. It does not provision runtimes or define checks.
- **Fleet static analysis and service-aware rolling upgrades** (proposed)
  supply preflight findings and impacted workload/upgrade preview as proposal
  inputs/evidence; proximity/gates reuse their results rather than duplicate
  rule packs/service graphs.
- **GitOps model/plan/rollout authority and pull permits** (ADR-076–079,
  [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md),
  [gitops-rollout-state-and-authority.spec.md](gitops-rollout-state-and-authority.spec.md),
  [gitops-pull-permits.spec.md](gitops-pull-permits.spec.md)) own deployment
  planning/authority/state/execution. Proposals include a deterministic plan
  preview/plan hash for the candidate; deployment after merge/review happens
  through existing GitOps rollout, not this automation.
- **Build/distributed build/store-path distribution** (ADR-077/080–084) own
  closure realization/transfer; update automation uses existing build/plan
  previews/evaluation and never activates or mutates hosts. Build evidence/
  `RebuildVerify`/provenance can be referenced/linked in proposals.
- **Governance policy, approvals, audit and capability catalog** (ADR-051/
  059–063) govern discovery scope, proposal creation/submission, overrides and
  audit; approvals bind candidate/proposal digest where required. No second
  policy engine or tool list.
- **Supply-chain provenance and offline operations** (proposed) provide
  source/build provenance references, evidence transport and offline bundle
  mode for advisory/source data; discovery works offline with local data and
  states unknown/unavailable honestly.

Existing limits preserved: no forge-specific logic/SDK in `domain/`/
`application/`, no automatic unreviewed writes/commits/pushes/merges, no
secrets in proposals/logs/state/audit, no vendor scanner/DB in core, no public
discovery/DHT/SSH, no consensus/multi-writer scheduling, strict schemas/typed
errors, and bounded rates/attempts/retention.

## Goals and non-goals

### Goals

1. Discover candidate updates for flake inputs (and open-descriptor package/
   source updates) against the pinned lock/revision, using configured source/
   advisory adapters and pinned snapshots—producing canonical **update
   candidates** with reasons, ranges and source provenance.
2. Produce reviewable, deterministic, content-addressed **change proposals**:
   candidate base/proposed revision/lock digest, exact lockfile/input diff,
   affected hosts/services/closure impact summary, SBOM/CVE/advisory summary
   with source/unknown caveats, required policy/approvals, verification plan/
   evidence refs, GitOps plan preview/plan hash, grouping, rollback strategy
   and scheduling metadata.
3. Apply **policy gates**: severity/advisory thresholds, allowed inputs/sources,
   required group/verification/approval, deny/observe modes, expiry and
   bounded auto-approval only when explicitly configured and reviewed rules
   allow; default requires human review.
4. Integrate **verification environments and rollout planning evidence**:
   request/attach signed verification evidence (pass/fail/skipped/unsupported)
   and deterministic rollout plan preview bound to candidate digest; no
   activation/deployment here.
5. Provide an **open proposal sink/forge adapter port** (local patch/file
   bundle sink, optional forge PR/MR adapter as non-core adapter); core generates
   canonical proposal/patch data and records submission receipts—no vendor
   forge logic, credentials handling or API in domain/application.
6. Support **grouping, rollback and scheduling** with idempotent deterministic
   proposals, bounded rate/attempts/backoff, policy windows and bounded daemon
   scheduling (off by default) without global coordination/consensus.
7. Record **provenance/audit** of discovery inputs, advisory/source snapshots,
   policy/approval, verification evidence, submission/receipt and rollback
   proposal; never leak secrets and never claim CVE completeness.

### Non-goals and limits

- Not an automatic merge/update bot or continuous auto-deploy; no unreviewed
  writes to tracked repositories, branches, lockfiles, releases or hosts. Core
  never commits/pushes/merges/activates by itself; only explicit operator/
  approved adapter actions do.
- Not a vulnerability scanner/database, SBOM engine, impact engine, build
  system, rollout engine, verifier or forge API client; those are existing/
  proposed components or non-core adapters. No vendor forge/GitHub/GitLab code
  in core.
- Not a guarantee of security: advisory coverage/accuracy, lag, CVEs without
  advisories, unfixed upstream issues, non-reproducible builds or semantic
  regressions may be missed; "no CVE found" is never claimed safe.
- Not a general package manager updater; scope is flake inputs/lockfile-pinned
  sources and open-descriptor declared package/source updates through adapters,
  not arbitrary edits inside Nixpkgs/source trees by core.
- No automatic production deployment/rollout/rollback; rollback proposal plus
  existing GitOps/generation rollback only. No automatic approval bypass.
- No unbounded polling/attempts/proposals/rate or hidden network access;
  offline/air-gapped mode uses local/adapter-provided data and reports
  unavailable/unknown honestly.
- No secrets/credentials in proposals/candidates/audit/logs; forge tokens stay
  in adapter-private config/secret mechanism; no credential exfiltration.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply; G7 (secret handling), G10 (self-hosted parity) and G2 (DRY) are central.

### Domain model and ports

Pure domain types (working names):

- **`UpdateCandidate`** — canonical validated change candidate: candidate id/
  digest, base revision/lock digest/source snapshot digest, target input/package
  ref (lock input path/name or open descriptor package/source id), kind
  descriptor (open `update_kind_id`: flake input update, source update, package
  update through adapter), current→candidate locked revision/hash/version,
  source provenance refs (registry/input mirror/adapter id/version), discovery
  reason codes/advisory refs, bounded metadata, optional requested grouping
  hint. No arbitrary patch/shell/code from untrusted input.
- **`UpdateProposal`** — canonical signed/content-addressed reviewable
  proposal: proposal id/version/digest, base state (revision, lock digest,
  source snapshot digest, policy version), candidate set (ordered/digested,
  allowed grouping/splits), canonical lockfile/input diff and deterministic
  patch/change set descriptor (data referencing existing lockfile format; no
  vendor branch/PR identifiers in core), affected-host/fleet scope and
  `ImpactSummary` refs (closure/package diff, SBOM/CVE/advisory summary refs
  with unknown/unsupported metadata), static-analysis/preflight refs, service/
  rollout impact hint, verification plan/evidence refs and status, deterministic
  GitOps `plan_hash`/plan preview ref (candidate revision), required policy/
  approvals/checks and decision, rollback proposal (inverse candidate set/
  revert descriptor), scheduling/validity window, producer identity/signature,
  provenance refs, limits/caveats. Proposal digest excludes timestamps/live
  build durations/adapter session state; everything material is bound by digest.
- **`AdvisorySummary` / `ImpactSummary`** — bounded canonical summaries/
  references produced by SBOM/impact/vulnerability adapters: affected
  components/hosts/services, advisory ids/sources/severity classifications
  (open descriptors/values), version ranges matched/missed, closure/package
  change summary refs, unknown/unavailable source markers and confidence/caveats.
  Update core never invents vulnerability data; missing data explicitly unknown.
- **`UpdatePolicy`** — allowed inputs/sources/kinds, advisory/severity gates,
  allowed grouping rules (security-only vs combined, co-dependent inputs),
  required verification scenarios/evidence freshness, required approvals
  (human/default), auto-proposal/submission allowed sinks, rate/attempt budgets,
  validity/expiry, offline mode, rollback/retention rules. Combined with
  existing policy.
- **`UpdateCampaign/RunState`** — bounded persisted campaign/proposal lifecycle
  state: known base/source snapshots, candidate/proposal ids/digests, stage
  (`discovered|proposed|awaiting_review|verification_pending|verified|
  rejected|submitted|superseded|failed`), attempt/backoff/rate counters, sink
  receipts/refs, approval/evidence refs, last error; atomic versioned state per
  existing layout; no secrets.
- **`ProposalSubmission/Receipt`** — canonical submission request (proposal
  digest/payload or patch bundle, target sink descriptor, idempotency token) and
  signed/recorded receipt (sink descriptor, external ref/id as opaque bounded
  string, status, timestamp). Core never interprets vendor-specific IDs beyond
  bounded opaque data.
- **`GroupingPlan`** — deterministic grouping/split of candidates per lock/input
  dependencies and policy rules (security vs non-security, compatible/
  co-dependent inputs, max group size, rollback units); produces ordered
  proposals with stable ordering and no duplicate candidates across open
  proposals.
- Open descriptors for update sources/sinks, advisory/impact providers,
  grouping rules and proposal serializers; adapters external.

Ports:

- `UpdateDiscoveryPort` — enumerate available candidate updates from configured
  source adapters (upstream metadata/tarball/git data adapters, offline mirror/
  local data, package source adapters), return bounded candidates + provenance.
  No vendor SDK in application; real network adapters non-core/configurable.
- `AdvisoryImpactPort` — reuse SBOM/impact/vulnerability source ports/providers
  to summarize candidate closure/host/service/advisory impact; returns
  refs/unknown caveats without duplicating scanners/DBs.
- `ProposalSinkPort` — submit/update/query proposals via open descriptor:
  local deterministic patch/bundle directory sink (read-only proposal output,
  explicit destination only) and optional external forge/PR adapter
  (non-core). Returns receipt/status; no credential handling in core.
- `VerificationRequestPort` — request/verify pre-rollout verification scenarios/
  evidence for a candidate (reusing pre-rollout environments) and read status;
  no provisioner logic here.
- `RolloutPlanPreviewPort` — obtain deterministic GitOps plan preview/plan
  hash for candidate source revision/lock (via existing plan/evaluation ports);
  no deployment/activation.
- `UpdatePlannerPort` — pure domain grouping/ordering/proposal digest/rollback
  generation; `UpdatePolicyPort`/existing approvals/audit/state/observability;
  optional `UpdateSchedulerPort` bounded daemon loop/policy windows.
- Existing flake/lockfile, evaluator, build-graph preview, store/input mirror,
  provenance, identity/trust, policy/approval/audit ports.

### Open descriptors and protocol contracts

- **Forge/source neutrality**: sinks/sources/advisory providers are open
  validated descriptors (`sink_id`/`source_id`/`advisory_id` + version +
  capability/limits metadata). Core validates descriptors and operates on
  canonical proposal/patch/diff data; it never imports GitHub/GitLab/Bitbucket
  SDKs or branches on vendor names. Adapters live outside core (local sink may
  be in-repo/conformance proof). Unknown descriptors fail typed/config error.
- **Canonical proposal/patch data**: proposals contain canonical structured
  change data and (where a text patch is needed) deterministic patch bytes
  generated by the existing lockfile/source layer—not arbitrary shell scripts
  or executable code from advisory/source input. All text/ids bounded/
  sanitized; source/advisory data treated as untrusted input (no template
  injection/command execution). No secrets/credentials in proposal.
- **Idempotent submission**: submission payload includes proposal digest +
  idempotency token; adapters must create/update/report without duplicate
  proposals/PRs for same base+candidate set; receipts recorded. Re-submission
  after proposal change creates new digest/update semantics per adapter;
  conflicts/rejections typed. No force-push/history rewrite in core.
- **Node protocol (optional)**: if proposals/verification/plan previews are
  requested across nodes, an optional bounded feature (working name
  `update-proposal-v1`) or existing catalog/read-only/daemon operations carry
  proposal refs/status/verification requests over `nod-node/1` canonical JSON,
  signed/bounded/feature-negotiated. No new listener/SSH/discovery. Forge
  network access (if any) belongs in the adapter process/config, not core
  transport.
- **No hidden writes**: discovery/proposal generation is data-only; the only
  write paths are (a) local proposal output to explicitly configured path or
  (b) approved `ProposalSinkPort` submission. Existing `nod update` remains a
  separate explicit operator command; automation never calls it implicitly.
  Proposal application to a repo/branch/merge is external/reviewed (operator or
  approved adapter), not core.
- **Plan/verification binding**: proposal records candidate digest/revision and
  references deterministic rollout plan preview (`plan_hash`) and verification
  evidence digest/scenario set; if those aren't available at proposal creation,
  status is explicit pending/unavailable and policy decides whether proposal can
  proceed/be submitted (no fake evidence).

### State, consistency and idempotency

- **Deterministic proposals**: same base lock/source digests + candidate set +
  policy/grouping/rule version produces identical canonical proposal digest and
  ordering (timestamps/adapter run IDs/content URLs excluded from digest and
  kept as metadata). Candidate/proposal identity content-addressed; replay
  discovery yields same candidates/dedupe.
- **Campaign state/idempotency**: one local campaign per configured source/
  scoped repo/branch with bounded state (no global lock/consensus); discovery/
  proposal/verification/submission steps idempotent by digest+stage, duplicate
  triggers coalesce, conflicting state fails typed. Concurrent local runs
  serialized per campaign lock; no cross-site distributed scheduler.
- **Bounded rate/attempts/backoff**: per source/sink/repo max concurrent
  attempts, request rate limits, retry backoff on network/adapter errors,
  max proposals per window/retention; exhaustion stops typed and records status;
  no retry storm. Scheduling daemon optional/off by default, uses policy windows
  and bounded queue.
- **Grouping/superseding**: new candidates/proposals supersede older open
  proposals for same base/candidate scope with explicit status/link; old
  proposals immutable (marked superseded/expired) not rewritten. Grouping
  respects lock/input coupling; splitting security vs combined per policy;
  rollback proposal generated deterministically from base/candidate diff and
  references existing GitOps/generation rollback path; no auto-rollback of
  deployed systems.
- **Provenance/evidence storage**: proposal/advisory/verification/plan evidence
  refs content-addressed/verified with bounded retention; imported evidence
  verified via owning component rules; no partial submission on failed
  verification unless policy explicitly allows draft/observe mode.
- **Offline mode**: discovery/advisory/verification/sink use offline/local data
  or adapters; unavailable sources marked unknown; proposals can be exported
  as offline bundles/imported results via offline direction, never claiming
  freshness not present in data.

### Trust, security, policy, approvals and audit

- **Threat model**: compromised/malicious upstream source/advisory data or
  mirror; poisoned update candidate/source tarball/lock change; forge adapter
  credential theft or malicious adapter; unreviewed auto-merge/auto-deploy;
  proposal content/secret leakage; template/command injection via advisory/
  metadata strings; dependency confusion/typosquatting/ambiguous grouping;
  replay/stale proposal submission; policy/approval bypass; scanner/advisory
  hallucination or missing data false confidence; denial via unbounded polling/
  rate; cross-tenant source/forge access. Mitigations: treat source/advisory
  as untrusted validated data, canonical schemas/bounds/no execution, real
  content/lock verification/preview/verification evidence, explicit policy/
  approvals/plan binding, sink adapter least-privilege credentials outside
  core, no automatic write/merge/deploy, idempotent proposals/status,
  bounded rate/attempts, audit and honest unknown/limits.
- **Verification/policy before submission**: proposals are checked against
  update policy (allowed sources/inputs/severity/grouping/verification) and
  required approvals before submission; default draft/local output only.
  Policy/approvals bind proposal digest/base/candidate/scope and expire;
  overrides single-use approval + audit; no implicit break-glass. Severity/
  advisory thresholds use adapter-provided classifications with source/unknown
  caveats recorded.
- **No automatic unreviewed writes**: core never edits tracked files, locks,
  branches, remotes or hosts; explicit local proposal output path is
  user-configured and policy-gated; external submission is an adapter action
  after policy/approval and leaves a receipt; merge/deploy stays external/
  existing GitOps review. Proposal cannot carry executable code; applying a
  lock change via existing user flow is separately reviewed.
- **Secrets**: no credentials/tokens/private keys/secret values in candidates/
  proposals/diffs/summaries/audit/logs/state; forge/source credentials stay in
  adapter-private config/secret stores referenced by validated descriptor (never
  printed). Secret references in affected config summarized as names/ids
  only; redact diagnostics and bound fields. Offline/local proposal output
  inherits appropriate file permissions/policy.
- **Audit**: discovery run/proposal created/superseded/approved/denied/
  verification requested/outcome/submission attempted/receipt/rollback proposal/
  policy change/override emit signed audit entries through existing audit with
  actor chain/correlation/proposal digest/base/candidate/evidence refs and
  bounded detail; no secrets/unbounded patch dumps. Routine polling metrics/
  events separate.

### CLI, catalog, MCP and schemas

- Working read-only operations: `updates_status`/`updates_candidates`/
  `updates_proposal_show`/`updates_proposal_verify` (offline verification of
  proposal evidence/digests), `updates_plan_preview` maybe; mutating
  `updates_discover`, `updates_propose`, `updates_submit`, `updates_verify`,
  `updates_approve`/`updates_reject` and optional daemon config are
  policy/approval/audit classified in `application/catalog.rs` (single source).
  CLI can discover/propose locally offline from fixtures/adapters without
  daemon; submissions/scheduling follow daemon/policy conventions.
- Existing `nod update` keeps its exact semantics/CLI; new working namespace
  (for example `nod updates ...`) avoids overloading; final names in ADR.
  Local proposal output prints deterministic summary/path and never writes
  tracked files by default (`--output`/config for proposal directory only).
- Standard envelope/exit codes; JSON schemas committed/regenerated via
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`. MCP exposes catalog-
  derived read-only discovery/proposal status/verify and approval-gated
  propose/submit where policy allows; no shell/exec/SSH/repl/forge API tools,
  no arbitrary URL fetch tool, no repository write tool.
- Proposal/summary/evidence schemas versioned; changes bump schema/plan
  binding where approvals depend; old proposals/state rejected typed, no silent
  migration.

### NixOS module and configuration

- Strict, off-by-default `[updates]` (working name) config and matching module
  options configure enablement, discovery source/advisory/impact/sink adapter
  descriptors (paths/packages), allowed inputs/sources/kinds/severity policy
  refs, approval/verification/plan requirements, grouping/rollback/scheduling
  windows/rate/attempt limits, offline mode, proposal output paths and
  retention. Reuses existing flake/policy/approval/verification/pre-rollout/
  GitOps/provenance config and state layout; no forge vendor options/
  credentials in core config.
- Unknown fields, duplicate/invalid descriptors, escaping relative paths,
  contradictory policy/limits, secret-like keys and automatic-write settings
  that bypass review fail config/module evaluation typed. Module options stay
  generic; adapter credentials configured separately/private.
- Rollout compatibility: discovery/proposal generation local/offline needs no
  protocol change; remote verification/plan preview/sinks need negotiated
  features/schema/adapters; old state/proposals fail typed without silent
  fallback.

### Observability and errors

- Stable typed `updates.*` errors (for example `updates.disabled`,
  `updates.source_unavailable`, `updates.advisory_unavailable`,
  `updates.discovery_failed`, `updates.unsupported_kind`,
  `updates.proposal_invalid`, `updates.verification_required`,
  `updates.verification_failed`, `updates.plan_unavailable`,
  `updates.policy_denied`, `updates.approval_required`,
  `updates.sink_unavailable`, `updates.sink_rejected`,
  `updates.rate_limited`, `updates.limit`, `updates.conflict`,
  `updates.version_mismatch`) mapped into existing `NodError`/protocol
  contracts with bounded, secret-free details.
- Events for discovery run/candidates, proposal created/superseded/decided,
  verification requested/outcome, submission/receipt, rollback proposal,
  policy denial/override, scheduler skip/defer; metrics for candidates/
  proposals by kind/severity (bounded labels), verification outcomes, sink
  submissions/failures, rate-limit/backoff counters, scheduler runs with bounded
  labels (no repo URLs/PR ids/secret paths as metric labels).
- Progress/cancellation for discovery/verification/submission; failures leave
  proposal/campaign state recoverable, no partial submission claimed.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Candidate/proposal/summary model, grouping/rollback and fixtures

- Implement pure domain types/descriptors for candidates, proposals, grouping/
  rollback, policy/decisions, submission/receipts, campaign state and canonical
  digest/signing, with fixture discovery/advisory/impact/plan/evidence ports
  and fake sinks.
- Proof: unit tests for deterministic proposal/grouping/candidate ordering,
  canonical patch/lock diff representation, grouping coupling/splits, rollback
  inverse, unknown/secret-like field rejection, policy/severity/unknown-data
  behavior, duplicate/superseded state, idempotent submission token; property
  tests for canonical proposal digest; fuzz tests for proposal/advisory decoding
  bounds.
- Acceptance: identical fixtures produce deterministic proposal digests/
  grouping/rollback; no forge/shell/executable content in model; missing
  advisory/impact data explicitly unknown; defaults require review.

### Slice 2 — Local discovery/impact/plan summarization and proposal output

- Implement local discovery over existing lockfile/input/source adapters and
  offline/mirror data; integrate SBOM/impact/advisory ports (read-only refs/
  summaries), evaluation cache/plan-preview/static-analysis refs, local
  deterministic proposal/patch output sink and CLI read-only/propose workflow
  (no external submission/scheduling/verification execution yet) with schema
  snapshots and policy classification.
- Proof: integration tests over fixture flake/lockfile/closure/SBOM/impact/
  static-analysis data for discovery→proposal summary/diff/rollback; offline
  mode/unavailable sources marked unknown; no tracked repo mutation assertion;
  CLI policy/envelope/schema tests; secret/tenant redaction; existing
  `nod update` behavior unchanged.
- Acceptance: operators get reviewable deterministic proposals with semantic
  impact/CVE/unknown summary and plan preview refs locally; no external write
  occurs; policy denials typed; outputs secret-free.

### Slice 3 — Open sink boundary, verification evidence and plan binding

- Define `ProposalSinkPort` descriptor/conformance fixture + local directory
  sink; implement optional non-core forge adapter conformance boundary (test
  adapter, no vendor core); integrate pre-rollout verification request/evidence
  and GitOps plan preview/plan hash binding, approvals/audit, idempotent
  submission/receipts and superseding/rollback proposal.
- Proof: integration tests with fake sink+verification env+plan preview for
  policy/approval matrix, verification pending/pass/fail/unsupported, evidence
  bound to candidate/proposal digest, plan binding, duplicate submission
  dedupe/receipt, sink rejection/unavailable/rate limits, approval
  single-use/expiry, audit assertions; failure injection; conformance tests for
  sink adapter with no vendor logic in core.
- Acceptance: proposals can be verified/approved and submitted idempotently
  through open sink only when policy/approval/required evidence satisfied;
  failed/unavailable evidence blocks submission under policy; no unreviewed
  write/core forge code.

### Slice 4 — Bounded scheduling/grouping, offline bundles, VM/CI proof and docs

- Implement optional off-by-default bounded daemon scheduler (discovery cadence/
  policy windows/concurrency/rate/attempt backoff), grouping/superseding rules,
  offline bundle import/export of proposals/advisories/evidence/results,
  provenance refs, metrics/events/errors, CLI/MCP/NixOS docs and verification
  matrix limits; add end-to-end VM/CI-like proof and failure-injection matrix.
- Proof: scheduler tests for bounds/backoff/rate/deferral/policy windows and no
  duplicate proposals; offline export/import proposal/evidence verify; VM/
  integration proof with fixture/real flake lookalike source, local verification
  sandbox, deterministic GitOps plan preview and fake forge sink proving
  review→approval→submit→receipt without tracked repo auto-write; failure matrix
  (source/advisory unavailable/poisoned metadata, sink auth failure/rejection,
  verification timeout, budget exhaustion, clock/expiry); leak scan/audit
  verification.
- Acceptance: all documented limits/unknown-data/forge/offline behavior
  recorded/tested; default off; schema/CLI/MCP/NixOS docs updated; quality
  gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Automatic write/merge boundary | Core never auto-writes/commits/pushes/merges/deploys; default draft/local proposal output only; external submission via open sink adapter only after explicit policy/approval; merge/deploy stays external/GitOps review. |
| Forge integration model | Open `ProposalSinkPort` descriptors; local directory sink built-in/conformance; forge/PR adapters non-core configured externally; no vendor SDK/credentials in domain/application/logs. |
| Update scope and discovery | Flake input/lockfile-pinned updates plus open-descriptor package/source updates; source/advisory adapters non-core/offline-capable; no arbitrary source-tree edits by core. |
| Advisory/CVE summary honesty | Reuse SBOM/impact/vulnerability source ports; include source refs/severity/unknown/unavailable markers; never claim completeness/safety from absence of findings; no scanner/DB in core. |
| Verification/plan evidence alignment | Require/record pre-rollout verification evidence and deterministic GitOps plan preview/`plan_hash` per policy; pending/unavailable explicit; no submission as verified without evidence under require policy. |
| Grouping/rollback/scheduling | Deterministic grouping respecting lock/input coupling and security vs combined policy; immutable superseding proposals; rollback only a proposal (actual rollback via GitOps/generation); bounded off-by-default scheduler with rate/attempt/backoff/window limits; no global coordination. |
| Default policy/approval posture | Off by default; draft generation explicit; submission requires policy + review/approval (human by default); auto-proposal/auto-approval only explicit reviewed rule config; overrides single-use audit; severity thresholds configurable. |
| Secrets/privacy/offline | No secrets/tokens in proposals/state/audit/logs; adapter credentials private; offline mode discloses unknown/unavailable sources honestly; proposals/evidence exportable via offline bundles. |
