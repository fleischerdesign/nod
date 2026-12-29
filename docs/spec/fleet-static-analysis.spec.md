# nod — Fleet Static Analysis Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-011](../adr/011-parallel-flake-discovery-and-timeout-resilience.md),
> [ADR-020](../adr/020-fleet-graph-and-inventory-export.md),
> [ADR-024](../adr/024-single-batch-flake-evaluation.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-047](../adr/047-machine-interface-contract.md),
> [ADR-062](../adr/062-cli-policy-coverage-and-mcp-surface.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [single-batch flake evaluation](single-batch-flake-evaluation.spec.md),
> [parallel flake discovery](parallel-flake-discovery.spec.md),
> [fleet graph and inventory export](fleet-graph-and-inventory-export.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [remote closure diff preview](remote-closure-diff-preview.spec.md),
> [Nix SBOM and impact analysis](nix-sbom-and-impact-analysis.spec.md),
> [CLI policy/MCP surface](cli-policy-and-mcp-surface.spec.md),
> [pre-rollout verification environments](pre-rollout-verification-environments.spec.md),
> [service-aware rolling upgrades](service-aware-rolling-upgrades.spec.md),
> [nix-update automation](nix-update-automation.spec.md),
> [fleet bisect and attribution](fleet-bisect-and-change-attribution.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

`nod` evaluates fleet flakes and knows host/topology graph, deployment DAG,
integrations and deterministic GitOps plans. Evaluation catches type/option
errors, but many fleet-level errors are only discovered after building or
activating hosts:

- two hosts or services declare conflicting host ports, or a firewall blocks
  a dependency/ingress path that a service needs;
- service/systemd dependencies or integration `dependsOn` declarations form
  contradictions; DNS names, TLS certificate names and service listeners do
  not line up across hosts;
- mandatory secret references point to missing/unknown descriptors or wrong
  types in declared configuration, or a host references a secret that fails
  policy/allowlist checks;
- rollout/topology assumptions (target dependencies, ingress/proxy chains)
  contradict evaluated configuration.

`nod` has no cross-host static analysis: there is no normalized fact model, no
open rule/check pack mechanism, no explainable diagnostic referencing the
source option/affected entities, and no preflight in `nod plan`/check/CI or
GitOps planning. Existing tools check one machine or one language in
isolation.

The proposed direction is **fleet static analysis before build/rollout**:
evaluated NixOS/fleet facts plus open validated rule/check packs produce
explainable, deterministic, bounded diagnostics (typed findings/severity) that
integrate into `nod plan`/check/CI and GitOps preflight, with policy
enforcement modes. It adds no second Nix parser and no vendor rules in
`domain/`.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Flake evaluation and discovery** (ADR-011/024,
  [single-batch-flake-evaluation.spec.md](single-batch-flake-evaluation.spec.md),
  [parallel-flake-discovery.spec.md](parallel-flake-discovery.spec.md)) remain
  the only way NixOS/fleet declarations are evaluated. Fact extraction uses
  existing evaluated metadata/JSON plus open evaluator fact-extractor adapters
  over the evaluator port; there is **no second Nix parser** or source-text
  regex analysis in domain.
- **Fleet topology graph and inventory** (ADR-020,
  [fleet-graph-and-inventory-export.spec.md](fleet-graph-and-inventory-export.spec.md))
  provides normalized hosts/roles/tags/architecture/topology edges. Analysis
  consumes that graph and fact sources rather than inventing a second topology
  model; export formats remain renderer adapters.
- **Integrations/provider v2** (ADR-088,
  [integrations-and-provider-protocol.spec.md](integrations-and-provider-protocol.spec.md))
  provides declared integrations/resources and `dependsOn` names/cycles.
  Static analysis validates declared facts (for example resource ownership/
  DNS/TLS/secret references) from declarations; runtime dependency coupling
  remains ADR-088 Phase B and is not claimed here.
- **DAG dependency rollouts / GitOps plan** (ADR-025/076,
  [dag-dependency-rollouts.spec.md](dag-dependency-rollouts.spec.md),
  [gitops-v2-model-and-plan.spec.md](gitops-v2-model-and-plan.spec.md))
  provide target dependency waves and deterministic `plan_hash`/preview.
  Analysis is a preflight step/gate input and does not replace wave planning or
  plan hashing; findings/evidence feed policy decisions.
- **Health/rollout/VM verification** (ADR-029/054/057) remain post-activation
  runtime checks and test proofs. Static analysis is preflight only and must
  not claim runtime health; pre-rollout verification (proposed) covers
  scenarios requiring execution.
- **SBOM/impact analysis** (proposed) relates closure/dependency data to
  packages/services and topology. Static analysis focuses on declarative
  fleet/configuration contradictions; shared topology/facts and diagnostic
  model are cross-linked, not duplicated.
- **Capability model/catalog/CLI** (ADR-063/047/062): rule/fact/check
  descriptors are open validated data; new read-only analysis operations live
  in `application/catalog.rs` and follow envelope/exit-code contracts. `nod
  check` remains a read-only CLI leaf; `nod plan`/GitOps preflight can include
  analysis results per policy without creating a second tool list.
- **Policy/approvals/audit**: enforcement modes use existing policy/approval/
  audit primitives; findings are deterministic data and audited when they gate
  or override. No parallel policy engine.

Existing limits preserved: no public discovery/DHT/SSH, no second Nix
evaluator/parser, no vendor-specific rule logic in core, no consensus/multi-
writer state, strict schemas/typed errors, bounded analysis and honest
coverage limits (static analysis cannot prove runtime reachability).

## Goals and non-goals

### Goals

1. Define a **normalized, open fleet fact model** (hosts, options, services/
   units, listeners, firewall/network rules, DNS names, TLS certificate names,
   declarative dependencies, integration resources, secret references,
   topology edges) populated by validated fact-extractor adapters.
2. Define **open validated rule/check packs**: rule descriptors declare needed
   fact kinds, parameters, severity defaults and a deterministic check
   logic/expression contract; built-in packs cover port conflicts, firewall/
   topology contradictions, service-dependency contradictions, secret-reference
   errors, DNS/TLS contradictions and safe cross-host invariants.
3. Produce **explainable findings** with stable rule id/version, severity
   (`info|warning|error` plus policy-mapped enforcement), bounded message key
   and parameters, affected entity refs, and source option paths (plus source
   location when the fact extractor supplies it—never guessed).
4. Integrate into **`nod plan`/`nod check`/CI and GitOps preflight** as
   deterministic preflight report/gate; support policy modes
   `off|observe|warn|deny` with fail-closed typed denial on enforced errors and
   approval-gated overrides.
5. Keep analysis **deterministic and bounded**: canonical fact/report digests,
   stable ordering, explicit limits on hosts/facts/rules/findings/time/output,
   truncation/omission visible and never silently treated as clean.
6. Remain **vendor-agnostic and DRY**: rule packs/adapters are open
   descriptors; NixOS-specific extraction sits in infrastructure adapters;
   domain holds only pure fact/rule/diagnostic types and deterministic
   evaluation over validated data.

### Non-goals and limits

- Not a Nix parser/typechecker or replacement for `nix flake check`/NixOS
  module evaluation; it consumes evaluated facts and may miss issues not
  represented in extracted facts.
- Not a runtime scanner, network probe or proof of reachability/security; no
  claim of finding all vulnerabilities, dynamic DNS state, real firewall
  behaviour or TLS chain validity.
- No arbitrary scripting/turing-complete rule language or embedded shell in
  core; custom rule packs integrate through validated descriptors/adapters (and
  are non-core if they need host-specific logic), never code fetched from a
  flake in domain.
- Not a vendor linter: no hardcoded cloud/ingress/firewall/secret vendor
  semantics in domain; vendor-specific facts/rules live in descriptor-driven
  adapters, and rules may be disabled by policy.
- Static analysis does not remediate or mutate config by itself; no auto-fix
  or automatic edits.
- No unbounded whole-repository analysis across arbitrary targets; bounds and
  explicit scope selection apply. No claim that "no findings" means safe.
- No consensus/multi-writer state; reports are deterministic artefacts/
  evidence.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names):

- **`FactKindDescriptor`** — open validated id/version/schema for a fact type:
  identifier, value schema/version, bounded cardinality, subject/entity
  reference kinds, secret-safety classification and description. Domain
  validates descriptors and fact envelopes structurally; unknown fact kinds are
  rejected unless a descriptor is registered.
- **`FleetFact`** — canonical bounded record: `fact_kind_id`, version, subject
  entity ref (host id, workload/service id, integration id, resource id,
  network/zone id, etc. as validated open entity refs), optional source
  provenance (`option_path`, optional source location descriptor supplied by
  extractor, evaluator/adapter descriptor id/version), canonical value, and
  digest. Facts never carry secret values; secret references are validated
  names/ids only.
- **`FleetFactSet`** — canonical sorted set of facts with digests, scope
  (targets/hosts/integrations), extraction metadata (evaluator profile/source
  snapshot digest/lock digest), truncation flags and total counts; deterministic
  digest independent of map order.
- **`AnalysisRuleDescriptor` / `RulePackDescriptor`** — open validated metadata
  for a rule/pack: id/version, required fact kinds/parameters, default
  severity, message key/parameter schema, stable documentation key and limits;
  and a declarative rule contract (typed query/predicate over bounded facts, no
  script/unsafe code). Built-in packs implement this contract in pure domain;
  external packs use `RulePackPort` adapters that must produce the same typed
  findings and pass conformance fixtures. Duplicate rule ids/versions fail
  validation.
- **`Finding`** — deterministic diagnostic: rule id/version, finding code/
  message key with bounded parameters, severity, affected entity refs (sorted),
  source option path(s) and optional source locations, related facts/evidence
  refs (bounded digest refs, no raw sensitive values), optional remediation
  hint descriptor key (no shell command), fingerprint/digest for stable
  identity. Explainability is mandatory: every finding cites the rule and the
  facts/option paths that triggered it.
- **`AnalysisReport`** — versioned canonical report: scope, fact-set digest,
  rule-set/descriptor digest, findings (sorted deterministic), counts by
  severity, `truncated`/`omitted` flags with reasons, elapsed-time not part of
  canonical digest, analysis schema/version and tool/adapter descriptors.
  Report digest is content-addressed; reports are evidence artefacts, not
  state mutations.
- **`AnalysisPolicy`** — enabled packs/rules, severity overrides/waivers
  (scoped to finding fingerprint/entity with optional expiry/approval),
  enforcement mode (`off|observe|warn|deny`), required scopes/skip rules,
  limits/budgets and precedence. Policy combines through existing policy
  composition; deny mode fails closed typed.

Ports:

- `FactExtractorPort` — extract validated facts from evaluated flake/fleet
  metadata, topology graph, integrations declarations and policy/secret
  descriptors through adapters; returns fact sets/bounded errors. No domain
  parsing of `.nix`/TOML config text; adapters use existing evaluator/topology/
  integration APIs.
- `RulePackPort` — evaluate a registered pack/rule against a fact set and
  policy, returning findings and bounds; pure built-in evaluator in domain plus
  adapter conformance boundary for custom packs.
- `AnalysisPolicyPort` / existing policy/approval/audit ports — decide
  enforcement, waivers/overrides, audit denials/overrides.
- `AnalysisReportStorePort` — optional content-addressed report/evidence
  storage for plan/rollout/CI references (can reuse existing generic evidence/
  artifact storage; no Nix closure transfer).
- Existing topology/evaluator/integration/GitOps plan hooks for preflight
  integration.

Adapters: NixOS/flake fact extractor over evaluated metadata/JSON and module
option paths; topology adapter from `FleetTopology`; integration declaration
adapter; policy/secret-reference descriptor fact adapter; rule-pack
conformance test adapter; report store; CLI/CI output adapters.

### Open descriptors and protocol contracts

- **Facts/rules are open validated data.** Fact and rule/check descriptors are
  versioned, structurally validated, bounded; unknown fields/kinds fail typed;
  secret-like keys/categories are rejected by schema. Entity refs and option
  paths are validated bounded strings, not arbitrary code. Built-in rules have
  stable ids/versions; changing semantics bumps rule version/fingerprint.
- **No second Nix parser.** Facts come only through evaluator/topology/
  integration adapters. If an evaluator cannot expose a needed value in
  bounded JSON/metadata, the extractor adapter can evaluate a declared query
  via the existing evaluator port; domain never invokes Nix or reads source
  files. Source locations are included only when supplied reliably by the
  adapter; otherwise the option path is reported and file/line omitted.
- **Deterministic rule contract**: rules operate on canonical sorted facts
  with validated parameters and produce sorted findings; no ambient time/random
  /filesystem/network access. Rules are bounded by declared fact-count/work
  limits. Declarative constraint expressions may be used for simple core packs;
  custom packs requiring logic run through `RulePackPort` adapters validated
  against conformance fixtures and cannot fetch code from analysed flakes or
  bypass bounds. No shell/exec.
- **Transport/protocol**: analysis is local/coordinator-side preflight over
  already-available flake/topology data; no new remote protocol is required for
  core. A future/optional node-protocol feature to fetch remote fact sets or
  distribute signed analysis reports would follow `nod-node/1` canonical JSON,
  version/feature negotiation, bounds and identity/trust; reports are data.
  No new inbound listener, no SSH, no public discovery.
- **Plan/GitOps integration contract**: analysis report digest and policy
  outcome are inputs/evidence in `fleet_plan`/GitOps plan preflight and CI/check
  outputs. Plan hashes include analysis policy/config inputs where they affect
  approval binding (versioned schema change), never live timing/truncation
  metadata; observe findings do not change plan hash unless policy binds them
  (documented in implementation spec).

### State, consistency and idempotency

- Analysis is **pure and read-only** over evaluated inputs: same fact set +
  rule set + policy + limits yields byte-identical report digest and finding
  order/fingerprints across runs/machines (modulo explicitly versioned
  adapter/extractor versions). No persistent mutable analysis state; caches
  of reports/facts if added are content-addressed and rebuildable with
  explicit invalidation on source/lock/evaluator/fact-extractor/rule versions.
- Report storage (if enabled) uses content-addressed atomic writes, conflict
  rejection, bounded retention and read verification; reports reference fact
  digests and can be re-inspected offline. No consensus/multi-writer store.
- Waivers/overrides are scoped, bounded records (fingerprint/entity/rule/
  expiry/approval reference) validated against policy; they do not mutate
  reports, only decision evaluation. Expired/unknown waivers fail closed under
  deny mode.
- Limits: explicit bounds on hosts/facts/facts per host/rule count/findings/
  report bytes/analysis time; truncation sets `truncated`/reason and is a
  finding/denial under enforce policy where configured. Bounded scope
  selection uses existing target selector semantics.

### Trust, security, policy, approvals and audit

- **Threat model**: untrusted flake/module/flake input injecting misleading
  facts/large data; malicious or buggy custom rule pack; fact extractor
  evaluating arbitrary code (inherent to Nix evaluation; existing evaluator
  isolation boundaries apply); secret leakage via fact/report/option paths;
  waiver abuse to silence errors; cross-tenant fact leaks; analysis DoS via
  huge graph; false confidence/overclaim from static results.
  Mitigations: evaluated facts bounded/canonical and schema-validated, fact
  extractor adapters run in infrastructure with existing evaluator trust/
  isolation and no secret-value access, secret-like key rejection/redaction
  and references only, rule descriptors/bounds/no ambient access, policies
  requiring signed config/trust for custom packs, waivers approval+expiry+
  audit, report access policy/tenant scoping, and explicit coverage/limits
  documentation.
- **Verification/policy**: findings themselves don't execute anything; policy
  enforcement runs before build/rollout. Under `deny`, error findings block
  plan/preflight/rollout typed (`analysis.denied`); warnings/info reported or
  denied per policy; waivers require explicit configured scope and approval
  where policy demands, bound to capability/plan/finding digest, audited.
  `observe`/`warn` never alter existing behaviour silently; default off.
- **Secret safety**: facts may include secret reference names/descriptor ids
  and policy predicates, never secret values; output/report/CI logs redact
  sensitive fields per classification, reject secret-like keys and bound
  message parameters. Diagnostics can identify missing/invalid secret
  references without revealing secret material.
- **Audit**: enforcement denials, waived findings, policy/rule-set changes,
  custom pack use (if policy requires) and overrides emit signed audit entries
  with actor chain/plan hash/report digest/finding refs and bounded detail; pure
  report generation is logged as bounded events/metrics (report digest may be
  audit detail when used as preflight evidence).

### CLI, catalog, MCP and schemas

- Working operations: read-only `fleet_analyze`/`analysis_check`/`analysis_
  explain`/`analysis_report_show` exposed via catalog/CLI/MCP as read-only with
  standard envelopes; optional mutating `analysis_waive`/policy override
  operations policy/approval/audit gated in `application/catalog.rs` (single
  source). Existing `nod check` can include/extend analysis output per config
  while remaining read-only `cli_check`; `nod plan`/GitOps plan can show
  preflight findings/gate status in preview; CI can run a local/offline command
  producing deterministic JSON report/exit status.
- CLI supports `--json` schema snapshots regenerated with
  `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`; schema/report versions
  bumped on DTO changes; plan hash/approval binding updated where normative.
  MCP has read-only analysis tools; no shell/exec/SSH/repl tools, no arbitrary
  rule code download/execution tool.
- Output distinguishes findings vs gate decision vs report truncation; exit
  codes follow existing policy denied vs config/analysis error distinction.

### NixOS module and configuration

- Strict, off-by-default `[analysis]` (working name) config and matching
  `nod.node.analysis` module options configure enabled packs/rules, severity/
  mode (`off|observe|warn|deny`), fact-extractor/rule-pack adapter descriptors
  (paths/packages), waiver policy/expiry, limits, report storage and preflight
  integration flags. References existing policy/topology/config roots rather
  than duplicating them; no vendor-specific options.
- Unknown fields, invalid/duplicate rule ids, unknown fact kinds, escaping
  paths, contradictory modes/limits and secret-like config keys fail config/
  module evaluation typed. Module option rendering stays generic; external
  packs plug through descriptor paths/packages like provider adapters.
- Rollout compatibility: default off; observe mode needs no protocol/schema
  change beyond report DTO version; deny mode explicit config/policy and peer/
  CI compatibility; old reports/state rejected typed, no silent migration.

### Observability and errors

- Stable typed `analysis.*` errors (for example `analysis.unavailable`,
  `analysis.fact_extraction_failed`, `analysis.unsupported_rule`,
  `analysis.invalid_report`, `analysis.limit`, `analysis.policy_denied`,
  `analysis.waiver_invalid`, `analysis.version_mismatch`,
  `analysis.denied`) mapped into existing `NodError`/protocol contracts with
  bounded, secret-free details.
- Events for analysis started/completed/truncated/findings-by-severity/
  gate-deny/waiver/override; metrics counts/duration/fact and finding counts,
  denials, truncations with bounded labels (rule pack/id and severity only; no
  host/option paths as high-cardinality metric labels). Progress/cancellation
  for long analyses follows existing contracts; partial reports never claim
  clean.

## Delivery phases and proof strategy

Each slice must pass the repository quality gate (`cargo test`, clippy
`-D warnings`, `cargo fmt --check`) and add its own proof; no slice claims
implementation before its checks pass and documentation is updated.

### Slice 1 — Fact/rule/diagnostic model, deterministic evaluator and core packs

- Implement pure domain descriptors/types for facts/entities/rules/findings/
  reports/policy decisions, canonical encoding/digests/order, bounds and
  waiver matching with in-memory fact fixtures; implement a small core rule
  set over fixture facts (port conflict, duplicate DNS name, firewall/port
  contradiction, dependency cycle, TLS name mismatch, missing secret
  reference) using the declarative contract.
- Proof: unit tests for descriptor/fact validation, unknown/secret-like keys,
  deterministic ordering/digest invariance under input reorder, rule
  fingerprints/messages, severity/policy modes, waiver scope/expiry, truncation;
  property tests for canonical report digest/fingerprint stability; fuzz
  harness for fact/rule/report decoding bounds.
- Acceptance: identical fact/rule/policy sets yield identical report bytes/
  digest across runs; every finding cites rule + option path + affected
  entities; secret values never appear; no Nix/source parsing in domain.

### Slice 2 — NixOS/topology/integration fact extractors and preflight CLI/check

- Implement fact-extractor adapters over existing evaluation/topology/
  integration APIs, local report output and `nod check`/preflight command
  integration (observe mode only), offline JSON/report verify and explain.
- Proof: fixture/integration tests for single-batch evaluated host metadata,
  topology graph, DAG dependsOn, integration declarations and secret
  descriptors producing expected facts/option paths; determinism across
  reordered hosts/pages; missing/source-location-absent cases; evaluator error/
  partial extraction typed; CLI policy classification/envelope/schema snapshot
  tests; no-secret leakage tests.
- Acceptance: static analysis runs offline over evaluated fixtures, reports
  explainable findings with option paths and entities, respects scope/limits,
  and leaves existing `nod check`/evaluation outputs unchanged when off.

### Slice 3 — `nod plan`/GitOps preflight policy modes and CI integration

- Wire analysis into `nod plan`/GitOps preflight/report outputs with
  `off|observe|warn|deny`, waiver/approval flow and audit; add deterministic
  report digest evidence and plan/approval binding where relevant; provide CI
  command with exit codes and JSON schema.
- Proof: application/policy tests for mode matrix, deny before build/rollout,
  approval-gated waiver + audit, expired waiver denial, plan hash changes where
  policy bound (versioned), mixed findings/truncation; integration test with
  mock fleet facts and GitOps preview; failure injection for extractor error/
  timeout; schema snapshot updates.
- Acceptance: deny mode fails closed typed before build/rollout; observe/warn
  never silently alter outcomes; overrides audited/bounded; plan previews
  remain side-effect-free; truncated reports cannot pass as clean under deny.

### Slice 4 — Open rule-pack adapters, VM/CI proof and limits documentation

- Define/register non-core rule-pack adapter contract with conformance
  fixtures and policy-gated pack trust; add additional cross-host DNS/TLS/
  firewall/service/secret checks, real plan/GitOps VM or integration proof,
  performance bounds measurement and verification-matrix/roadmap docs.
- Proof: adapter conformance tests prove custom packs produce identical typed
  findings under bounds; VM test with evaluated multi-host flake fixture and
  preflight denial/allow; failure-injection matrix (malicious/oversized facts,
  duplicate rule ids, adapter timeout/error, secret-like metadata, conflicting
  waiver); benchmark fact/rule scaling and record limits.
- Acceptance: all coverage/unsupported limits documented honestly; no second
  Nix parser/vendor rules in domain; default off; schema/CLI/MCP/NixOS/docs
  updated; quality gate green.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Fact source vs second parser | Use only evaluated facts/topology/integration descriptors through adapters over the existing evaluator port; never parse `.nix` text/regex in domain; source locations only when extractor supplies them. |
| Rule-pack model | Built-in deterministic declarative rules over bounded facts in domain; custom packs through validated `RulePackPort` adapters/conformance fixtures, no scripting/shell/downloaded code; policy-gated registration. |
| Core rule coverage | Start with high-signal explainable checks: port conflicts, DNS/TLS/service name mismatches, firewall/topology contradictions, dependency cycles/contradictions, missing/invalid secret references; mark coverage limits honestly. |
| Enforcement default | Off/observe in early slices; `warn`/`deny` explicit config/policy; deny fails closed typed before build/rollout; waivers explicit scoped/expiring and approval+audit where required. |
| Finding identity/fingerprints and waivers | Stable rule id/version + entity/option-path + canonical parameter digest; waivers bind fingerprint/scope/expiry and are invalidated when rule version/facts change materially. |
| Determinism/bounds | Canonical sorted facts/findings/report digest, no ambient time/random/network, explicit count/time/size limits with visible truncation; no clean result on partial analysis. |
| Plan hash/approval binding | Bind analysis policy/config inputs and report digest evidence where policy affects approvals via versioned schema; observe-only findings/time/live state do not enter deterministic plan hashes. |
| Secret references | Only validated names/ids + policy facts; reject/redact secret-like keys; diagnostics may say a reference is missing/invalid but never expose secret values. |
| Custom rule trust/portability | Packs are versioned descriptors/adapters with documented fact schemas; non-core host/vendor logic stays in adapters; no vendor enums/rules in domain/application. |
| Runtime vs static honesty | Reports state static scope/limits; no reachability/security proof claim; dynamic/health/network questions defer to pre-rollout verification and health verdicts. |
