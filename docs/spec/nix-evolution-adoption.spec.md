# nod — Nix Evolution Adoption Specification (Proposed)

> **Status:** Proposed — planning only; no implementation claimed.
> **Date:** 2026-12-29
> **Related:** [Nix augmentation architecture and planning](../architecture/nix-augmentation.md),
> [roadmap](../architecture/roadmap.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-080](../adr/080-generic-build-graph-protocol-and-adapter-spi.md),
> [ADR-082](../adr/082-verification-modes-and-rebuild-verification.md),
> [ADR-084](../adr/084-store-path-distribution.md),
> [ADR-014](../adr/014-flake-and-lockfile-management.md),
> [capability model](capability-model-and-open-taxonomies.spec.md),
> [build adapter contract](build-system-adapter-contract.spec.md),
> [distributed build core](distributed-build-core.spec.md),
> [RebuildVerify](build-rebuild-verification.spec.md),
> [store-path distribution](store-path-distribution.spec.md),
> [flake and lockfile management](flake-and-lockfile-management.spec.md),
> [cache engine/HTTP](cache-engine-and-http.spec.md),
> [store over Iroh/remote environments](store-over-iroh-and-remote-environments.spec.md),
> [verification matrix](../verification-matrix.md).

## Context and motivation

Nix implementations and features are evolving faster than nod's current
support matrix:

- **Lazy trees** change flake/source-tree evaluation and how much source is
  materialized eagerly; nod's source snapshot/evaluation and store-path
  assumptions need feature-aware handling.
- **Content-addressed (CA) derivations** change output identity (content
  digests/CA fields, unknown output paths before build), realization/store
  metadata and cache/build evidence. `store-path-v1` already performs strict
  CA syntax/derivation/NAR-hash/content-proof validation and canonical
  content/NAR digests, while the build adapter and planner currently reject
  unsupported CA/dynamic/impure shapes typed in the tested Lix environment.
- **Dynamic derivations** produce derivations as outputs, so the build graph
  may expand during/build after upstream steps—impacting deterministic plans,
  graph digests, leases, campaign state and verification.
- **External build systems** (Nix-facing or build-system-agnostic builders)
  expand the build adapter surface; the existing `BuildSystemAdapter` SPI is
  designed for this but needs faithful feature/platform/verification
  descriptors and tests.

The current documented position is honest but narrow: Lix 2.95.4 is tested;
CppNix is not live-tested (JSON shapes handled); Lix rejects CA/dynamic/
impure derivations typed; CppNix CA/dynamic/impure fixtures remain an open
testing constraint; build adapter descriptors already expose open features/
platforms/metadata such as `nix.ca_derivations`, `nix.ifd_detection`,
`nix.pure_evaluation` and `nix.graph_surface`.

The proposed direction is **early, faithful and fail-closed adoption of Nix
evolution**: runtime flavour/feature detection through adapter capability
descriptors, version/feature-gated enablement, typed unsupported errors,
CppNix/Lix compatibility matrix and fixtures, explicit model changes for
store-path/build graph, migration/rollback, and **no claims of support until
live-tested**.

## Relationship to existing capabilities and specifications

Reused, not duplicated:

- **Build-system adapter contract** (ADR-080/082,
  [build-system-adapter-contract.spec.md](build-system-adapter-contract.spec.md)):
  open descriptor with `platforms`/`features`, verification modes, isolation/
  network policies, strict typed errors and vendor-isolation boundary already
  exist. This direction adds runtime Nix feature probing/gating, fixture/
  matrix discipline and model extensions inside the adapter/planner/verifier
  boundaries—not a new adapter SPI or version-string switch in domain.
- **Distributed build core/RebuildVerify** (ADR-081/082/084): graph/plan/
  lease/fencing/campaign/evidence semantics are authoritative. CA/dynamic
  derivations require explicit versioned model extensions where current
  canonical graph/plan assumptions do not fit; until then they fail typed
  before lease/build. External build systems use the existing adapter SPI.
- **Store-path distribution** (ADR-084) already validates strict CA metadata
  (`text:sha256:`, `fixed:sha256:`, `fixed:r:sha256:` with derivation/NAR/
  content proof) and canonical content/NAR digests; Nix evolution work reuses
  that validation rather than adding a second store/transfer model.
- **Capability model** (ADR-063) provides open requirement/feature labels and
  descriptor validation. Nix flavour/feature descriptors extend the open
  taxonomy; effective capabilities/plans respect runtime preconditions/
  feature requirements; no closed vendor enum in domain.
- **Cache engine/tiers** (ADR-072–074) has CA handling/conflict principles;
  CA output distribution/caching uses shared store-path manifest/trust
  semantics and explicit policy, not duplicate cache logic.
- **Flake/lockfile management** (ADR-014) provides input/revision metadata;
  lazy-tree adoption extends source snapshot/evaluation handling and flake
  inputs without forking lockfile parsing.
- **Verification matrix** and roadmap record tested/untested claims; this
  direction makes the compatibility matrix/fixtures first-class evidence.

Existing limits respected: no claims beyond live-tested environments; no
Nix remote-store wire protocol in core; no SaaS/vendor logic; strict schemas/
versions with typed unsupported; and no upstream fork/incompatible store
semantics.

## Goals and non-goals

### Goals

1. Detect the local Nix flavour/version and **actual feature capabilities** at
   runtime through an adapter probe descriptor (not version-string guessing),
   returning an open validated capability profile with provenance/limits.
2. Gate plan/build/distribution/cache behavior on **feature requirements**,
   with off/detect-only default, explicit experimental enablement config/policy
   and fail-closed typed `nix.feature_unsupported`/`nix.flavor_unsupported`
   errors before leases, builds, imports or activations.
3. Maintain a **CppNix/Lix compatibility matrix and fixture suite** (CLI/store
   JSON shapes, derivations, path info, realisations, CA/dynamic/lazy/external
   forms) with statuses `live-tested`, `fixture-only`, `unsupported`; only
   entries with live-test evidence are claimed supported.
4. Define faithful **store-path/build-graph model impacts** for CA
   derivations, dynamic derivations, lazy trees and external build systems,
   implemented as versioned adapter/model extensions where needed—not ad hoc
   special cases or silent reinterpretation.
5. Keep **migration/rollback** explicit: versioned schemas/plan hashes/state,
   typed rejection of incompatible state/peers, documented rollout/downgrade
   constraints, no silent feature auto-enable.
6. Prove each feature in live Lix/CppNix VM/fixture tests before documentation
   or capability metadata claims support; record limits honestly.

### Non-goals and limits

- Not implementing Nix/Lix/CppNix, a store/daemon, evaluator or derivation
  format; nod adapts to Nix through adapters/probes/fixtures.
- Not claiming CppNix/CA/dynamic/impure/lazy-tree/external-build support until
  live-tested in the matrix; fixture parsing alone is not live support.
- No automatic experimental-feature enablement in Nix or nod; no version-
  string-only gating, no silent fallback/downgrade to a weaker model when a
  feature is unsupported.
- No dynamic graph redesign in this planning document; dynamic derivations
  require an accepted ADR/model extension (bounded graph expansion with
  deterministic plan/lease/fencing semantics) before implementation; until
  then typed unsupported.
- No new build-system enum or mandatory external builder in core; external
  build systems are adapters through the existing SPI, with optional
  non-core implementations.
- No compatibility shims/aliases for old schemas/state; breaking model
  changes follow one-current-schema discipline with migration notes.

## Design

All guardrails G1–G14 in
[nix-augmentation.md](../architecture/nix-augmentation.md#non-negotiable-design-guardrails)
apply.

### Domain model and ports

Pure domain types (working names; Nix specifics stay outside domain except
open feature labels/descriptors):

- **`NixFlavorDescriptor`** — open validated descriptor id/version for a Nix
  implementation (built-in descriptors for tested Lix/CppNix as data in
  infrastructure; registry can add others), declaring supported command
  surfaces/JSON shapes, version constraints and known limitations. Domain
  treats flavor as an open id descriptor.
- **`NixFeatureDescriptor` / `FeatureRequirement`** — open validated feature
  ids/labels (for example `lazy_trees`, `ca_derivations`,
  `dynamic_derivations`, `external_build_systems`, `impure_derivations`,
  `ifd`, `flakes`, plus adapter-specific labels), versioned behavior semantics,
  required/optional probes and compatibility constraints. Requirements are
  attached to capabilities, adapter descriptors, plan steps and config gates;
  unknown features fail typed unless explicitly opaque adapter metadata.
- **`NixCapabilityProfile`** — result of runtime probing: flavor descriptor/id,
  version string parsed to normalized version, detected experimental features/
  settings, store/system features, store-path/realisation support, probe
  method/descriptor id/version, detection timestamp, confidence, cache/inval-
  idation key (binary path/version/mtime hash etc.), and explicit
  `verified_fixture`/`live_tested` markers. Secret-free, bounded, cached and
  invalidated when the Nix binary/config changes.
- **`FeatureGate`** — per-feature enablement state
  (`disabled|detect_only|enabled|enabled_experimental`), optional policy/
  approval requirement, version/flavor constraints; effective behavior is
  intersection of gate ∩ detected profile ∩ policy ∩ capability preconditions.
  Default `disabled`/`detect_only` for experimental features; no implicit
  enable.
- **`CompatibilityMatrixEntry`** — flavor/version-range/feature/status
  (`live_tested|fixture_only|unsupported`)/test evidence reference/limits,
  kept in documentation/verification matrix and validated against fixtures/
  probe descriptors; no marketing/support claims without evidence.
- **Model extensions (versioned, adapter-accepted)**:
  - *CA outputs*: `ContentAddressedOutputBinding` (content/CA descriptor,
    output name, optional expected content hash; store path may be unknown
    until realization) attached to plan steps/evidence; output identity uses
    canonical content/NAR digest and CA metadata via existing store-path
    validation; plan hash/schema version explicitly records CA semantics.
  - *Dynamic derivations*: bounded graph-extension descriptors (`DynamicStep`
    placeholder/output-derivation binding, expansion request/result,
    graph/policy revision) requiring a future ADR; until modeled/detected as
    supported, planner rejects typed `nix.feature_unsupported` before lease.
  - *Lazy trees*: source snapshot descriptor extension (`lazy_tree` marker,
    tree/index digest, evaluation source pin) and adapter-level handling in
    flake/eval/source import; store/distribution of lazy tree content uses
    existing source/closure transfer and optional lazy index direction.
  - *External build systems*: no new domain types; existing `BuildSystemAdapter`
    descriptors/action schemas/platforms/features/verification modes carry
    builders; Nix adapter may describe/use external builder capabilities via
    open feature labels; adapter implementations outside core.
- **`ProbeResult`/`ProbeError`** — typed outcomes of probe adapter calls
  (`supported|unsupported|probe_failed|ambiguous`) with bounded details.

Ports: `NixFeatureProbePort` (run descriptor-declared probes: version JSON,
config/experimental features, harmless read-only store/eval capability
checks; bounded argv/timeouts/no builds/no activation), `NixFlavorRegistryPort`
(open flavor descriptors), `BuildSystemAdapterRegistryPort` (existing, feature
requirements extended), `FeatureGatePort`/config+policy adapter,
`CompatibilityFixturePort` (test-support fixtures/matrix validation),
`SourceSnapshotPort`/evaluator adapter (lazy-tree-aware snapshots),
`StorePathNixPort`/build planner/executor/verifier adapters (CA/dynamic model
handling). Adapters: Lix/CppNix probe implementations over bounded Nix CLI
queries/fixture verification, fixture parsers, test harness for pinned
flavors, etc. Probe execution is read-only/infrastructure and never in domain.

### Open descriptors and protocol contracts

- **Open flavor/feature descriptors** are validated data with schema versions,
  bounded metadata (secret-like keys rejected), version constraints and probe
  requirements. Feature labels are open; behavior semantics are versioned by
  descriptor/ADR. No closed `NixFlavor`/`NixFeature` enum in domain; closed
  enums only remain for protocol/state/error semantics.
- **Probe contract**: descriptor declares probe id/version/method (bounded
  argv template over Nix binary, no shell), input expectations, timeout/
  output bounds and how results map to feature labels/limits. Probe must not
  build/evaluate arbitrary untrusted flakes or write store paths; test/VM
  fixtures may exercise real features. Probe output is validated structurally,
  cached with invalidation key, and exposed with provenance.
- **Requirements and negotiation**: capability descriptors, `BuildSystemAdapter`
  descriptors/step requirements and plan validation declare required/optional
  feature labels; missing/unverified features fail typed before lease/build/
  import. Node protocol handshake capability/feature negotiation already
  exists; any new protocol feature for dynamic graph extension/CA results is
  versioned/feature-negotiated and fails typed on mixed peers.
- **Compatibility fixtures**: fixture files under tests (or adapter test
  fixtures) cover version JSON, `nix show-config`/experimental features,
  derivation JSON, path-info/realisation JSON, CA/dynamic/lazy/external
  shapes, error shapes; a matrix validator checks fixture coverage and
  documentation entries against test/live evidence. Live VM fixtures pin
  specific Lix/CppNix versions in the flake/VM test configuration where
  available; fixture-only entries are clearly marked and cannot satisfy
  `live_tested` requirements.
- **External build systems**: adhere to existing `BuildSystemAdapter` contract
  (action schemas, verification modes, isolation/network/platform/features);
  no hardcoded builder id in domain; if a Nix adapter delegates to an
  external builder, the adapter descriptor/requirements/evidence expose it
  and verification policy still applies (including `RebuildVerify` metadata
  where supported).

### State, consistency and idempotency

- **Capability profile cache**: stored in bounded local state (secret-free)
  keyed by probe descriptor/version, Nix binary identity/version/config digest
  and timestamp/TTL; atomic writes/locks; re-probe on invalidation or explicit
  command. Profile is a precondition input for effective capabilities/planning,
  not a persistent source of authority/grants.
- **Plan/build/campaign state**: any CA/dynamic/lazy/external model change is
  versioned in plan/graph/evidence/lease/campaign state schemas with explicit
  version fields; old/new peers/state reject typed on mismatch; no silent
  reinterpretation. Feature-gated behavior should keep existing non-feature
  paths/plan hashes stable where possible; if a plan hash changes, approvals
  must be regenerated and migration notes written. Dynamic graph extensions
  (future) must carry revision/epoch/fencing/lease identity bound to the
  extension and preserve idempotency/resume/quarantine semantics.
- **Determinism**: plans remain deterministic; feature detection results are
  runtime preconditions/eligibility inputs, not embedded timestamps/live state
  in plan hashes. CA expected content identities/output names are canonical;
  unknown output paths are represented explicitly (deferred binding), never
  fabricated. Probe/fixture failures leave no partial state and are
  cacheable/idempotent.
- **Migration/rollback**: config gate changes are explicit; disabling a
  feature blocks new plans/builds requiring it and keeps existing artifacts
  readable where model supports; rollback to older binary/config requires
  compatible state/schema/flavor—document downgrade constraints for each
  breaking model change, no automatic conversion. Store paths/artifacts remain
  Nix-compatible where Nix itself supports them; nod state version forward
  compatibility is not assumed.

### Trust, security, policy, approvals and audit

- **Probe safety**: probes run from adapter descriptors with bounded argv (no
  shell), fixed/bounded time/memory/output, read-only Nix queries and no
  store writes/builds/activation; failures typed and bounded. Nix binary path/
  version/fixture identity recorded; policy can restrict allowed flavor/
  feature set per node. Probe results are not secret; no env/secret leakage in
  profile/reports.
- **Policy/feature gates**: policy/config can deny experimental features or
  require approval for enabling them (extending existing policy capability/
  config semantics); effective capability/plan requirements intersect
  configured/feature gate ∩ detected profile ∩ policy. Unknown or
  unacknowledged features fail closed; no automatic enabling of Nix
  experimental-features in config/module.
- **Supply-chain honesty**: external build systems and runtime images are
  untrusted adapters/payloads subject to existing verification (trusted-
  builder/content-addressed/`RebuildVerify`), provenance where applicable and
  sandbox/isolation/network policy descriptors; no downgrade from policy
  verification mode. CA/dynamic outputs still require strict content/NAR/CA
  validation and trust/revocation; provenance statements record feature/
  adapter/flavor context.
- **Audit/observability**: changes in feature gates/config, probe failures/
  detection changes (if configured) and unsupported-feature denials emit
  bounded events/metrics; mutating config changes audited per existing rules;
  no high-cardinality paths/secrets. Compatibility matrix/verification evidence
  is documentation/test evidence, not auth.
- **Threat model**: spoofed/misleading probe output or version string;
  experimental feature with unstable/untrusted semantics; malicious flake/
  derivation exploiting CA/dynamic/lazy behavior; fixture drift vs real Nix;
  external build system bypassing verification/isolation; plan/state
  misinterpretation across versions; secret leakage through probe error
  output. Mitigations: multi-probe/fixture-validated feature detection,
  feature gates/policy, strict typed refusals, existing sandbox/verification/
  trust/revocation, versioned schemas/plan hashes, bounded/redacted probe
  errors, live tests before claims.

### CLI, catalog, MCP and schemas

- Read-only visibility: `nod info`/`nod capabilities` (and MCP resources
  `nod://capabilities`, `nod://guide` updated when implemented) expose detected
  Nix flavor/version/capability profile, feature gates and unsupported
  limits; optionally a read-only catalog operation for remote/daemon profile
  inspection if needed. No new mutating surface unless feature-gate config/
  probe refresh is needed (local/CLI-only or config, policy/audit classified).
- CLI/JSON outputs follow existing envelope/exit-code contract and bounds;
  `--json` schemas committed; MCP remains catalog-driven with no shell/exec
  additions. New error codes mapped in machine interface/error taxonomy.
- Protocol/schema changes for CA/dynamic/lazy/external model are versioned
  and committed under main/protocol schema snapshots; catalog operation count/
  annotations updates only when new operations are added (avoid unnecessary
  interface churn by preferring read-only profile exposure).

### NixOS module and configuration

- Strict off-by-default/auto config section (working name `[nix]`) and
  matching `nod.node.nix` module options: feature gates per open feature id
  (disabled/detect_only/enabled/enabled_experimental), allowed flavor
  descriptors/paths, probe settings/limits, fixture/test overrides only under
  explicit test config. Default: detect/observe stable features, disable
  experimental features; never enable Nix experimental-features implicitly.
  Unknown fields/relative durable paths/invalid feature ids/limits fail
  evaluation typed; module-eval fixtures cover options.
- Module may pass probe/capability requirements into node config and
  assert nothing beyond existing identity/Iroh/store preconditions; no vendor
  options; adapters/descriptors configured like provider/build adapters.

### Observability and errors

- Stable typed error codes (`nix.*` working names): `nix.probe_failed`,
  `nix.flavor_unsupported`, `nix.feature_unsupported`,
  `nix.feature_disabled`, `nix.version_unsupported`,
  `nix.fixture_unverified`, `nix.limit`; integrated with `NodError`/protocol
  error bodies/bounded secret-free details; existing build/store errors reused
  where applicable (no silent downgrade/reclassification).
- Events for profile detected/changed, feature gate denied/unsupported,
  probe failed, compatibility fixture validation failed (tests); metrics
  counters for probe outcomes/unsupported denials with bounded labels
  (flavor id/feature id/version, no secrets/high-cardinality paths). Profile
  included in daemon snapshot/`nod info` summaries where bounded; no secrets.

## Delivery phases and proof strategy

Each slice passes the repository quality gate and adds proof; claims only
after live tests and verification-matrix entries exist.

### Slice 1 — Flavor/feature descriptors, probe, capability profile and fixture matrix

- Domain open flavor/feature descriptors/requirements/profile/gate types;
  probe adapter over bounded read-only Nix CLI/config queries; cached profile;
  read-only exposure in `nod info`/`capabilities`; fixture suite collected
  from existing tested Lix 2.95.4 JSON shapes and representative CppNix/newer
  shapes (clearly fixture-only); matrix validator/documentation skeleton.
- Proof: unit tests for descriptor validation/unknown features/version
  constraints/gate intersection/profile invalidation; property tests for
  requirement satisfaction/profile merging; fixture parsing tests (never
  panic; unsupported/ambiguous typed); probe adapter tests with fake CLI
  binaries/fixtures and bounded output/timeout; fuzz harness for probe/
  fixture JSON parsing; existing capability/config/schema snapshots updated
  as needed.
- Acceptance: profile accurately reports detected flavor/version/features and
  marks fixture-only/untested limits; no version-string-only claim; probes
  perform no builds/writes and are bounded; read-only surfaces secret-free;
  unknown/unsupported fails typed.

### Slice 2 — Feature-gated planning/build enforcement and typed unsupported errors

- Wire feature requirements through capability preconditions, build adapter
  descriptor/planning and store-path/build validation; config/policy feature
  gates (off/detect-only default); typed unsupported errors before leases/
  builds/imports; tests that existing Lix 2.95.4 workflows/plan behavior stay
  unchanged when features not requested.
- Proof: unit/integration tests for feature requirement mismatch, gate
  disabled/detect-only/experimental, policy denial, unknown feature, probe
  failure, mixed feature profile; adapter/planner tests asserting no lease/
  build/import on rejection; fixture-backed planner rejection tests for CA/
  dynamic/impure shapes in Lix; existing VM build/store-path/GitOps tests
  remain green; schema/plan-version tests if any DTO changes.
- Acceptance: unsupported features fail closed typed before any side effect;
  existing supported paths unchanged; config/module strict validation tests;
  no automatic Nix feature enablement.

### Slice 3 — Content-addressed derivations and lazy trees end-to-end (live-tested)

- Implement CA derivation model extensions in Nix adapter planner/executor/
  verifier, store-path manifests/import/export/publication (reusing existing
  strict CA validation), build evidence/verification and cache interaction as
  needed; live tests on a Nix flavour/version that actually supports CA
  (pinned fixture environment; Lix/CppNix as evidence permits). Implement
  lazy-tree-aware source snapshot/evaluation/flake handling and tests.
- Proof: fixture/unit/property tests for CA bindings/unknown output paths/
  content digests/evidence/quarantine; live VM tests building/verifying
  CA-derivation outputs with `RebuildVerify`/store-path pull/activation where
  the tested Nix supports it; failure injection for CA metadata mismatch/
  corrupt content; lazy-tree source snapshot tests with fixture/source trees
  and real flake evaluation in VM where supported; CppNix live test if
  environment available, otherwise documented fixture-only/unsupported in
  matrix (no claim); regression suite for non-CA builds.
- Acceptance: CA/lazy-tree matrix entries marked `live_tested` only for
  actually tested versions with recorded evidence; unsupported versions fail
  typed; plan/state schema/version changes documented with migration/rollback
  notes and approvals regenerated where hashes change; no silent downgrade.

### Slice 4 — Dynamic derivations design gate and external build systems proof

- Dynamic derivations: write/accept the model ADR/spec for bounded dynamic
  graph extension (deterministic revision, lease/fencing, campaign state/
  resume, verification) before any implementation; until then ensure typed
  `nix.feature_unsupported` gate is enforced and tested. External build
  systems: prove a real/external build-system adapter (or test adapter
  extension plus conformance) through existing `BuildSystemAdapter` SPI with
  feature/platform/verification descriptors and store-closure content refs;
  matrix/live tests recorded.
- Proof: dynamic gate rejection tests/fixtures if implementation deferred;
  if ADR accepted, dedicated property/failure-injection/VM proof per that
  spec. External build-system adapter conformance tests, verification-mode
  tests (including `RebuildVerify` metadata if supported), vendor-isolation
  test remains green; VM/end-to-end proof where feasible; compatibility
  matrix generated/validated against evidence; schema snapshots committed.
- Acceptance: dynamic derivations never falsely claimed/partially enabled
  without ADR/proof; external build system integrates through adapter SPI
  without core vendor/CppNix coupling; matrix/verification docs accurately
  reflect live vs fixture-only vs unsupported; migration/rollback notes
  complete.

## Risks and open product decisions

| Decision/risk | Recommended default |
|---|---|
| Which Nix flavours/versions to test and claim | Treat Lix 2.95.4 as current tested baseline; add pinned CppNix (and newer Lix/Nix) live VM jobs where resources allow; mark every other combination fixture-only/unsupported; no version claim without live evidence. |
| Version-string detection vs capability probing | Probe actual features/config/store behavior and validate against version constraints/fixtures; never rely on version string alone; cache profile with binary/config invalidation. |
| Experimental feature enablement default | Detect-only/disabled by default; explicit per-node config/policy opt-in for experimental features; never auto-enable Nix experimental-features; plans requiring disabled features fail typed before effects. |
| CA/dynamic model complexity and staging | Implement CA first (staging, strict store-path CA validation already present) with versioned plan/state changes; dynamic derivations only after an accepted bounded graph-extension ADR; reject typed until then. |
| Lazy trees scope | Start with source snapshot/evaluation/flake correctness and tests; coordinate lazy source/closure streaming with the store-over-Iroh direction rather than inventing a separate lazy transport. |
| External build systems boundary | Use existing `BuildSystemAdapter` SPI/descriptors; external build-system implementations are non-core adapters; no new core builder enum or mandatory tool; keep vendor-isolation proof. |
| Fixture vs live test honesty and CI cost | Maintain fixture tests fast/in-gate for shape parsing; run live flavor/feature VM suites as distinct checks when available, record evidence in verification matrix; never promote fixture-only to supported. |
| Plan hash/state compatibility and rollback | Version plan/adapter/state schemas explicitly; keep feature-gated paths additive where possible; where hashes change require re-plan/re-approval and document downgrade/rollback constraints; no compatibility shim. |
| Upstream feature instability/deprecation | Version feature descriptors/probe schema; document per-feature behavior/limits; deprecate/disable via gate with typed error and migration notes if upstream changes. |
| Resource contention for Nix build tests | Keep heavy/large feature VM tests opt-in/legacy-package or dedicated; don't claim from skipped tests; follow repo verification-matrix practice. |
