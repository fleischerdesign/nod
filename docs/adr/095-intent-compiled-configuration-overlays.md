# ADR-095: Intent-Driven Configuration Layer with Evaluation Proof

- **Status:** Accepted — revision 2 with CFG-1 conditions (see
  [specification §11.4](../spec/nix-configuration-layer.spec.md#114-cfg-1-outcome-summary-and-gochangereject-recommendation)).
  Accepted 2026-12-31 by maintainer direction after CFG-1 outcome "GO with
  conditions". CFG-2 (read-only `config_check`/`config_explain`) is implemented
  off by default. **CFG-3 greenfield intent compiler is implemented off by
  default (2027-01-01)** as specified in
  [specification §18](../spec/nix-configuration-layer.spec.md): intent schema
  v1, loader v1, `device-container` template, `config_propose`,
  `config_check --full`, and the D5/A16 typed `SystemClosure` deviation; see
  the spec §18 status note and verification matrix for detail and residuals.
  **CFG-4a existing-repository intent compiler slice is implemented off by
  default (2027-01-01)** as specified in
  [specification §19](../spec/nix-configuration-layer.spec.md) B1–B23; layout
  v1 and loader v1 are unchanged, and the B12 frozen-module format records a
  deliberate deviation from §8 of this ADR (freeze keeps the anchor and
  hand-owned `nod/loader.nix` call interface instead of removing
  loader/anchor; recorded in spec §19). No ADR-100 is created for this
  slice.
  **CFG-4b intent schema v2 + loader v2 slice is specified in spec §20 and
  implemented off by default (2027-01-01)** (trigger: maintainer direction
  2027-01-01, autonomous roadmap execution, own operations: existing nixfiles
  fleet): exclude-module (`repo_path`/`modules_path`), snapshot override with
  freeze acknowledgment and `remove`, stored `all`/`tag`/`role` selectors and
  `package` value kind, in one loader bump with `init --upgrade` proven by
  drvPath equivalence. Two refinements are recorded (C24): (a) selector
  resolution is stored in `scope.systems` when the proposal is built and the
  loader validates the selector shape only, stricter than the original §4
  wording; (b) the base view switches exclusions off through the reserved
  `specialArgs` flag `nodIntentsBaseView` (plus `nod.intents.enable` false)
  instead of an option toggle, and selector resolution input comes from host
  inventory (flake `config.nod` labels plus `.nod.toml` cascade per AGENTS
  invariants 3/4), not purely base evaluation. v1 intents/loader v1 stay
  byte-identical and readable; repositories migrate to v2 via `nod config
  init --upgrade`. No ADR-100 is created for this slice either.
  **CFG-4c hand boundary and rollout slice is implemented off by default
  (2027-01-01) as specified in spec §21** (trigger: maintainer direction
  2027-01-01, autonomous roadmap execution, own operations: existing nixfiles
  fleet — recorded as maintainer direction, not as a verified need; nixfiles
  use of adopt/release/detach or an apply gate is unverified). The lead
  accepts under D5/D6: (a) the optional `GitOpsPlan.config_gate` field and
  `.nod.toml [config_layer] apply_gate` key; (b) the D5 deviation
  (derivation-diff attribution before building, with no second build
  pipeline); (c) the §7.6 deviation (plan-hash-bound apply gate with
  rollout/sync refusals). It adds adopt claim, the verified patch path,
  release/detach handover, source-coupling-aware equivalence gates,
  `config_gate` and the apply gate; v1/v2 intent bytes, ids, loader and
  `ProposalDigest` stay unchanged. No ADR-100 is created for this slice
  either.
  **CFG-4d repo-own option preference and in-scope brings slice is
  implemented off by default on `develop` (2027-01-02) as specified in spec
  §22 and the approved §22.4 definition-index/batched-values amendment**
  (trigger: maintainer direction 2027-01-01, autonomous roadmap execution, own
  operations: existing nixfiles fleet — recorded as maintainer direction, not
  as a verified need; CFG-1 R9 evidence (spec §11.3) shows the repo-feature
  bypass pattern in nixfiles; nixfiles use of brings/preference output is
  unverified). "Prefer" is implemented as reporting only (non-blocking, no
  stored preference state); no new catalog operation, schema version, loader
  change or stored state is added. No ADR-100 is created for this slice
  either.
  **CFG-5a Policy v2, commit approvals and config-commit audit slice is
  implemented off by default (2027-01-02) as specified in spec §23** (trigger:
  maintainer direction 2027-01-01, autonomous roadmap execution; own
  operations: existing nixfiles fleet — recorded as maintainer direction, not
  as a verified need; nixfiles use of Policy v2/approvals is unverified; ADR-051
  refuses self-approval, so a single-maintainer fleet can only use
  `require_approval` with a second local identity, weakening the own-operations
  claim more than CFG-4 did). It amends ADR-051 with policy v2 option-path and
  surface rules, binds `config_commit` approvals to the bare 64-hex
  `ProposalDigest`, refuses agent approvers for `config_*` capabilities and
  records one signed audit entry per version-2 config commit. CFG-5b–CFG-5e
  (apply-side policy v2/structured audit, forms/descriptor metadata,
  `secret` kind, service integration) stay deferred. No ADR-100 is created
  for this slice either.
  **CFG-5b-1 apply-side Policy v2, plan-hash approval, global agent-approver
  ban and apply audit slice is implemented off by default (2027-01-02) as
  specified in spec §23.2 F1–F6** (trigger:
  maintainer direction 2027-01-01 (autonomous roadmap execution; own
  operations: existing nixfiles fleet) — recorded as maintainer direction,
  not as a verified need; nixfiles use of Policy v2/approvals/apply gate
  unverified; maintainer continued autonomous execution on 2027-01-02;
  ADR-051 self-approval caveat applies). `deploy_apply` derives a Policy v2
  subject from the `config_gate` record the plan hash already binds, keeps one
  deploy approval bound to `GitOpsPlan.plan_hash`, refuses agent approvers for
  all capabilities and records one signed v5 audit entry under v2. CFG-5b-2
  (structured audit v6/ADR-061 amendment, ADR-091 gate-digest wire field),
  CFG-5c (forms/descriptor metadata), CFG-5d (`secret` kind) and CFG-5e
  (service integration) stay deferred; no ADR-100.
- **Date:** 2026-12-31 (revision 2; original 2026-12-30)
- **Deciders:** maintainers
- **Supersedes (writing model):** [ADR-094](094-intent-based-configuration-layer.md)
  (Verified In-Place Editing of Nix Configurations); its check/evidence
  direction remains input.
- **Would refine:** ADR-006 (target selection), ADR-014 (flake and lockfile
  management), ADR-016 (developer/inspection tools), ADR-021 (scaffolding),
  ADR-051 (policy v2 amendment), ADR-063 (schema-versioned repository-canonical
  artifacts exception), ADR-071 (typed evaluation queries / closure reuse).
- **Related:** ADR-018 (pluggable secrets), ADR-047 (machine interface),
  ADR-048 (daemon runtime), ADR-050 (fleet ownership), ADR-069 (self-hosted
  boundary), ADR-076 (deterministic plan and hash), ADR-090 (availability-aware
  verification and late convergence), ADR-091 (customer-held deployment
  authorization), ADR-092 (remote device enrollment),
  [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md)
  (CFG-0 revision 2), [implementation roadmap](../architecture/implementation-roadmap.md),
  [product plan](../architecture/product-plan.md),
  [user journeys](../architecture/user-journeys.md),
  [Nix augmentation planning](../architecture/nix-augmentation.md).

## Context

nod should let people change a Nix configuration without writing Nix, while
people who do write Nix keep every ability and the same repository. Revision 1
proposed typed intents compiled into generated Nix overlay modules and a side
wrapper flake. The CFG-0 deep review kept the direction (typed intent →
overlay → evaluation proof) but found four structural problems that would be
hard to reverse once real repositories carried the artifacts:

1. **Two owners for one fact.** Committing an intent and its generated Nix
   module duplicates the same decision, creating drift, hand-edit overwrite
   and generator churn.
2. **Two deployable truths.** A wrapper flake leaves the base
   `nixosConfigurations` deployable without intents; a plain `nixos-rebuild`
   would silently drop them.
3. **False operations.** The Nix module system can add and merge definitions
   but cannot remove a definition another module contributed. `unset` of a
   base value has no native meaning.
4. **Hidden definitions.** After a `mkForce` (priority 50), evaluated metadata
   no longer shows the overruled base definition. A single evaluation cannot
   tell whether nod overruled hand-written Nix or the reverse.

The nine-repository study remains the evidence against in-place editing: at
most 40 % of 1,644 past commits (28 %–58 % per repository) fit mechanical edit
shapes, and layouts, frameworks, generated files and hidden systems defeat
placement heuristics. Checking changes by evaluation is general and
structure-independent; writing must be structural and typed.

The expanded scope is the full end state, not an MVP: NixOS fleets, Home
Manager, nix-darwin, flakes/inputs, overlays, devshells, containers/devices,
greenfield images, teams/SaaS, agents, and all future nod capabilities
(AUG-1–AUG-19, product ideas P1–P6). The complete use-case catalogue,
edge-case register, work packages and spike plan live in the
[CFG-0 specification](../spec/nix-configuration-layer.spec.md).

### Verified environment facts (2026-12-31)

Read-only probes on `nixfiles` at `ed993e4c` with Lix 2.95.4 on `mob-nb-01`
(repositories clean before and after):

| ID | Fact | Status |
|---|---|---|
| F1 | `nixosConfigurations.<h>` exposes `extendModules` | **verified** |
| F2 | Option query cost on one host: cold 6.8 s / 257 MB; warm 0.8–1.4 s / 290–530 MB | **verified** on that host/laptop |
| F3 | After a priority-50 `mkForce`, `definitionsWithLocations`/`files` no longer show the overruled base definition | **verified** |
| F4 | Intent at priority 100 against a different base value at 100 on a `bool` fails evaluation (conflict) | **verified** |
| F5 | `_file = "nod/intents/abc.json"` attributes the definition to the intent file | **verified** |
| F6 | `mkIf false { undeclared.option = …; }` fails evaluation | **verified**; error cause inferred |
| F7 | Per-instance origins inside `attrsOf submodule` via `valueMeta` | **verified** on nixpkgs `27.05.20261217` only |
| F8 | Home Manager standalone exposes `extendModules` | **verified** at rev `2bceff14` |
| F9 | nixfiles discovers modules recursively by `nixos.nix`/`home.nix` markers | **verified**; a generated file with a marker name inside a scanned directory would be imported on all hosts |
| F10 | nixfiles removed `flake.rev`/`lastModifiedDate` because every commit changed closures | **verified**; other repositories likely couple (unverified) |
| F11 | nod discovery/evaluation hard-wired to `nixosConfigurations`; `eval_expr` builds expression strings | **verified** |
| F12 | `GitPort` has no write/commit operations | **verified** |
| F13 | Policy v1 scopes by capability and hosts only; no option-path dimension | **verified** |
| F14 | ADR-063 §4 rejects legacy layouts instead of migrating; conflicts with repository-canonical artifacts | **verified** |
| F15 | Revision 1 said "no macOS" while the expanded scope includes nix-darwin | **verified**; resolved by moving the macOS decision to the spike (R7) |

## Decision

### 1. One truth, two input channels; the user's Git repository is canonical

Hand-written Nix and typed intents are two **declarations** in the same
repository; they enter the same Nix module evaluation. The **evaluated
configuration** produced from that Git commit by the same evaluation that is
built and rolled out is the single truth for what a system is. nod stores no
parallel desired state, no ownership map and no committed generated-Nix copy;
service databases hold drafts and caches only.

nod owns exactly its intent files; hand-written Nix owns everything else.
Ownership, effective values, origins and conflicts are derived from evaluation,
never stored. "Intent vs effective value" is request vs result, not two
truths: defaults, `mkIf`, merging and derived values may make them differ, and
`explain`/proof show why.

There is one deployment root: a single anchor in the base repository (or one
overlay repository). A side wrapper flake that leaves the base outputs
deployable without intents is rejected because it creates two deployable
truths. The repository still builds with plain Nix without nod.

### 2. Intents are data read by a vendored loader (D1)

The managed form of an intent is a schema-versioned JSON document under
`nod/intents/<id>.json` (one file per intent), read by a small vendored Nix
loader with `builtins.fromJSON`. `fromJSON` cannot evaluate code, so typed data
is structural. Generated Nix is **only** rendered for preview/review and for
export/freeze; it is never the committed managed form.

The loader is pure Nix using only `builtins` and the module-provided `lib`, has
no flake input on nod, is versioned with the repository layout, validates the
schema fail-closed and exposes marker option `nod.intents.applied = [ids]` per
system. It applies definitions at fixed priorities and never computes
priorities from observed base values.

Honest costs: Nix users review Nix more naturally than JSON; the loader is a
small interpreter whose bugs affect every repository using it. It therefore
stays minimal, versioned and conformance-tested, and preview/export always
renders readable Nix. ADR-094 rejected "JSON with a loader" as a second format
beside in-place edits; under this decision the intent format exists either way,
so generated Nix is the duplicate.

### 3. One explicit anchor or overlay repository, never a side wrapper (D2)

The base repository carries one explicit anchor per output/surface builder
(module-list entry or repository-own extension point such as `extendModules`)
that wires the loader into that output family; multiple builders (for example
NixOS and standalone Home Manager) each get their own anchor site, but every
deployable output of a claimed surface includes its loader. For read-only,
remote, generated or otherwise uneditable bases, an **overlay repository**
pins the base as a locked flake input, re-exports the systems and is the only
deploy root; nod refuses to deploy claimed systems from the base root.

Adapter contract (open surface ids per ADR-063):
`discover_systems() → SystemRef{surface, name, closure_attr, mounts}`,
`extension_method ∈ {extend_modules, anchor_module_list, overlay_repo}`,
typed `query(system, Query) → Observation`, capabilities
(`per_instance_origin`, `structured_types`, `disabled_modules`),
`render(intent_set)` for preview/export, `eval_environment()`.

Surfaces: NixOS (`extendModules` verified, F1); Home Manager standalone
(`extendModules` verified, F8) and nested HM as a mount inside the host
surface; nix-darwin is a committed surface whose `extendModules`/anchor/overlay
mechanism is verified by R7 (only explain/check if evaluable until proven);
non-flake/legacy configurations are a committed surface through an adapter or
project expression (R7); flake inputs use a separate narrow surface (literal
edit plus lock, or sub-flake; R7 decides) because no anchor can add inputs;
flake outputs (packages/apps/checks/formatter/templates) and devshells, images,
tests and containers use option surfaces where they exist, otherwise blocks
with their own option interface and hand Nix/patches; generated/framework
flakes fall back to overlay-repo mode; hidden systems via project expression;
custom frameworks via adapter only. No framework or option names in core.

**Completeness guarantee.** "Complete" means capability parity, not form
parity: nothing Nix can express is taken away (hand-written base, blocks,
verified patches; everything evaluable is checkable and explainable), every
configuration decision has a typed intent, symbolic/block or patch path, and
no capability area is silently omitted. A surface that is not yet proven is
labelled unproven/read-only; dropping a committed surface requires an explicit
maintainer decision and breaks the completeness claim. Arbitrary Nix
functions/derivations/computations remain code; the typed intent layer does
not promise that every Nix expression becomes a form. The per-area matrix
(module system, Nix language, NixOS, Home Manager, nix-darwin, flakes/inputs/
outputs, overlays/packages/cache settings, devshells, tests/images/containers/
VMs, non-flake configs, evaluation features, secrets/integrations, Nix CLI
workflows) is normative in the
[specification §5.2](../spec/nix-configuration-layer.spec.md#52-completeness-contract-everything-nix-offers).

### 4. Operations follow Nix semantics; fixed priority ladder (D3)

The module system adds definitions; it cannot remove another module's
definitions. Therefore the operation set is:

- `set` — ordinary definition, priority 100.
- `add` — list/attrset merge definition, priority 100; list order explicit
  and deterministic (default append, optional `order`), never left to module
  order.
- `override` — explicit, recorded `mkForce` definition, priority 50; preview
  shows shadowed base definitions; "back to default" only via representable
  `default` kind, labelled override.
- `exclude-module` — `disabledModules` entry (coarse; proof lists fallout).
- `retract` — delete nod's own intent file; only affects nod-owned definitions.

There is **no `unset` of a base value**. Turning a feature off prefers a
repository option, otherwise explicit `override`, otherwise typed refusal.
Priorities are fixed 100/50 with floor 50; nod never escalates or depends on
the observed base. A base locked with `mkForce` causes refusal ("locked by
hand at <file>"). Equal-priority conflict fails Nix evaluation loudly and is
reported `conflicting{files}`; nothing is auto-resolved. Removing a list
element or attrset key contributed by the base requires a snapshot `override`
with an explicit stored `freeze` acknowledgment; later base additions are
flagged shadowed. Loader dispatch is static per system name (never a cross-host
`mkIf` naming undeclared options, F6). Role/tag selectors are resolved against
the base evaluation when the proposal is built; resolved explicit system names
are recorded in the proposal/evidence, and intents that write selector-defining
paths are refused as circular.

### 5. Derived ownership and paired evaluation (D4)

Every proof runs two evaluations per affected system: **base** (loader
disabled) and **candidate** (loader enabled). The anchor/adapter exposes the
base view. States derived in the domain from both observations:
`effective-sole`, `effective-merged`, `already-set`, `overrules-hand{files}`,
`shadowed{files, prio}`, `conflicting{files}`, `invalid{type}`,
`unprovable{reason}`. A hand edit under a nod override is silent in Nix but
detected as `shadowed` by the pair; `nod check` must run in CI because a pure
Nix flake check cannot see the loser (F3).

### 6. Proof levels and evidence (D5, D6)

| Level | Name | Checks |
|---|---|---|
| 0 | Schema/syntax | Intent schema, loader parse, repository syntax |
| 1 | Structural (I1) | `nod.intents.applied` marker matches on every system (out-of-scope `[]`, in-scope exact ids); proves wiring and catches accidental scanned imports (F9) |
| 2 | Value in scope | Paired evaluation: requested value effective on exactly resolved scope systems; definition-level proof for non-serializable values; derived states |
| 3 | Isolation | I2 target path unchanged out-of-scope (cheap); I3 derivation/closure `drvPath` base vs candidate out-of-scope (expensive; reuses `resolve_closures` and `closure_diff`) |
| 4 | Full systems | Complete systems evaluate; assertions, warnings and unintended differences listed |

Typed result per level: `proven | failed | unprovable(reason) |
not_evaluated(reason)`. Default gates: levels 0–2 + I2 + in-scope level 4
before commit/merge; I3 + level 4 on all systems before apply, bound to the
plan hash. A policy may require stricter gates.

Determinism: every cache key and evidence records `EvalEnvironment` (Nix
flavour/version, system, pure mode, IFD, allowed-uris digest, relevant settings
digest, loader version). `--impure` yields `unprovable(impure)` or evidence
marked non-deterministic; IFD off by default; unfree read from repository
configuration; hidden/non-evaluable systems yield `not_evaluated(reason)` and
`unprovable` isolation, never assumed. Cache key is `(source narHash, lock,
EvalEnvironment, system, query)`; commits change source hash, so cross-proposal
reuse is an optimization to measure. Full-system/closure proof reuses existing
plan machinery; the plan records the proposal digest.

**Source and cross-system coupling (F10):** intent commits change the flake's
`self` store path; repositories embedding `self`/`./.` change `drvPath`s
everywhere (`source_coupling`). In-scope changes can also legitimately alter
out-of-scope systems through fleet-wide references such as a monitoring host
deriving scrape configs from all systems (`cross_system_reference`); R2
observed this on `nixfiles`. Proof reports the class and attributes via
closure diff (`source_coupling`, `cross_system_reference` with dependency path,
or `unintended_effect`); never claims isolation or failure without
attribution. Spike R3 measures the share.

**IFD:** evaluation requiring import-from-derivation (observed on `nixfiles`
hosts via `bun2nix`/`openchamber`) is gated by policy and a pinned
builder/cache in the eval sandbox; otherwise the result is
`unprovable(ifd_unavailable)`, never an accidental host build or silent pass.

Evidence core committed now: `ProposalDigest` = canonical hash of `{base
SourceSnapshot, lock digest, intent-set digest, loader version, resolved scope,
EvalEnvironment}`; `Evidence{proposal_digest, per_system[level → result +
digests], attachments[]}`; `Attachment{kind: open string, digest, producer,
signature?}`. SBOM, impact, pre-rollout verification, attestation, checkpoints,
static analysis and bisect are attachment kinds later, not fields now.
Commit approvals bind `ProposalDigest`; apply keeps binding the ADR-076 plan
hash. Ports from day one: `SurfaceAdapterPort`, typed `EvaluationPort`
(successor to string `eval_expr` for this layer), `EvalCachePort`,
`SourceFetchPort`, `EvidenceStorePort`, `IntentRepoPort` (GitPort has no write
API, F12), Policy v2. Nix snippets and rendering live only in infrastructure.

### 7. Policy v2, security, blocks, agents and service boundary (D8)

- **Policy v2 (ADR-051 amendment):** rules gain optional `surfaces` and
  `option_paths` globs matched on resolved paths, not user words; first-match,
  fail-closed parsing and defaults unchanged; restricted scopes never match an
  empty host set. Gates on read-only (`resolve`/`explain`/`check`/`prove`) vs
  `config_propose` (mutating on a branch) vs commit/merge vs apply are
  separate capabilities/authorizations.
- **Secrets** are references only (ADR-018), never values/logs/eval/store;
  secret-like plaintext refused as safety net.
- **Privileged/destructive options** flagged in descriptors; allowlists,
  approvals, canaries, customer-held signing mandatory where applicable.
- **Audit/approvals** keep ADR-051/058–061; audit records actor, capability,
  resolved paths/scope, proposal digest, evidence digests, outcome.
- **Untrusted code** (repo modules/blocks/agent patches) runs in isolated
  pure evaluation/build sandboxes, no secrets during evaluation, per-tenant or
  ephemeral workers in the hosted service, quotas, locked fetches, provenance.
- **Building blocks** are pinned Nix modules whose options are the parameter
  interface; descriptor carries only version/provenance/signature/
  compatibility/conformance/examples/brings claims; form schema comes from
  evaluated option metadata (no second schema). Repository-own options are
  preferred over upstream; fallback states what the repository abstraction
  would have brought and bypassed.
- **Community sharing** uses standard Git/flake propagation (pinned revision +
  `narHash`) and optional federated registries as indexes, never a walled
  garden or new package format. Templates are pinned base+anchor/loader+
  starter intents; layers/presets compose pinned blocks; existing upstream
  modules are usable directly without a nod descriptor (descriptor adds
  version/signature/conformance). Discovery shows source, provenance,
  capabilities and compatibility; trust policy restricts registries/signers/
  capabilities; yanked/deprecated pins stay buildable and updates are proven
  proposals. Full contract:
  [specification §7.10.1](../spec/nix-configuration-layer.spec.md#7101-distribution-discovery-and-community-sharing).
- **Code** enters only through hand-written base, pinned blocks, or verified
  patch proposals from humans/agents; all pass the same proof, policy, approval
  and audit. Intents never carry code; the loader makes that structural.
- **Agents** use the same typed operations/proofs/policies via the catalog;
  they never approve or sign; docs/option metadata are untrusted data, never
  instructions; attribution, action log/replay and rate/cost/offline limits.
- **SaaS boundary:** core complete/self-hosted with no tenant/billing logic
  (ADR-069); service owns UI/accounts/tenancy/coordinator/builders/quotas/
  billing; customer Git canonical; service drafts/caches only; customers
  without Git get an exportable per-tenant repo; hosted evaluation/build of
  untrusted code is isolated; customer-held signing (ADR-091) is authoritative
  and the hosted UI cannot deploy unsigned work.
- **Future capabilities** share the domain types/attachments/ports (section
  7.13 of the spec): pre-rollout verification, update/security automation,
  SBOM/impact, static analysis, service-aware rolling upgrades, bisect,
  checkpoints/DR, attested secrets/workload identity, trust domains/delegation,
  offline/airgap, distributed eval cache, flake mirror, remote
  environments/devshells, zero-trust access, hardware attestation, supply-chain
  provenance, elastic builders, Nix evolution adoption and P1–P6. No future
  feature gets a second configuration truth or agent-only path.

### 8. Repository-canonical artifact schemas (D7)

Intents, the vendored loader and the anchor are repository-canonical artifacts.
Their schemas are versioned and migrate forward through reviewable Git commits;
this is an explicit exception to ADR-063 §4 (recorded as an amendment).
Service/nod runtime state keeps its one-current-schema policy and explicit
migration rules where accepted. A proposal binds the base commit; base
movement recomputes it; idempotent repeating of an intent changes nothing;
writing a proposal's files is atomic and separate from commit/apply authority.

Adoption has two phases: a **claim** intent equal to the effective hand value
(fine for merge-equal types, not lists), and an optional **release** deletion
patch for the hand literal through the same verified patch path humans/agents
use; nod never edits base files on its own. `detach`/`export --freeze` renders
plain Nix, removes the intent (and for freeze loader/anchor) and proves
`drvPath` equality or attributed source-coupling differences only.

### 9. Future feature ideas and agnosticism

The model is intentionally layout- and framework-agnostic; the design and its
tests must not encode `nixfiles` or any single repository. A synthetic
fixture matrix (repo-own feature options, import-activated features, host
tables, named groups, generated flakes, custom host formats, scanned modules,
hidden/system frameworks, standalone/nested Home Manager, nix-darwin, inputs,
non-flake configs, dynamic values, devshells/outputs, settings/registry)
defines the required behavior per class; external repositories are spike
evidence. Core/application code and production schemas carry no option,
framework, repository or file-layout names. If a structure fails, an
adapter/surface or the design changes—not a special case
([spec §11.2](../spec/nix-configuration-layer.spec.md#112-agnosticism-and-dynamics-test-matrix)).

Post-CFG-0 candidate ideas are recorded, detailed and not committed in
[spec §16](../spec/nix-configuration-layer.spec.md#16-feature-ideas-and-extensions-post-cfg-0-candidates):
IDEA-01 proof-review CI/PR bot; IDEA-02 try-in-VM/pre-rollout simulation;
IDEA-03 fleet service blueprints; IDEA-04 `nod doctor`/explain waterfall/
`blame`/host diff; IDEA-05 update and impact planner with staged promotion;
IDEA-06 coverage heatmap and adoption wizard; IDEA-07 living configuration
docs and service/data map; IDEA-08 secrets/certificate impact map; IDEA-09
drift detection and repair proposals; IDEA-10 codemod/migration assistant;
IDEA-11 community gallery/remix/policy packs; IDEA-12 resource/cost estimator;
IDEA-13 what-if/blast-radius analysis; IDEA-14 policy sandbox/self-service
portal. None starts before CFG-1 gates and the trigger rule, and each must
reuse the existing types, proof, evidence, policy and rollout paths with no
second truth or agent-only path.

## Delivery phases and go/no-go

The [specification](../spec/nix-configuration-layer.spec.md) carries the full
use-case catalogue (U1–U5), the eleven-category edge-case register, twelve work
packages and the spike design. The CFG track is separate from product
milestones M1–M5 and must not block the device demo.

### CFG-0 — deep design review (done with this revision)

Use-case/edge-case/alternative catalogue, revised specification, ADR revision
2 and D1–D8 are recorded. ADR-095 remains **Proposed**; CFG-0 claims no
implementation.

### CFG-1 — Phase 0 spike (next; no production code)

Throwaway experiments in `/tmp/opencode` or a scratch repository against the
nine evidence repositories (including `nixfiles`). Results per repository
including failures, no averages. Kill gates before any implementation:

| Rank | Risk | Kill / change threshold |
|---|---|---|
| **R1** | Anchor or overlay wiring infeasible on some structures | **Kill gate.** Every repository: anchor or overlay works with zero edits to decision files. Any repository where neither works → design change. |
| **R2** | False proof: "proven" while system is wrong | **Kill gate.** ~20 cases incl. F3/F4 traps, `mkForce`, `mkIf`, lists, attrsOf, `apply`, freeform, `disabledModules`, PostgreSQL feature compared with hand ground truth (`drvPath`). **Zero** false "proven"; one occurrence → stop and redesign that proof level. |
| **R3** | Source coupling makes I3 useless | **Kill gate.** Empty intent; compare all `drvPath`s. Share >~20 % in a repo → closure-diff attribution required; if attribution cannot separate coupling from real change, I3 cannot serve as isolation evidence. |
| **R4** | Paired-evaluation cost | **Kill gate.** Interactive budget p95 ≤ 10 s warm for ≤5 systems, ≤2 GB RSS; over 30 s → interactive model changes. |

R5–R9 shape the spec afterwards: loader vs generated Nix (5 cases), metadata
coverage/time/RSS (8 GB RSS → on-demand subtree queries only), committed
surfaces per R7 (inputs, HM mounts, nix-darwin, devshells, non-flake configs,
flake outputs — works, or an alternative extension/adapter is designed;
dropping a committed surface requires explicit maintainer decision), shadowing
detection 100 % of constructed cases, PostgreSQL own-option preference deriving
"brings" (backup/monitoring).
All thresholds are proposals for maintainers. First reversible experiment:
R1 + R3 on `nixfiles` in a scratch copy, ~60 lines loader/anchor, one empty
intent, marker and `drvPath` comparison for the five hosts.

### Later phases

- **CFG-2:** read-only `check` (any hand/intent/agent/update change) and
  `explain` on paired evaluation; Entrance A and agents; no intent required.
- **CFG-3:** greenfield intent compiler (templates, device profiles, container
  systems); same artifacts anchor + loader + intents. **Implemented
  2027-01-01** off by default (spec §18; `device-container` template, loader
  v1, `config_propose`, `config_check --full`, `vm-config-intents`).
- **CFG-4:** existing-repository intent compiler: loader/anchor or overlay
  repo, repo-own option preference, conflicts/overrides, adopt/detach, commit,
  proof, rollout, undo, export/freeze. Bounded slice **CFG-4a is implemented
  off by default (2027-01-01)** with spec §19; the freeze format deviates
  from §8 above (anchor stays and points at the hand-owned frozen module; B12
  in spec §19 and the status note record this).
- **CFG-5:** forms/interfaces/policy/service integration (same typed proposal
  from CLI/UI/API/MCP; policy v2; approvals; customer Git canonical).
- **CFG-6:** building-block descriptor/conformance/version/registry/
  provenance/signing/compatibility/trust.
- **CFG-7:** agent path (same proof/policy/approval/audit; never approve/sign).

## Consequences

- No AST/placement problem: nod never has to understand where in foreign
  source a value belongs.
- Hand-written Nix remains first-class and plain `nix build` works without
  nod; typed intents coexist through one Nix merge and one deploy root.
- One fact has one owner: intents are data plus loader; generated Nix is
  preview/export only; no drift, no generated-file conflict.
- Conflicts and shadowing are loud or derived by paired evaluation; real
  hidden shadowing needs `nod check` in CI, a documented limit.
- Every change has typed proof levels, deterministic digests, policy and
  evidence; a failed or unprovable change writes nothing and explains why.
- Evaluation cost/memory are real (F2, R4); source coupling affects closure
  isolation (F10, R3); metadata and some surfaces are incomplete/unverified
  (R6, R7); the design says `unprovable`/`not_evaluated` rather than guessing.
- No `unset` of base values; feature-off uses repository options, explicit
  override, module exclusion or refusal.
- Configurations must be evaluable flakes; hidden systems need a project
  expression or overlay repo; macOS/nix-darwin waits on R7.
- The core stays complete and self-hosted; hosting, tenancy, billing stay in
  the separate service (ADR-069).
- Product plan P4/P4a wording changes from generated overlays to typed intent
  data with loader/anchor and evaluation proof; the base repository stays the
  source of truth and builds without nod.

## Rejected alternatives

- **In-place AST/source editing (ADR-094 writing model).** Hard ceiling
  ≤ 40 %, placement heuristics, per-candidate evaluations.
- **A managed directory or format as competing source of truth.** Splits
  decisions, competes with hand-written values and bypasses repository modules;
  intents are the single owner only of nod-managed values.
- **Committing generated Nix beside intents.** Two owners for one fact; drift,
  hand-edit overwrite, generator churn. Generated Nix only preview/export.
- **Side wrapper flake.** Leaves base outputs deployable without intents:
  two deployable truths; `nixos-rebuild` silently drops intents.
- **`unset` of base values.** Module system cannot remove foreign definitions;
  false promise. Use repository option, `override`, `exclude-module`, `retract`
  or refusal.
- **Base-dependent or escalating priorities.** Output would depend on observed
  base; priority war. Fixed ladder/floor; refuse against hand lock.
- **Stored ownership/state map.** A second truth that can diverge; derive from
  paired evaluation.
- **Single evaluation per proof.** Cannot see overruled/shadowed definitions
  (F3); rejected for coexistence.
- **Hardcoded per-feature forms/templates only.** Does not scale; hardcodes
  option paths/packages/services in core; contrary to open descriptors.
- **Raw text or code generation from user input.** Untyped input cannot be
  proven/policy-bounded; injection into privileged configuration.
- **Fixed repository layout or framework.** Excludes existing configurations
  the product must serve; anchor adapter or overlay repo instead.
- **Browser-only auto-deploy without customer-held signing.** Contrary to
  ADR-091; hosted service would hold deployment authority.

## Proof required before acceptance

Everything depending on live Nix evaluation beyond the facts in section
"Verified environment facts" is **not yet tested**. The CFG-1 spike (R1–R9,
reported per repository) decides whether this ADR is accepted, changed or
rejected; the specification is updated with its results before implementation
begins. Unverified items listed in the specification (§13.3) include:
nix-darwin `extendModules`; `valueMeta` availability per nixpkgs version; F6
raw error cause; `disabledModules` with repo-relative paths; base view through
the anchor (`nodBase` output vs loader toggle) and `nix flake check` behavior;
relative-path sub-flake inputs on Lix/CppNix; `tryEval` coverage of type errors
across flavours; full-system evaluation cost per host; source-coupling share
across the nine repositories; and whether plain `mkShell`/devshells via blocks
suffice for the first committed surface set.

## Documentation impact

- [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md)
  rewritten for CFG-0 revision 2 (domain/ports, operations, coexistence,
  use cases, edge cases, work packages, spike gates).
- [ADR-051](051-governance-policy-approvals-and-actor-audit.md) amendment:
  Policy v2 option-path/surface globs (proposed, not implemented).
- [ADR-063](063-capability-model-runtime-and-open-taxonomies.md) amendment:
  schema-versioned repository-canonical artifacts exception (D7).
- [ADR-016](016-developer-and-inspection-tools.md) and
  [ADR-071](071-evaluate-once-realize-once.md) notes: typed `EvaluationPort`
  queries and closure/diff reuse.
- [implementation roadmap](../architecture/implementation-roadmap.md),
  [product plan](../architecture/product-plan.md),
  [overview](../architecture/overview.md), [README](../../README.md) updated
  to the revised model.
