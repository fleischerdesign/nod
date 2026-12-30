# ADR-095: Intent-Compiled Configuration Overlays

- **Status:** Proposed — planning only, not implemented; requires a live-tested spike and maintainer acceptance
- **Date:** 2026-12-30
- **Deciders:** maintainers
- **Supersedes (writing model):** ADR-094 (Verified In-Place Editing of Nix Configurations); its check and evidence direction remains input
- **Would refine:** ADR-006 (target selection), ADR-014 (flake and lockfile management), ADR-021 (scaffolding)
- **Related:** ADR-018 (pluggable secrets), ADR-047 (machine interface), ADR-051 (governance), ADR-063 (open descriptors), ADR-069 (self-hosted boundary), ADR-076 (deterministic plan), ADR-091 (customer-held deployment authorization), ADR-092 (remote device enrollment), ADR-094 (in-place editing, writing model superseded), [nix-configuration-layer.spec.md](../spec/nix-configuration-layer.spec.md), [product plan](../architecture/product-plan.md), [user journeys](../architecture/user-journeys.md), [Nix augmentation planning](../architecture/nix-augmentation.md)

## Context

nod should let people change a Nix configuration without writing Nix. ADR-094
tried to do that by editing the user's existing files in place: locate a
candidate place, edit a temporary copy, prove the result by evaluation, and
offer a diff. Checking a change against evaluated systems is general,
structure-independent and useful on its own. Writing foreign Nix files in place
is not.

The nine-repository study in the
[specification](../spec/nix-configuration-layer.spec.md#evidence-from-nine-repositories)
put a hard ceiling on the writing model:

- at most 40 % of past commits could be written mechanically with the proposed
  edit shapes (28 % to 58 % per repository), and that was an upper bound that
  said nothing about finding the right place;
- repositories differ in reach, imports, custom host formats, named module
  groups, generated files and hidden systems, so file and placement heuristics
  and per-candidate evaluation experiments do not generalise;
- option origins and module metadata are only partly documented and sometimes
  missing, which weakens the very evidence in-place placement relies on.

"Never write Nix" cannot be built on editing foreign files. A different split
is needed: **checking** stays universal and reads evaluated systems before and
after any change, while **writing** becomes compiled, typed and proven.

## Decision

### 1. The unit of change is a typed intent

A user, CLI command, form, API client or agent expresses a declarative intent:

| Field | Meaning |
|---|---|
| scope | systems, roles or groups the value applies to |
| option path | the evaluated option path, as a list of segments |
| operation | `set`, `unset`, `add` or `remove` |
| value | a typed value, or a symbolic package reference resolved against the evaluated package set |

Everyday words such as `nod add postgresql --on hom-wrk-01` resolve to one or
more candidate intents; an ambiguous request returns a typed choice instead of
guessing. Paths are lists of segments because names such as `example.com` contain
dots. Secrets are never values: an intent references a secret name through the
configured secret backend (ADR-018).

### 2. Intents compile to generated overlay modules

nod compiles an intent to a generated Nix module for the selected systems. The
module is applied per target system through an extension adapter instead of
being written into the base repository:

- on NixOS, through `extendModules` where available;
- otherwise through a generated wrapper flake that exposes the same systems
  with a per-system extension hook.

Scope matching becomes structural: only the selected systems receive the
generated module. There is no reach heuristic and no file or line to choose.
Adapters and surfaces own system kinds and frameworks; the core names no
framework or repository layout (section 6).

The user's base repository remains a read-only library while nod manages
overlays. Accumulated intent and generated Nix modules are committed to the
user's own Git repository, so Git remains the source of truth and the change is
a reviewable diff. The repository still builds without nod. Export or freeze
materialises ordinary standalone Nix from intent and overlays, without a nod
runtime; the exit is always open.

This also resolves the "second place" objection that rejected a managed
configuration directory earlier. nod-managed values have one owner: the intent.
The base repository stays read-only, and generated modules are artifacts
derived from intent. Hand-written base values remain where they are. If a manual
base edit collides with an intent, the proof and digest surface the collision
instead of silently choosing a winner.

Dynamic module systems, conditions, directory scans and the repository's own
wrappers are acceptable: evaluation decides what is active. Values that are
code or functions are not edited as literals; they need a building block or a
verified agent patch (section 7).

### 3. Prefer the repository's own options

Option paths, types, documentation, defaults and origins come from the
evaluated configuration. Repository-own options and abstractions are discovered
from evaluated option metadata and preferred over upstream options. For example,
`my.features.services.postgresql.enable` is proposed before the upstream
PostgreSQL option because the feature module also enables backup, monitoring
and storage. Detection is confirmed by evaluation rather than source pattern
matching.

When no repository option provides the effect, nod may fall back to an upstream
option, and the preview states what the repository's own abstraction would
otherwise have added and what the fallback may bypass.

Merge behaviour is read from the evaluated result, not recomputed:

- lists declared with weak strength and ordinary list definitions;
- equal-strength definitions that conflict or merge by type;
- forced definitions and priorities;
- values that are already set or overruled elsewhere.

nod reports *effective*, *already set*, *overruled*, *conflicting* or *invalid*
with the definitions involved. A conflict is not resolved by guessing another
place; it blocks the proposal until the intent or the base repository changes.

### 4. Proof by evaluation

Every generated overlay is proven before anything is written or applied:

| Level | Checks |
|---|---|
| Value | the requested value is in force on exactly the systems in scope |
| Isolation | the same path is unchanged on all other evaluated systems |
| System | complete systems evaluate; unintended differences and errors are listed before apply or in the background |

The preview shows a plain-language summary, the Nix diff and the affected
systems, and states which proof levels completed. A wrong candidate or a failed
proof writes nothing; nod says what it tried and what failed. Some requests end
in a typed refusal rather than an unprovable change.

Proposals are deterministic: the same repository state, lock file and intent
produce the same generated module and proof. They are bound to a digest of the
base repository, lock file and intent; if those change, the proposal is
recomputed. Repeating the same intent changes nothing (idempotent), and writes
to several files or systems are atomic. Complete system evaluation is expensive
and runs before applying or in the background, while single-value and isolation
checks can be interactive.

### 5. Checking is universal and comes first

Checking a change reads the evaluated systems before and after. It does not
care who wrote the change or how the repository is organised, and it needs no
intent file. It is the foundation for read-only `check` and `explain`, for
agent and human patches, and for verifying every compiled overlay. Checking
uses the same evaluated metadata and proof as compiled intents, so there is one
evidence path for all changes.

### 6. Nix describes itself

Option paths, types, documentation, defaults, effective values and origins come
from the evaluated configuration. Core code names no option, package, service or
repository layout; packages are one kind of value among many. Adapters and
surfaces handle system kinds and frameworks such as NixOS, Home Manager or a
repository's own module system.

If a repository hides its systems, the project configuration names an
expression that returns them; without it nod reports a typed error that it finds
no systems. Configurations must be evaluable flakes. NixOS comes first; nod does
not manage Windows or macOS, consistent with the product plan. Where an origin
is unavailable, `explain` says so; it does not block a structural overlay.

### 7. Building blocks and agents cover what intents cannot

A **building block** is a typed, parameterised Nix module with a schema,
description and conformance tests. Blocks are versioned and controlled by
provenance and trust policy, written once by Nix authors, and include the
repository's own modules where they already encapsulate a decision. A block
turns a larger configuration decision into typed parameters and an intent.

Agents write modules or patches through the same typed operations and must pass
the same proof, policy, approval and audit as every other client. Agents never
approve or sign.

Users never write Nix. The honest definition of done is narrower than "never
write Nix": every configuration decision is expressible as an intent or a
block; logic that is not covered needs a block or a verified agent patch; and if
nod cannot prove a change, it says so and changes nothing. Plain Nix still
exists — in the base repository, in generated modules and in blocks — it is just
not what the user is asked to write.

### 8. One interface, separate authorizations and policy

CLI, UI, MCP and API create the same typed proposal through the capability
catalog (ADR-047). Writing and committing a change to Git and applying it to
machines remain separate steps with separate authorizations.

- Policy limits surfaces, option paths and scopes per actor on resolved paths
  and systems, not on the words typed.
- Approvals, plan-hash binding and audit keep their existing semantics
  (ADR-051, ADR-076); an approval binds the intent, generated Nix, base digest
  and target systems.
- Options can enable services and units that run as root. Policy allowlists,
  approvals, canaries and customer-held signing are required for those
  operations, not optional.
- Secrets are only referenced through configured secret backends and never
  stored as values, because evaluated configuration is readable in the Nix
  store (ADR-018). Secret-like plain-text detection is a safety net, not a
  guarantee.
- No language model sits in the deterministic core. Models use the same typed
  operations as every other external client.

### 9. Product fit and the hosted boundary

One engine serves both entrances in the [user journeys](../architecture/user-journeys.md):

- **Entrance A — existing NixOS:** run read-only `check` and `explain` on an
  existing flake, with no account, daemon or migration. An optional overlay
  comes later.
- **Entrance B — device makers:** templates, device profiles and "container to
  fleet" are intent compilation from a profile and its parameters, with no Nix
  and no existing repository.

The same intent compiler supports P2/P3 templates, P4 forms, P4a check/explain,
P5 assisted operations and P6 evidence in the [product plan](../architecture/product-plan.md).
The core stays complete and self-hosted with no tenant, billing or SaaS logic
(ADR-069). The hosted service owns the UI, accounts, tenancy, the operated
coordinator and builders, billing and reports.

Customer-held deployment authority (ADR-091) still governs releases: the hosted
service may prepare intent commits, plans and proof, but the customer signs
releases with software they run locally. The hosted UI is not sufficient
authority. The canonical source is the customer's Git repository, or a
service-hosted per-tenant Git repository that can be exported; service
databases hold only drafts and caches.

Shared hosted builders that evaluate untrusted repository, block or agent code
need per-tenant or ephemeral isolation, no secrets during evaluation, separated
stores and caches, provenance and quotas. Where customers without their own
builders build remains an open product question in the
[product plan](../architecture/product-plan.md#open-questions). The block and
template supply chain needs pinned versions, signatures or provenance,
compatibility checks and a curated set.

### 10. Relationship to ADR-094

ADR-094's check-first direction is adopted, and its writing model is replaced:

- **Adopted:** check any change on evaluated systems; evaluation proof; prefer
  the repository's own options; placement rules for ambiguity and forbidden
  places; Nix describes itself; one typed path for all interfaces; a
  deterministic core.
- **Replaced:** in-place editing of foreign files; file, line and reach
  location heuristics; per-candidate evaluation experiments as the main writing
  mechanism.

The nine-repository measurements remain the evidence for why in-place writing
was rejected, not a measure of this model.

## Delivery phases and go/no-go

The [specification](../spec/nix-configuration-layer.spec.md) carries the
details; the phases are ordered so that read-only value and the greenfield
device path do not depend on arbitrary existing-repository overlays.

### Phase 0 — Spike

Throwaway experiments against `nixfiles` and the nine repositories from the
evidence study. Results are reported per repository, including failures; an
average would hide structures that do not work at all.

| Question | Needed result |
|---|---|
| Can each repository's systems be extended through `extendModules`, an adapter or a project hook? | per repository: method, gaps, custom frameworks, hidden systems, macOS |
| Can option metadata, effective values and origins be extracted with `nix eval --json`? | measured cold and warm time and memory; documented gaps |
| Do about 20 worked cases produce the requested value on exactly the scope systems, with no unintended system diffs? | each case passes or is explained |
| Are repository-own options discovered and preferred? | the nixfiles PostgreSQL case selects the own feature and brings backup and monitoring |
| Do idempotence, diff and byte preservation of the base tree, and export/freeze work? | measured; standalone Nix exports without nod |
| Is the approach viable across the examined structures? | decide go, change or reject |

The spike decides whether this ADR is accepted, changed or rejected.

### Phase 1 — Read-only check and explain

`check` and `explain` work on changes anyone made, with no intent file. This is
the entrance A path and useful to agents without any writing capability.

### Phase 2a — Greenfield intent compiler

Compile profiles, templates and container systems for the device entrance and
the hosted demo (P2/P3). This is the first compiler slice and comes before
arbitrary existing-repository overlays.

### Phase 2b — Existing-repository overlay compiler

Compile intents against an existing repository, including repository-own option
discovery, commit to the customer repository, rollout, undo and export/freeze.

### Phase 3 — Forms, interfaces, policy and service integration

Generated forms in UI, CLI and MCP over the same typed operations, policy,
approval and plan-hash binding, and service tenant integration.

### Phase 4 — Building-block registry and signing

Descriptor contract, conformance tests, versioned registry, provenance and
signing, compatibility and curated trust.

### Phase 5 — Agent path

Agents create modules and patches through the same operations, with the same
proof, policy, approval and audit; they never approve or sign.

The phases align with the product sequence M1–M5 in the
[product plan](../architecture/product-plan.md#sequence): the configuration
layer is a separate track. The spike and read-only `explain` need nothing from
M1–M3 and must not block the device demo; later slices replace demo-specific
forms where they are ready in time. A feature outside the sequence requires a
maintainer need, two independent prospective users or a pilot blocker.

## Consequences

- No AST or placement problem: nod never has to understand where in foreign
  source a value belongs.
- Works across repository layouts and dynamic module systems because evaluation
  decides; custom frameworks only need an extension adapter or hook.
- Configuration becomes typed data that is reviewable, policy-bound and
  tenant-friendly, while generated Nix keeps a readable diff and can be
  modified as ordinary Nix after export.
- Evaluation cost and memory are real; results must be cached per lock revision
  and complete system proofs run before apply or in the background.
- nod depends on Nix option metadata and system-extension adapters. Origins or
  metadata may be missing; a repository may need a hook to expose systems.
- Configurations must have evaluable flakes with discoverable systems.
- Options can execute privileged code; allowlists, approvals, canaries and
  customer-held signing are mandatory controls.
- Generated Nix is nod-owned while managed; export/freeze is a one-way handover
  to ordinary Nix.
- Arbitrary new logic still needs a building block or a verified agent patch;
  nod reports honestly when a change is unprovable.
- The product plan's P4 and P4a wording changes from "edits existing files in
  place" to generated overlays with evaluation proof
  ([product plan](../architecture/product-plan.md#product-ideas)).
- The core stays self-hosted and complete; hosting, tenancy and billing stay in
  the separate service (ADR-069).

## Rejected alternatives

- **In-place AST/source editing** (ADR-094 writing model). A hard ceiling of at
  most 40 % of commits, placement heuristics and per-candidate evaluations
  cannot be the foundation for "never write Nix".
- **A managed directory or format as competing source of truth.** It splits
  decisions, competes with hand-written values and bypasses the repository's own
  modules. In this model intent is the single owner of nod-managed values and
  the base repository stays a read-only library.
- **Hardcoded per-feature forms and templates only.** It does not scale and
  would hardcode option paths, packages and services in the core, contrary to
  Nix describing itself and open descriptors (ADR-063).
- **Raw text or code generation from user input.** Untyped input cannot be
  proven, reviewed or bounded by policy and invites injection into privileged
  configuration.
- **Requiring a fixed repository layout or framework.** It would exclude the
  existing configurations the product is meant to serve.
- **Browser-only auto-deploy without customer-held signing.** The hosted
  service would hold deployment authority, contrary to ADR-091.

## Proof required before acceptance

Everything that depends on live Nix evaluation is **not yet tested**. The
Phase 0 spike above, reported per repository, decides whether this ADR is
accepted, changed or rejected, and the
[specification](../spec/nix-configuration-layer.spec.md) is updated with its
results before implementation begins.
