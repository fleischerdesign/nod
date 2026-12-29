# nod — Nix SBOM and Impact Analysis Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-012](../adr/012-remote-closure-diff-preview.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [ADR-020](../adr/020-fleet-graph-and-inventory-export.md),
> [ADR-024](../adr/024-single-batch-flake-evaluation.md),
> [ADR-025](../adr/025-dag-dependency-rollouts.md),
> [ADR-026](../adr/026-universal-target-activation-contract.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-078](../adr/078-rollout-state-authority-resume-and-federation.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-088](../adr/088-integrations-and-provider-protocol-v2.md),
> [remote closure diff preview](remote-closure-diff-preview.spec.md),
> [fleet graph and inventory export](fleet-graph-and-inventory-export.spec.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [GitOps model/plan](gitops-v2-model-and-plan.spec.md),
> [GitOps rollout authority](gitops-rollout-state-and-authority.spec.md),
> [DAG dependency rollouts](dag-dependency-rollouts.spec.md),
> [rollout gates/canary](rollout-gates-canary.spec.md),
> [store and generations](store-and-generations-management.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [integrations/provider v2](integrations-and-provider-protocol.spec.md),
> [build adapter contract](build-system-adapter-contract.spec.md),
> [supply-chain provenance](supply-chain-provenance.spec.md),
> [signed audit chain](signed-audit-chain.spec.md).

## Context and motivation

`nod` already holds much of the data needed to reason about software in a
fleet: closure graphs/digests, flake inputs/lockfiles, remote closure diffs
(`nvd`/`nix store diff-closures` fallback in
[remote-closure-diff-preview.spec.md](remote-closure-diff-preview.spec.md)),
host/generation/closure inventory and topology exports
([fleet-graph-and-inventory-export.spec.md](fleet-graph-and-inventory-export.spec.md)),
GitOps deterministic plans/rollout waves/canaries/gates, DAG rollouts and
integration desired resources. It does **not** answer operators' and
enterprises' questions:

- *Which hosts, generations and services contain component/vulnerable
  package X?*
- *What is the dependency/closure shape of a generation or build output as an
  SBOM?*
- *What does a closure diff semantically affect—packages, services, restarts,
  ports, topology, integrations?*
- *If we roll this revision out, what is the dependency-aware blast radius
  and what-if impact per wave?*
- *Can we consume vulnerability data offline or from our own scanner/database
  without hardcoding one vendor?*

There is no SBOM export, vulnerability matching, semantic impact analysis,
what-if simulation or blast-radius preview. `nod diff` reports package/unit
changes via external tools; it does not map them to services/topology or
policy/audit evidence.

The proposed direction is **Nix-aware SBOM, vulnerability and impact
analysis**: offline derivation/closure graph extraction, open SBOM and
vulnerability source adapter ports (no hardcoded scanner/DB), inventory-wide
queries, semantic diff/blast-radius/what-if previews integrated with existing
closure diff, rollout graph and audit. It is read-only/advisory by default and
records evidence and accuracy limits honestly.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Remote closure diff preview** (ADR-012) remains the active/current closure
  diff mechanism and tool fallback (`nvd`/`nix store diff-closures`). Semantic
  impact analysis consumes its output/graph data through an adapter and adds
  service/topology/restart interpretation; it does not replace `nod diff` or
  invoke another build.
- **Store-path closure graphs/digests and manifests** (ADR-084) provide
  deterministic closure entries/references/derivers/NAR metadata. SBOM
  extraction reuses these plus local Nix DB/derivation metadata via an
  adapter; no new closure graph format or transfer protocol.
- **Fleet graph/inventory/topology** (ADR-020) provide host/generation/
  service/topology data and open format renderers; analysis queries reuse the
  topology/inventory models rather than defining a second inventory.
- **Flake/lockfile management** (ADR-014) provides inputs/revision metadata
  for provenance/source context.
- **GitOps plan/waves/canary/gates** (ADR-076–079, ADR-025/054) own rollout
  planning, authorization, authority, gates and state. Blast-radius/what-if
  preview is advisory and read-only; it does not alter plan hashes/authority
  or auto-reorder waves.
- **Build adapter contract** remains the build graph abstraction; SBOM
  component/dependency analysis is a separate domain (software composition)
  using open extractors, not a new build-system adapter replacing the build
  graph.
- **Integrations/provider v2** desired resources and observation metadata are
  mapped to components/services where available via adapter; analysis does not
  duplicate provider protocol or reconcile state.
- **Provenance** ([supply-chain-provenance.spec.md](supply-chain-provenance.spec.md))
  provides optional attestation/evidence references enriching SBOM/impact
  confidence; analysis works without it.
- **Recovery/checkpoints** can use impact/SBOM evidence for preflight
  advisories; not duplicated.
- **Policy/approvals/audit/observability** govern access to inventory/topology
  and any mutating snapshot import/refresh; read-only queries classify as
  read-only capabilities and emit events/metrics/audit only as existing
  read-operation rules require.

Existing limits preserved: no public discovery/DHT, no hidden inbound
listener, no vendor/cloud/scanner enums, no SaaS/compliance-certification
claims, and CppNix/Lix limitations are recorded honestly.

## Goals and non-goals

### Goals

1. Extract an **offline software inventory/dependency graph** from Nix
   closures/derivations and target state without building or network access.
2. Produce canonical, versioned **SBOM documents** via open format adapters
   (for example SPDX/CycloneDX-style formats as data/adapters, no hardcoded
   format enum) and bind them to store paths, closures, generations and
   provenance refs.
3. Ingest **vulnerability/advisory data** through open source adapters
   (offline bundles, local files, external services optionally) with no
   hardcoded scanner/database and explicit freshness/provenance; perform
   generic version/range matching with patch/backport evidence and confidence.
4. Answer **inventory queries**—which hosts/generations/services/integrations
   contain a component, version, advisory or dependency path—over scoped
   fleet/inventory data with bounded output.
5. Provide **semantic impact analysis** of closure/configuration/revision
   diffs: changed/added/removed components, affected services/units, restart
   and port/topology deltas, integration resource changes, with evidence and
   confidence markers.
6. Provide **dependency-aware blast-radius/what-if previews** for proposed
   revisions using existing plan/diff/evaluation outputs and rollout
   waves/canaries/gates, without applying changes or rewriting authority.
7. Integrate with `nod diff`, rollout preview, provenance evidence, topology
   and signed audit/observability; keep results reproducible, cached/offline
   capable and policy-controlled.

### Non-goals and limits

- Not a vulnerability scanner engine, vulnerability database vendor, license
  compliance product, legal assessment or compliance certification; it
  orchestrates data/matching and preserves source evidence.
- Not a runtime network/port scanner, runtime process/package observer or EDR;
  impact is derived from declarative closure/configuration/state artifacts
  where adapters provide them, with explicit confidence and missing-data
  markers.
- Not a build/evaluation replacement: offline extraction uses available Nix
  DB/derivation/closure data; it does not guarantee all build-time/generated/
  FOD dependencies are known, does not build derivations to discover them and
  does not parse arbitrary source trees.
- Not a hardcoded scanner/DB integration: no vendor SDK, cloud API or bundled
  vulnerability database in core; external scanner/database adapters are
  optional and open-descriptor configured.
- Not a policy gate in the first slices; outputs are advisory/evidence until a
  separate accepted policy decision requires them (no hidden enforcement).
- No false precision: FODs, patches/backports, unpatched-vs-vendored forks,
  dynamic/CA derivations, IFD and external/integration resources have
  explicit uncertainty; outputs carry provenance/confidence and unknown
  fields.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names; no Nix/vendor types in domain):

- **`Component`** — open component identity scheme(s) (for example package
  name/version/source id/purl/cpe or adapter-defined identifiers; validated
  open ids/strings), hashes, optional license metadata, scope/role
  (`runtime|build|source|test|unknown`), attributes/metadata bounded and
  secret-free.
- **`ComponentGraph`** — deterministically ordered nodes (components/targets/
  services) and typed edges (`depends_on`, `build_input`, `runtime_ref`,
  `provided_by`, `mapped_to_path`, etc.) with evidence references and
  provenance/confidence; canonical content digest for caching/query.
- **`SoftwareInventory` / `SbomDocument`** — versioned canonical model with
  subject binding (host id/generation/closure digest/store path/service/
  integration), components/graph, dependency scopes, build/source metadata,
  optional provenance/attestation refs, source/tool/format provenance and
  generation timestamp; exports through open format adapters. Internal model
  is canonical/deterministic; generated-at/source metadata is either explicit
  metadata or excluded from content digest per versioned rules.
- **`Advisory` / `VulnerabilityRecord`** — open source id/record id,
  affected component matching descriptors (ecosystem/namespace/name/version/
  range scheme/range, fixed/affected/unaffected/patch hints), severity/reference
  metadata, published/modified timestamps, source provenance and optional
  signature; matching is generic over open matcher/range descriptors.
- **`VulnerabilityMatch`** — advisory + component/subject + evidence (matched
  range, component path), confidence/status (`affected|possibly_affected|
  fixed|not_affected|unknown`), patch/backport evidence references and
  limitations; never presented as a bare boolean without provenance.
- **`ImpactDelta`** — semantic diff result: component findings
  added/removed/upgraded, affected subjects (host/generation/service/
  integration), required restarts/reboot hints, port/network/topology deltas,
  config/permission changes, evidence refs, confidence and unknown markers.
  Restart/port hints are adapter-derived declarative predictions, not runtime
  guarantees.
- **`QuerySpec`/`QueryResult`** — bounded read-only queries over subjects/
  components/advisories/graph paths with scope selectors, pagination/limits,
  point-in-time snapshot id/consistency markers.
- **`BlastRadiusPreview`/`WhatIfRequest`** — hypothetical revision/desired
  change (source pin/closure digest/prebuilt closure refs/integration desired
  diff) mapped to affected targets/waves/gates/services/advisories with
  evidence and assumptions; explicitly `simulated=true`, non-authoritative.
  Uses existing plan/diff/precomputed data; does not build/apply.
- Open descriptors for SBOM formats, graph extractors, vulnerability sources,
  version/range matchers, semantic impact adapters (NixOS/systemd/
  integrations/topology), inventory query adapters, external scanner adapters
  (argv templates without shell, version/provenance recorded) and source
  credentials references (never values).

Ports: `ClosureGraphExtractorPort` (local Nix/store/derivation metadata →
ComponentGraph; adapters per Nix flavour/features), `SbomFormatPort`
(encode/decode open formats), `SbomSourcePort` (content/addressed snapshot
storage or remote fetch), `VulnerabilitySourcePort` (offline bundle/local
file/optional external service; returns advisories + source metadata),
`VersionMatcherPort` (open range/ecosystem semantics), `InventoryQueryPort`
(fleet/integration/topology adapters), `ImpactAnalyzerPort`/semantic
adapters (closure diff + systemd unit/config + integration desired/observed
metadata + topology), `SimulationPort` (read-only plan/eval/diff preview),
`AnalysisCachePort` (content-addressed shared snapshot cache), governance/
audit ports (existing). Adapters: Nix extractor using existing Nix CLI/store
DB read-only queries (no build; parse failure/unsupported derivation fails
typed or marks unknown), NixOS/systemd/integration impact adapter using
existing inspection/closure/config operations, SPDX/CycloneDX-style
encoder/decoder adapters in infrastructure (open registry can register more),
vulnerability source adapters (non-core external), external scanner adapter
(non-core; argv-only, output bounded/validated, provenance recorded).

### Open descriptors and protocol contracts

- **Formats/sources/matchers are open validated ids/descriptors** with
  structural validation, version and metadata limits; unknown format/source/
  matcher fails typed. Built-in SPDX/CycloneDX-style (or equivalent)
  adapters are ordinary infrastructure adapters/descriptors, not domain
  enums. No scanner/database vendor names in core.
- **Descriptor contracts** declare capabilities/limits: SBOM format version
  and supported sections; vulnerability source format/range schemes/freshness
  metadata; extractor supported Nix features/flavour (ties to the Nix
  evolution adoption direction) and which metadata it can read; impact
  adapter requirements/data availability; external scanner argv template
  with input/output path descriptors, timeout/output-size bounds, no shell
  interpolation, version/provenance capture.
- **Protocol**: analysis is primarily local/read-only; sharing snapshots/
  queries across nodes can reuse existing generic artifact/store-path transfer
  or local daemon control. If remote query/analysis service messages are
  added, use `nod-node/1` optional feature (working name `analysis-v1`) with
  canonical JSON, tenant/trust binding, bounds, policy, signed requests where
  mutating; no new listener/transport/DHT. Remote snapshots/advisories are
  untrusted data verified/validated before use; optional signed snapshots
  bind source identity/trust.
- **Canonical SBOM/query versions**: SBOM document schema and internal
  graph/query schema are versioned; format adapters translate to/from
  external formats with explicit unsupported-field/roundtrip limitations;
  queries return schema version and snapshot/provenance ids.
- **No hardcoded vulnerability DB**: offline bundles/manifests are
  content-addressed and imported via descriptor/path; external source
  adapters are configured with endpoints/credentials references and policy
  (network optional, off by default); source freshness/signature/publisher
  metadata preserved in outputs.

### State, consistency and idempotency

- **Content-addressed analysis cache**: extracted component graphs, SBOMs,
  advisory snapshots and query-index data live in bounded content-addressed
  shared (non-secret) storage or adapter storage, keyed by closure digest/
  extractor version/schema and advisory source digest/version. Writes are
  atomic temp+rename with locks; indexes rebuildable; TTL/explicit prune
  bounded; no secrets (credentials never stored in snapshots/cache).
- **Deterministic artifacts**: canonical SBOM/graph outputs are deterministic
  for a given closure/adapter/version; timestamps/source timestamps are
  metadata with explicit fields. Query results are snapshot-consistent: a
  query binds an inventory snapshot id/set (closure digests, generation ids,
  advisory snapshot digest) and reports it with results; live inventory
  changes between queries do not silently mix snapshots.
- **Idempotency**: snapshot import/refresh and SBOM export are idempotent by
  content digest; conflicting content under same id rejects typed; analysis
  computations are pure/cacheable; concurrent queries read shared immutable
  snapshots; cache prune/GC never deletes pinned/retained evidence without
  explicit policy. No cross-node multi-writer state; coordinator/daemon
  owns shared-state writes via existing locks.
- **Simulation/what-if**: uses read-only evaluation/plan/diff/build-free
  previews with pinned source snapshot and prebuilt closure references where
  available; does not trigger builds, imports, activations or authority
  writes. Assumptions (missing closures/advisories/stale snapshots) are
  listed in the result; no persisted plan/approval state from simulation.
- **Compatibility**: SBOM/advisory/query schema versions and adapter
  feature/format versions are explicit; incompatible snapshots/formats fail
  typed or are marked unsupported fields; no silent interpretation of old
  schema. Prune/rebuild documented.

### Trust, security, policy, approvals and audit

- **Access control**: inventory/topology/SBOM data can be sensitive (asset
  names, versions, service topology, vulnerability exposure). All query/
  export/impact operations are catalog/policy-classified read-only
  capabilities with existing policy conjunction and target/scope rules;
  MCP exposes read-only tools without shell/exec; policy can restrict to
  actors/roles/scopes. Mutating import/refresh/prune operations require
  policy/approval and audit.
- **Source trust**: vulnerability feeds, SBOM definitions, scanner outputs
  and remote snapshots are validated structurally and treated as untrusted
  data; optional signatures/provenance/publisher metadata verified according
  to policy; no secret values or credentials in outputs; external adapter
  credentials resolved from existing secret mechanisms (never config
  reports/logs). External scanner command descriptors are argv-only (no
  shell), bounded output, pinned executable/version recorded; unsupported/
  failing scanner fails typed. Network sources optional/off by default with
  outbound-only adapters; no inbound listener.
- **Prompt/agent safety**: analysis outputs are evidence/data for human or
  agent explain flows; they never contain executable instructions; bounded
  text/fields; integration with agent operations treats them as untrusted
  data (see [agent-operations.spec.md](agent-operations.spec.md)).
- **Accuracy/evidence model**: every component/edge/advisory match/impact
  carries source/provenance, adapter/version, snapshot/timestamp, confidence
  where applicable and explicit unknown/unsupported markers. No hidden
  inference: heuristic patch/backport detection is labelled, FOD/source
  derivations without introspectable inputs are marked unknown rather than
  assumed safe. Reports expose limitations and matched evidence.
- **Policy/approvals/audit**: read-only queries/plan previews follow existing
  policy and audit rules; imports/refreshes/prune and any future enforcement
  gate are mutating/approval-gated and signed-audited with operation,
  actor, scope, source digests and outcome without secret or full topology
  payloads. Optional provenance refs in SBOMs verified through existing
  provenance trust when policy requires; analysis does not replace provenance.

### CLI, catalog, MCP and schemas

- Proposed catalog operations (working names; finalized in ADR):
  `sbom_export` (read-only, supports open `--format <id>`), `sbom_show`/
  `sbom_verify`, `vuln_query`, `impact_analyze`, `impact_blast_radius`/
  `what_if_preview`, `analysis_sources` (read-only source/status),
  `analysis_import`/`refresh` (mutating/CLI-only or approval-gated), and
  possibly an extension flag on existing fleet diff/preview operations to
  include semantic impact. All added to `application/catalog.rs`; read-only
  tools exposed via MCP with correct annotations; no shell/exec/SSH/repl;
  schema snapshots committed.
- CLI leaves follow exhaustive policy classification (`cli_policy.rs`),
  standard envelope/exit codes and `--json`/`--json-stream` where streaming
  applies; offline commands work without network/daemon when data is local;
  `--offline`/source descriptors supported; never prints credentials/secrets.
- Integrates with `nod diff` (ADR-012) by returning semantic impact sections
  alongside existing package diff, and with rollout preview/plan commands by
  returning advisory blast-radius annotations without altering plan/authority
  schema unless an ADR explicitly changes it. If new fields are added to
  plan/preview DTOs, schema version/plan hash binding is handled explicitly
  (not silently); initial design keeps previews in separate read-only outputs.

### NixOS module and configuration

- Strict off-by-default node config section (working name `[analysis]`/`[sbom]`)
  and matching `nod.node.analysis` module options: enabled capability
  presets, SBOM format/source descriptors, vulnerability source descriptors
  (offline bundle paths, optional endpoint/credential refs), extractor/impact
  adapter descriptors, cache path/TTL/limits, offline mode, external scanner
  descriptor paths/packages. Unknown fields/relative durable paths/invalid
  descriptors/limits fail evaluation typed; no vendor/scanner hardcoded
  options. Module only renders node config; no new systemd unit/listener.
- Config/module fixtures cover option validation; source credentials use
  existing secret mechanisms and are never rendered into config reports.

### Observability and errors

- Stable typed errors (`sbom.*`/`analysis.*`/`vuln.*` working codes, finalized
  in ADR): `sbom.unsupported_format`, `sbom.extraction_failed`,
  `analysis.source_unavailable`, `analysis.malformed_data`,
  `analysis.query_limit`, `analysis.adapter_unsupported`,
  `analysis.stale_snapshot`, `analysis.limit`; bounded secret-free details.
- Events for snapshot import/refresh, SBOM export, query/impact/preview
  completion or failure, adapter fallback/unsupported; metrics counts/
  durations/cache hits/advisory match counts with bounded labels (adapter/
  format ids, never component names/advisory ids as high-cardinality labels
  except aggregate where needed); audit for mutating import/refresh/prune and
  policy denials. No secrets/topology dump in logs/metrics; reports contain
  requested bounded result data only.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; no claims
before tests/documentation/matrix updates.

### Slice 1 — Domain model, Nix closure extractor and SBOM adapters

- Pure domain Component/ComponentGraph/SbomDocument/query/serialization with
  canonical deterministic output; open format/extractor descriptors;
  Nix closure/derivation extractor adapter offline (uses existing Nix store/
  derivation metadata, no build) and two format adapters (for example
  SPDX-style and CycloneDX-style fixtures) with an open registry.
- Proof: unit tests for component/graph/model validation, canonical digest/
  SBOM determinism, format encode/decode roundtrip and unsupported-field
  handling; property tests for graph/dependency traversal and canonical
  ordering; fuzz harness for SBOM/format parsing bounds; integration fixture
  over a fixed Nix store/derivation JSON (Lix 2.95.4 shapes; CppNix shapes
  as unverified fixture where not live-tested) verifying extraction without
  building; secret-redaction tests.
- Acceptance: same closure/adapter/version yields identical canonical SBOM/
  digest; no build/network invoked; malformed/unsupported metadata fails
  typed or marks unknown; formats registered as open adapters; no vendor/
  Nix types in domain.

### Slice 2 — Vulnerability source contract, matching and inventory queries

- Vulnerability/advisory model, open source adapters (offline bundle/local
  file with test fixtures; optional external adapter interface), generic
  version/range matcher descriptors, matching results with confidence/
  evidence; snapshot cache and query index; inventory query across hosts/
  generations/services/integrations using existing fleet/topology/
  integration data; read-only CLI/catalog/MCP operations and schema snapshots.
- Proof: unit/property tests for range matchers (versions, epochs, pre-
  releases, open schemes, malformed inputs), advisory matching and
  snapshot-consistency; fixture tests for patched/backported components, FODs,
  source derivations and unknown inputs asserting honest
  affected/unknown/not_affected statuses; integration tests for inventory
  queries with fake hosts/integrations and query limits/pagination; CLI/MCP
  envelope/annotation/schema tests; VM test with NixOS fixture hosts/services
  and a closure containing fixture store paths where available; failure
  injection for corrupt/missing snapshot/source timeout/offline mode.
- Acceptance: queries return evidence/confidence and honest unknowns; "which
  hosts/services contain X" works from inventory snapshots with bounded
  output; no hardcoded scanner/DB; offline bundles work without network;
  source freshness/provenance recorded; no secret leakage.

### Slice 3 — Semantic impact, closure diff integration and blast-radius/what-if preview

- Manifest-based semantic impact adapter: consume existing closure diff/
  evaluation/plan data + adapter inspection for services/units/ports/
  topology/integrations; produce ImpactDelta with evidence/confidence;
  integrate into `nod diff` output/extension and query surface; deterministic
  blast-radius preview mapped to existing GitOps rollout waves/canaries/gates
  and rollout graph; read-only what-if over pinned source/prebuilt closures
  or plan/diff without builds/apply; read-only CLI/catalog/MCP operations and
  schemas.
- Proof: integration tests with fixture closure/config changes covering
  package upgrades/removals, systemd unit/service changes, port/topology
  deltas, integration resource changes and unknown/missing metadata; tests
  that impact analysis invokes no build/activation/authority mutation and is
  deterministic; property tests for wave/target/service blast-radius
  calculation and bounded results; failure-injection for unavailable diff/
  topology data, stale snapshots, adapter errors; VM test exercising
  `nod diff`/impact/preview on real NixOS generations (Lix-tested) with
  assertions on confidence/unknown markers; regression tests for existing
  diff behavior.
- Acceptance: impact sections reported with evidence/confidence and no
  fabricated restart/port claims; blast-radius/what-if marks simulated and
  leaves plan hashes/approvals/authority untouched; existing `nod diff`
  contract preserved; schema snapshots regenerated and committed.

### Slice 4 — Scale, hardening, optional external adapters and docs

- Bounded-memory/large-closure query performance and streaming/pagination
  hardening; optional non-core external vulnerability-source/scanner
  adapters with offline conformance fixtures (no real cloud requirement);
  signed snapshot/provenance verification integration; cache retention/prune/
  GC tests; documentation/limits/verification matrix and performance baseline
  (ignored benchmark if warranted); policy access controls for sensitive
  inventory.
- Proof: large synthetic component graph/closure tests with configured
  limits (bounded memory/time); property/fuzz hardening for parsers/matchers;
  adapter conformance and failure-injection tests; security tests ensuring
  no secret/credential leakage and policy denials; VM/integration regression
  suite; performance baseline recorded if meaningful.
- Acceptance: limits enforced/fail closed; external adapters optional and
  generic; all outputs carry provenance/confidence/unknowns; docs state what
  is live-tested and accuracy limits; no claims beyond evidence.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Canonical SBOM format strategy | Internal canonical model with SPDX- and CycloneDX-style adapters as ordinary open format adapters plus registry for more; support export first, import/roundtrip only with explicit format capability/limitations. |
| Vulnerability data sourcing/network | Offline-first with content-addressed bundles/manifests and open source adapters; optional external source adapters off by default, policy/credential-controlled; never bundle a vendor DB in core. |
| Accuracy/confidence for patches, backports, FODs, unknown derivations | Explicit evidence + confidence/status fields; heuristic patch/backport detection labelled; FOD/source/introspectable limits marked unknown; never assume "not affected" without evidence. |
| What-if/simulation fidelity and build avoidance | Read-only over existing evaluation/plan/diff/prebuilt closure refs; never build/apply; list assumptions/stale data; optional users can pre-build separately. |
| Blast-radius preview vs rollout authority | Advisory, deterministic read-only annotation/preview using existing plan/waves/gates; no automatic plan rewrite, authority change or hidden gate; operators re-plan explicitly if they want changes. |
| Semantic restart/port/topology impact source | Derive from declarative closure/config/integration/topology adapters with confidence; no runtime scan claim unless a separate adapter explicitly performs it under policy; report unknown when data unavailable. |
| Sensitive inventory/topology access | Policy-gated read-only capabilities with scope restrictions, bounded outputs, no secrets/high-cardinality metrics; MCP read-only only; mutating import/refresh audited/approval-gated. |
| External scanner adapter execution | Optional non-core adapters with argv-only descriptors (no shell), bounded output, executable/version/provenance recorded; unsupported/error fails typed; offline fixtures tested first. |
| Nix flavour compatibility | Reuse version/feature detection from Nix evolution adoption; test Lix 2.95.4 live, handle CppNix JSON shapes but mark untested until fixtures/live tests exist; extractor reports unsupported features honestly. |
| Integration of impact output into existing plan/diff contracts | Start with read-only side outputs/CLI flags and separate query operations to avoid plan-hash/schema churn; only extend existing DTOs/plan hashes via explicit versioned ADR change when justified. |
| Relation to provenance/SBOM policy gates | Keep analysis advisory initially; provenance/attestation refs enrich evidence; a later explicit policy decision may gate on provenance/SBOM findings, not silently from this spec. |
