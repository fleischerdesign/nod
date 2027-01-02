# nod — Nix Configuration Layer Specification (CFG-0, Accepted; CFG-1 complete; CFG-2 implemented; CFG-3 implemented; CFG-4a implemented; CFG-4b implemented; CFG-4c implemented; CFG-4d implemented; CFG-5a implemented; CFG-5b-1 implemented)

> **Status:** Accepted — ADR-095 revision 2 accepted with conditions
> (2026-12-31); CFG-1 spike complete with outcome **GO with conditions**
> (§11.3/§11.4). **CFG-2 implemented (off by default) on `develop`
> (2026-12-31):** §17 domain/application/infrastructure slice, `nod config
> check|explain`, catalog operations/schemas, feature gate and tests landed;
> see §17 status note for residuals and additive implementation details.
> **CFG-3 implemented (off by default) on `develop` (2027-01-01):** greenfield
> intent compiler (§18; `device-container` template, loader v1,
> `config_propose`, `nod config set|add|override|retract|propose`,
> `config_check --full`) landed with domain/application/infrastructure/CLI/
> catalog/schema tests, `checks.intent-loader` and the `vm-config-intents` VM
> check; §18 A1–A22 are normative for the slice and its status note records
> additive implementation details and residuals.
> **CFG-4b implemented (off by default) on `develop` (2027-01-01):** intent
> schema v2 + loader v2 migration contract §20 (C1–C24; exclude-module,
> snapshot override/remove with freeze acknowledgment, stored selectors,
> package kind) is normative and implemented; trigger: maintainer direction
> 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles
> fleet; nixfiles need for tags/packages/exclusions not separately verified).
> v1 intents and loader v1 stay byte-identical; `config init --upgrade`
> migrates by equal drvPath. No new ADR.
> **CFG-4c hand boundary and rollout contract is implemented off by default in §21 (2027-01-01):** trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; nixfiles use of adopt/release/detach or an apply gate is unverified. The lead accepts under ADR-095 D5/D6: (a) optional `GitOpsPlan.config_gate` field and `.nod.toml` key `[config_layer] apply_gate`; (b) the D5 deviation (E8/E20 in §21: derivation-diff attribution before building, with no second build pipeline); (c) the §7.6 deviation (E16 in §21: plan-hash-bound apply gate and its rollout/sync refusals). No new ADR.
> **CFG-4d, CFG-5a and CFG-5b-1 are implemented off by default on `develop` (2027-01-02):** CFG-4d repo-own option preference/brings/in-scope diff (§22), CFG-5a Policy v2 config-write subjects, `ProposalDigest` commit approvals and config-commit audit (§23 G1–G9, A1–A6), and the bounded CFG-5b-1 slice (§23.2 F1–F6: apply-side Policy v2 for `deploy_apply`, one deploy approval bound to `GitOpsPlan.plan_hash`, global agent-approver ban, signed v5 apply audit entry and CFG-5a gap fixes). Trigger recorded as maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet) — recorded as maintainer direction, not as a verified need; nixfiles use of Policy v2/approvals/apply gate unverified; maintainer continued autonomous execution 2027-01-02; ADR-051 self-approval caveat applies; no new ADR; CFG-5b-2/CFG-5c/CFG-5d/CFG-5e deferred.
> **Date:** 2026-12-31 (CFG-3 contract §18 added and implemented 2027-01-01; CFG-4b contract §20 added 2027-01-01; CFG-4c contract §21 added 2027-01-01; CFG-4d contract §22 and CFG-5a contract §23 added 2027-01-01/02; CFG-5b-1 contract §23.2 added 2027-01-02)
> **Revision:** CFG-0 deep-design revision 2 + CFG-1 spike results. This
> document and [ADR-095](../adr/095-intent-compiled-configuration-overlays.md)
> replace the earlier intent-compiled overlay draft (generated Nix modules
> committed next to intents, side wrapper flake, `unset` of base values). The
> check/explain direction, the evidence from nine repositories and the worked
> cases remain input. The in-place writing model of
> [ADR-094](../adr/094-intent-based-configuration-layer.md) stays superseded.
> Live-verified facts and spike findings are recorded in §4, §11.3 and §11.4;
> items outside those results remain explicitly unverified until implemented.
> **Related:** [ADR-095](../adr/095-intent-compiled-configuration-overlays.md)
> (Accepted, revision 2), [ADR-094](../adr/094-intent-based-configuration-layer.md)
> (writing model superseded), [ADR-016](../adr/016-developer-and-inspection-tools.md),
> [ADR-018](../adr/018-pluggable-secrets-management.md),
> [ADR-042](../adr/042-configuration-surface.md),
> [ADR-047](../adr/047-machine-interface-contract.md),
> [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md),
> [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md),
> [ADR-069](../adr/069-coordinator-worker-and-self-hosted-boundary.md),
> [ADR-071](../adr/071-evaluate-once-realize-once.md),
> [ADR-076](../adr/076-deterministic-gitops-plan-and-hash.md),
> [ADR-090](../adr/090-availability-aware-fleet-verification-and-late-host-convergence.md),
> [ADR-091](../adr/091-customer-held-deployment-authorization.md),
> [ADR-092](../adr/092-remote-device-enrollment.md),
> [ADR-095](../adr/095-intent-compiled-configuration-overlays.md),
> [product plan](../architecture/product-plan.md),
> [user journeys](../architecture/user-journeys.md),
> [implementation roadmap](../architecture/implementation-roadmap.md),
> [Nix augmentation planning](../architecture/nix-augmentation.md),
> [NixOS VM verification](nixos-vm-verification.spec.md),
> [fleet static analysis](fleet-static-analysis.spec.md),
> [Nix update automation](nix-update-automation.spec.md),
> [device images and profiles](device-images-and-profiles.spec.md).

## 1. Context and motivation

People should be able to configure a Nix fleet and still write Nix by hand
where they want to. They must never be forced to choose between the two, and
a repository must never carry two competing records of the same fact.

Three observations set the design:

1. In-place editing of foreign Nix source cannot carry "never write Nix". The
   nine-repository study (section 3) measured at most 40 % of past commits as
   mechanically writable and found repository layouts, custom frameworks,
   generated files and hidden systems that no placement heuristic covers.
2. The Nix module system can **add** definitions and merge them, but it cannot
   remove a definition another module contributed. Any model that promises
   "unset a base value" is dishonest about Nix semantics.
3. Evaluated metadata hides definitions that lose a priority contest. A single
   evaluation cannot tell whether nod overruled a hand-written value or a
   hand-written value overruled nod. Coexistence needs paired evaluation.

The design therefore separates three things:

- **Desired declarations** in the user's Git repository: hand-written Nix and
  typed nod intents, merged by Nix's ordinary module system.
- **Derived facts**: effective values, origins, ownership states and diffs,
  computed from evaluation and never stored as a second truth.
- **Effects**: proposals, commits, approvals, plans and rollouts, each with
  their own authority and evidence.

### 1.1 Goals

1. Cover every typed part of NixOS, Home Manager, nix-darwin, flakes/inputs,
   overlays, development environments, images/outputs and repository-own
   frameworks through open surface descriptors and adapters.
2. Let users set, add, override, retract, adopt and explain values on hosts,
   roles, tags, groups, inventories or fleets without writing Nix.
3. Keep hand-written Nix first-class: unbounded expressiveness, unchanged
   workflow, plain `nix build`/`nixos-rebuild` working without nod.
4. Prove every change before it has effect: value in scope, isolation on other
   systems, complete system evaluation, deterministic digests and evidence.
5. Give CLI, UI, API, MCP, agents, blocks and the service one typed model and
   one proof path, with writing/committing and applying separately authorized.
6. Leave an open exit: export/freeze produces ordinary standalone Nix; detach
   releases one managed piece; the base repository is never owned by nod.

### 1.2 Non-goals and explicit limits

- nod does not promise to remove a definition that hand-written Nix
  contributed; see `override`, `exclude-module`, `retract` and the refusal
  rules in section 7.4.
- nod does not edit hand-written Nix files on its own. Adoption may *offer* a
  proven deletion patch through the same patch path agents and humans use; it
  is a separate, reviewed change.
- nod is not a Nix formatter, refactoring engine, package manager or a general
  code generator. New logic lives in hand-written Nix, pinned building blocks
  or verified patches.
- nod does not promise that every option has a form, that every configuration
  is evaluable, or that evaluation is cheap. It promises to say so honestly.
- Systems must be evaluable to be proven. Flakes are the first surface;
  non-flake configurations (`default.nix`/`configuration.nix`/legacy
  expressions) are a committed surface through an adapter or project
  expression and remain unverified until CFG-1 (R7). They are not silently
  dropped.
- No application data management, no Windows support. nix-darwin is a
  committed surface; the extension mechanism and deployment scope are verified
  by CFG-1 (R7, `extendModules` unverified). If extension fails, an
  anchor/overlay alternative must be designed—not the surface dropped.
- Core stays complete and self-hosted with no tenant, billing or SaaS logic
  (ADR-069).

### 1.3 The single-truth invariant

There are two **input channels** and one **truth**:

- **Inputs:** hand-written Nix in the base repository, and typed intents in the
  same repository. Both are declarations that enter the same Nix module
  evaluation.
- **The truth:** the evaluated configuration produced from that Git commit by
  the same Nix evaluation that is built and rolled out. For a system, its
  effective configuration and closure are the only answer to "what is it?".
- **No second record:** nod stores no ownership map, no parallel desired state
  and no committed generated-Nix copy. Service databases hold drafts and caches
  only. A proposal may render Nix for preview/export, but that rendering is an
  artifact, not a source of truth.
- **No second deployment path:** there is one anchor (or one overlay
  repository) whose build output includes intents. A side wrapper flake that
  leaves the base `nixosConfigurations` deployable without intents is rejected
  because it creates two deployable truths.

What nod *owns* is exactly its intent files. What hand-written Nix owns is
everything else. Ownership is a property of where a declaration lives, not a
stored flag. `explain` and `check` derive who defined an effective value and
which declaration won from paired evaluation (section 9).

"Intent vs effective value" is not two truths: intent is the request, the
evaluated system is the result. Defaults, `mkIf`, merging and derived values
can make them differ; the proof and `explain` make that difference visible
instead of hiding it.

## 2. Relationship to existing nod capabilities

- Uses the existing evaluation, plan, diff, closure resolution, rollout,
  approval and rollback paths. It adds a configuration source, not a second
  deployment pipeline.
- Flake inputs keep using the existing update path (ADR-014); input changes
  are a separate narrow surface (section 7.3).
- Secret values stay with configured secret backends (ADR-018); intents carry
  symbolic references, never secret values.
- Service declarations for DNS, login and similar external systems keep using
  integrations (ADR-088/089).
- Fleet static analysis (AUG-12) stays read-only; its findings can appear as
  attachments to a proposal.
- Applying keeps approvals bound to the deterministic plan hash (ADR-076) and
  customer-held signing (ADR-091). Committing a proposal to Git and applying a
  plan are separate capabilities with separate authority.
- ADRs 047–050 govern the machine interface, daemon runtime, control protocol
  and fleet ownership; this layer adds catalog operations but no new shell,
  exec or remote transport.

## 3. Evidence from nine repositories

Nine public configurations with different structures were read, and up to 350
recent commits of each were classified. This measures source code only. **No
configuration was evaluated in that study**, so it does not show that nod
finds the right place; it shows why in-place writing is not the foundation.

### 3.1 How structures differ, and what breaks

| Repository | Structure | What a simple approach gets wrong |
|---|---|---|
| [fleischerdesign/nixfiles](https://github.com/fleischerdesign/nixfiles) | own feature options, roles, scanned modules | upstream option bypasses the feature; user file is imported as a value |
| [Misterio77/nix-config](https://github.com/Misterio77/nix-config) | features are files, activated by importing them | there is no switch to set; the edit is a line in `imports` |
| [Mic92/dotfiles](https://github.com/Mic92/dotfiles) | host table in its own file, host-specific modules by import, macOS hosts | same, and shared files also reach macOS |
| [mightyiam/infra](https://github.com/mightyiam/infra) | one file per topic contributes to named groups such as `nixos.modules.pc` | the path in the file is not the option path; `flake.nix` is generated |
| [hlissner/dotfiles](https://github.com/hlissner/dotfiles) | host files are a custom format, translated into modules by a library | the host file is not a NixOS module |
| [mitchellh/nixos-config](https://github.com/mitchellh/nixos-config) | few files, user file called as a function, macOS and Linux | list elements depend on the machine name; origin is probably lost |
| [NixOS/infra](https://github.com/NixOS/infra) | several areas with separate wiring, a team | conventions differ within one repository |
| [ryan4yin/nix-config](https://github.com/ryan4yin/nix-config) | host switches inline in a list in an output file, scanned directories | there is no host module file for them; system names are composed |
| [jakehamilton/config](https://github.com/jakehamilton/config) | own project framework; the flake exposes only macOS systems | nod does not even find the NixOS systems |

### 3.2 How often a mechanical edit could be enough

A commit counts as supported only if *all* its changes to configuration files
fit the edit shapes below. Commits that touch only packages, libraries, tests
or `flake.nix` are left out.

| Repository | Commits | Supported shapes | Needs code | Files added or moved | Embedded text |
|---|---|---|---|---|---|
| fleischerdesign/nixfiles | 139 | 54 (39 %) | 63 | 12 | 10 |
| Misterio77/nix-config | 198 | 78 (39 %) | 76 | 16 | 28 |
| Mic92/dotfiles | 127 | 47 (37 %) | 59 | 14 | 7 |
| mightyiam/infra | 293 | 116 (40 %) | 128 | 43 | 6 |
| hlissner/dotfiles | 162 | 46 (28 %) | 87 | 15 | 14 |
| mitchellh/nixos-config | 156 | 84 (54 %) | 52 | 13 | 7 |
| NixOS/infra | 161 | 94 (58 %) | 48 | 10 | 9 |
| ryan4yin/nix-config | 226 | 71 (31 %) | 117 | 23 | 15 |
| jakehamilton/config | 182 | 70 (38 %) | 71 | 32 | 9 |
| **Total** | **1,644** | **660 (40 %)** | **701 (43 %)** | **178 (11 %)** | **105 (6 %)** |

The parser reproduced all 2,112 Nix files of these repositories exactly
(for the first one without its checks). Reading the numbers correctly:

- 40 % is an **upper bound** for what nod could write mechanically. It says
  nothing about finding the place.
- The authors are experts and often combine several changes in one commit.
  Everyday requests of less experienced users may be simpler; that is an
  assumption, not a result.
- The classification is a rough script, not a reviewed study.

### 3.3 Conclusions

1. No fixed set of layouts can cover this variety. nod must not contain a list
   of known structures.
2. **Checking is far more general than writing.** To check a change, nod needs
   only the evaluated systems before and after. It does not matter how the
   repository is organised or who wrote the change.
3. Writing must be structural and typed: intent data enters through an explicit
   anchor, not through edits to foreign source. Logic that typing cannot cover
   needs a block or a verified patch, both proven by the same check.

## 4. Verified environment facts

The CFG-0 deep review performed read-only probes on 2026-12-31 against
`nixfiles` at `ed993e4c` with Lix 2.95.4 on `mob-nb-01`. Both repositories were
clean before and after. These facts drive the design; every other Nix
behaviour claim in this specification is a spike question (section 14).

| ID | Fact | Result / status |
|---|---|---|
| F1 | `nixosConfigurations.<h>` exposes `extendModules` | **verified** (`hasExtend: true` on nixfiles) |
| F2 | Cost of one option query on one host | **verified** (one host, one laptop): cold 6.8 s / 257 MB; warm 0.8–1.4 s / 290–530 MB |
| F3 | After an intent `mkForce` (priority 50), do `definitionsWithLocations`/`files` still show the overruled base definition? | **verified: no.** Only the nod definition remains, `highestPrio: 50`; lower-priority definitions are invisible |
| F4 | A plain intent (priority 100) against a different base value at 100 on a `bool` | **verified:** evaluation fails (conflict throw; `tryEval` returns `success:false`) |
| F5 | `_file = "nod/intents/abc.json"` attributes the definition to the intent file | **verified** (appears in `options.environment.etc.files`) |
| F6 | `mkIf false { undeclared.option = …; }` evaluates | **verified:** no (`tryEval` false); error cause inferred, text not inspected |
| F7 | Per-instance origins inside `attrsOf submodule` | **verified** on nixpkgs `27.05.20261217` only: `options.users.users.valueMeta.attrs.<n>.configuration.options.<o>.files` works |
| F8 | Home Manager standalone exposes `extendModules` | **verified** at rev `2bceff14` (`modules/default.nix:74`) |
| F9 | nixfiles discovers modules recursively by marker files (`nixos.nix`/`home.nix`) | **verified** (`lib/discovery.nix`); a generated file with a marker name inside a scanned directory would be imported on **all** hosts |
| F10 | nixfiles deliberately removed `flake.rev`/`lastModifiedDate` because every commit changed closures | **verified** (`features/services/portal/nixos.nix:33-36`); other repositories likely still couple (unverified) |
| F11 | nod discovery/evaluation is hard-wired to `nixosConfigurations`; `eval_expr` builds expression strings | **verified** (`crates/nod-infrastructure/src/nix/cli_evaluator.rs:179,302,368,1239-1257`) |
| F12 | `GitPort` has no write/commit operations | **verified** (`crates/nod-domain/src/ports/git.rs:18-53`) |
| F13 | Policy v1 scopes by capability and hosts only, no option-path dimension | **verified** ([ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md) §2) |
| F14 | ADR-063 §4 rejects legacy layouts instead of migrating them | **verified** ([ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md) §4); conflicts with intent files living in the user repository unless an exception is recorded |
| F15 | ADR-095 §6 said nod does not manage Windows or macOS | **verified**; conflicts with the expanded nix-darwin scope and is resolved in revision 2 by moving macOS decision to the spike |

## 5. Coverage of Nix and surfaces

Three levels describe how far a user can go without writing code:

- **Intent:** nod writes typed data that the loader turns into module
  definitions.
- **Parameters:** someone writes the logic in Nix once (or a pinned block is
  used); nod configures it through typed parameters.
- **Code:** handwritten Nix in the base repository, a block, or a verified
  agent/human patch; nod explains and proves it.

| Part of Nix | Example | Level |
|---|---|---|
| System options | services, networking, firewall, desktop, boot, hardware | Intent |
| Accounts and permissions | users, groups, access keys | Intent |
| User environment | dotfiles, shell, editor, themes through Home Manager | Intent through HM mount |
| Structured service settings | freeform `settings`, virtual hosts, mounts | Intent for structured types; symbolic/block for freeform leaves |
| Packages | installed programs, package version for a service | Intent with package symbolic reference |
| Containers and virtual machines | declared through their options | Intent |
| Timers and simple units | run a command every night | Intent |
| Flake inputs | add a module source, pin or follow an input | Separate narrow input surface (literal edit or sub-flake; spike R7) |
| Cache and Nix settings | trusted caches, garbage collection | Intent with trust policy |
| Secrets | which secret a service uses | Intent with secret reference; never the value |
| Building blocks | "web application with domain and login" | Parameters |
| Development environments | tools and variables of a project | Intent for option-based shells/blocks; plain `mkShell` needs a block |
| Images, tests and other outputs | build an ISO, run a check | Parameters / blocks |
| Disk layout | partitions and encryption | Parameters; destructive, separate confirmation |
| Package overrides and overlays | patch or rebuild a package | Parameters (block/overlay intent) |
| New packages, functions, conditions | package an own application | Code (base, block or verified patch) |

A **surface** qualifies when it can list its systems and mounts, describe option
types, report effective values and origins, and receive definitions through an
extension hook or an overlay repository. A surface that lacks one of these is
read-only. New surfaces are descriptors and adapters; the core names none of
the examples above.

### 5.1 Surfaces and mounts

A surface is described by an open id (ADR-063), not a closed enum:

- **NixOS system** — top-level `nixosConfigurations.<name>`.
- **Home Manager** — standalone `homeConfigurations.<name>`, or a *mount*
  inside a host surface at `["home-manager", "users", <u>]`, or shared HM
  modules for all users. Nested HM is a submodule; the mount contract carries
  the option prefix and evaluation handle.
- **nix-darwin** — `darwinConfigurations.<name>`; extension support is
  unverified (spike R7) and its deployment scope must be decided explicitly.
- **Flake outputs and inputs** — inputs are a literal in `flake.nix` and cannot
  be added by a module anchor; they use a separate narrow surface (section
  7.3).
- **Development environments, images, tests, packages** — only where an option
  system exists; plain `mkShell`, `packages.*` and raw outputs are blocks that
  bring their own option interface.
- **Repository-own frameworks** — adapter declares how to discover systems and
  where the anchor or overlay goes; hidden systems are exposed through a
  project expression.

A system reference is:

```text
SystemRef {
  surface_id: string,           // open id, e.g. "nixos", "home-manager", "darwin"
  name: string,                 // system name
  closure_attr: string,         // e.g. "nixosConfigurations.hom-wrk-01"
  mounts: [Mount],              // nested surfaces with option prefix and handle
  base_view: Handle,            // handle for paired base evaluation
}
```

### 5.2 Completeness contract: everything Nix offers

"Complete" means **capability parity, not form parity**:

1. **Nothing Nix can express is taken away.** Any hand-written Nix (module
   system, language, packages, outputs, custom frameworks) stays valid, is
   checked/explained by nod, and continues to build with plain Nix. New logic
   always has a path: base Nix, pinned building block, or verified patch
   proposal.
2. **Every configuration decision has a path.** Where evaluated metadata
   provides structured option types, intent is the typed path; where it does
   not, symbolic references/`ValuePath` rules apply; where typed data cannot
   express the decision, a block parameterises the logic; where even that is
   impossible, a verified patch changes it. A request that cannot be proven
   gets an honest refusal, never a silent gap.
3. **No hidden holes.** Every Nix capability area below has a named surface,
   path and verification state. A surface that is not yet proven is marked
   unproven/read-only in docs and UI until the CFG-1 spike or later slice
   proves it; dropping a committed area requires an explicit maintainer
   decision and breaks the completeness claim.
4. **The typed/intent layer is not a replacement for the Nix language.** A
   form cannot express every Nix function, derivation or computation.
   Complete means the system can *do* and *check* everything Nix can do, with
   typed intents/blocks where they fit and code where they do not—never
   "every Nix expression becomes a form without writing code".

| Nix capability area | Examples | Path in this design | Verification / limit |
|---|---|---|---|
| Module system core | options/types/submodules, `mkIf`/`mkMerge`/`mkOrder`/`mkOverride`/`mkDefault`, `imports`, `disabledModules`, `extendModules`, custom modules/options, assertions, warnings | Hand Nix/blocks always evaluate and are checked; intents add definitions at fixed priorities; structured option values use intent; non-representable values use symbolic/block/patch | Loader/check covers any change; R2 zero false proofs; F6 static dispatch rule |
| Nix language and arbitrary logic | functions, `let`, laziness, `builtins`, operators, new derivations, custom builders, `specialArgs`, `_module.args`, module functions | Code path (base Nix, pinned block, verified patch); `explain`/`check` for any change; never embedded in intent JSON | Proof/policy/approval for patches; no code in intents (`fromJSON`) |
| NixOS system and services | boot/hardware/disks, users/groups/SSH, networking/firewall, systemd units/timers, containers/VMs, specialisations, `system.build`, services, freeform settings | Evaluated option descriptors → intent where structured; freeform/`ValuePath` symbolic/block; destructive/privileged flagged | Structured type metadata R6; definition+value proof; R2 cases |
| Home Manager | standalone `homeConfigurations`, NixOS module mount, shared modules, dotfiles/packages/services | Surface adapter + mounts; intent on HM option paths; standalone `extendModules` verified (F8); nested mount verified by R7 | Mount contract; per-instance origins R6 |
| nix-darwin | `darwinConfigurations`, system options, macOS hosts | Committed surface via adapter; `extendModules`/anchor/overlay alternative | Unverified until R7; explain/check only if evaluable before proof |
| Flakes, inputs and lock | `inputs` (flake/path/follows/submodules), `flake.lock`, `nixConfig`, flake check; pin/follow/update | Separate narrow input surface: proven literal edit + lock update or sub-flake; input changes use existing ADR-014 path | R7 on Lix and CppNix; never claimed before proof; no anchor can add inputs |
| Flake outputs | `packages`, `apps`, `checks`, `formatter`, `templates`, `nixosModules`/`darwinModules`/HM modules, `overlays`, devShells, images, tests | Option-based outputs use options/intents; block outputs (devshell/image/test/template); non-option outputs use hand Nix/block/patch; `check` covers any output change | Blocks declare options as interface; output changes proven; R7 checks outputs |
| Overlays, packages, unfree, cache settings | `overlays`, package override/patch, `nixpkgs.config`, `allowUnfree`, `nix.settings`, substituters, trusted users, GC, `nix.registry`, experimental features | System/option surfaces where declared (intent with trust/policy flags); package/overlay logic via blocks/patches; trust warnings mandatory | Policy v2 on resolved paths; unfree read from repo config; R6 metadata |
| Development environments | `mkShell`, flake-utils/numtide devshell/devenv-style shells, remote environments | Option-based shells via intent; plain `mkShell`/tooling via block that declares its options; remote environments later (AUG-3) surface | Block conformance; devshell block R7 |
| Tests, images, containers, VMs and other buildables | `nixosTests`, ISO/raw/qcow2 images, OCI containers, VM configs, specialisations | Option/parameter intent, blocks, device profiles; existing `nod iso`/VM pipeline; destructive image/storage flags | U1/U2 acceptance; VM tests; format handling M1.1 |
| Non-flake and legacy configurations | `default.nix`, `configuration.nix` imported directly, `shell.nix`, legacy expressions | Surface adapter/project expression discovers systems and anchor via imports; overlay repo fallback; check/explain on any evaluated system | Committed surface; anchor/eval verified by R7; refusal only if genuinely unevaluable |
| Nix evaluation features | pure/impure, IFD, fetchers, unfree, CppNix/Lix, structured attrs, lazy trees, content-addressed/dynamic derivations, external builders | `EvalEnvironment` records features/settings; code/eval features stay available; honest `unprovable`/`not_evaluated` where cannot prove; AUG-8 fixture matrix | R2/R6; never silent pass on impure/unevaluable; feature gating |
| Secrets and external integrations | secret backends, service declarations, DNS/login integrations | Symbolic secret reference only; integrations existing ADR-088/089 path | Secret never in eval/store/log; policy on release |
| Nix CLI/build workflows | `nix build/run/shell/develop/flake check` usage | Definitions covered by surfaces; nod build/rollout/plan uses existing Nix paths; `check` proves any change | No reimplementation of Nix CLI; plain Nix still works without nod |

Completeness is **not** a promise that every Nix construct is a typed form;
it is a promise that no Nix capability is lost, every declaration/change can
be evaluated, explained and proven, and every gap is named and closed by a
surface, block or patch path.

## 6. Domain model and ports

All types are pure domain data. No Nix expression strings, no option names, no
framework names hardcoded in `domain/` or `application/`.

### 6.1 Option descriptors and observations

- **`OptionPath`** — declared option path as a list of segments (names such as
  `example.com` contain dots). **`ValuePath`** — a path below a freeform or
  `attrsOf` leaf that has no declared option descriptor. Proof claims about
  types apply only to `OptionPath` with structured types.
- **`OptionDescriptor`** — `surface_id`, `path: OptionPath`, type descriptor
  (open, structured when available), constraints, default if representable,
  documentation (untrusted text), visibility, `read_only`/derived flag, merge
  strategy, origin, `brings`/side effects metadata (only if derived), flags
  `destructive`, `privileged`, policy categories, and `valuePath` limits.
- **`Definition`** — value definition with file/module/priority/strength/origin
  when available.
- **`ObservedValue`** — effective value if serializable, typed reason otherwise
  (`unserializable`, `function`, `derivation-without-name`, `unavailable`), all
  visible definitions, effective priority class, and the paired state below.
- **States** (derived, never stored): `effective-sole`, `effective-merged`,
  `already-set` (same value), `overrules-hand{files}`, `shadowed{files, prio}`,
  `conflicting{files}`, `invalid{type}`, `unprovable{reason}`.
- **Reach** — systems on which a definition is effective or would become
  effective; computed per evaluation, recorded in the proposal, never stored in
  the intent as a second fact.

### 6.2 Intent

An intent is a JSON document under the repository's intents directory (default
`nod/intents/<id>.json`), one intent per file, schema versioned. JSON is chosen
because the Nix loader reads it with `builtins.fromJSON`, which structurally
cannot evaluate code. The file is plain typed data, reviewable and
merge-friendly.

```json
{
  "schema_version": 1,
  "id": "postgresql-hom-wrk-01",
  "surface": "nixos",
  "scope": { "systems": ["hom-wrk-01"] },
  "path": ["my", "features", "services", "postgresql", "enable"],
  "op": "set",
  "value": { "kind": "literal", "data": true },
  "reason": "Enable the central PostgreSQL feature on the workstation",
  "actor": "user:philipp"
}
```

Required fields: `schema_version`, `id` (unique, stable, filename matches),
`surface`, `scope`, `path`, `op`, `value` (except `retract`/`exclude-module`),
`reason`, `actor`. Optional: `priority` only if the operation permits it (never
below 50), `freeze` acknowledgment, `preconditions`, `idempotency_key`,
`provenance` (parent intent, template/block source), `unit` metadata for forms.
Unknown fields are rejected by schema validation (fail-closed).

**Value kinds** (`kind` is an open string validated against registered kinds):

| Kind | Payload | Meaning |
|---|---|---|
| `literal` | JSON scalar, list, object | Typed data; must match the option type; never code |
| `package` | attr path segments / package id | Resolved against the evaluated package set by the loader/adapter; not a Nix expression string |
| `secret` | backend, name/path, field | Reference to the configured secret backend (ADR-018); never the value |
| `block` | block id, version/pin, parameters | Pinned block plus typed parameters |
| `template` | template id/version, parameters | Template/device-profile parameters |
| `default` | none | The option's evaluated default, only representable if the default serializes; expressed through `override` semantics |

Paths are lists of segments. A dotted string is accepted at the CLI and split
with quoting rules; the stored intent always uses segments. Secret-like
plain-text values are refused as a safety net; evaluated configuration is
readable in the Nix store.

**Schema v2 (CFG-4b §20):** keeps the v1 fields and adds `op:"exclude-module"`
with `module:{kind,path}`, `value:{kind:"package",data}`, the optional
`freeze` acknowledgment on collection overrides and the optional
`scope.selector` stored as written. The resolved selector systems are still
written into `scope.systems`; v1 documents and loader v1 remain readable
byte-identically and nod writes `schema_version: 2` only when the document
uses a v2 feature (C1/C2).

**Scope selector** — canonical selector: systems, roles, tags, groups,
inventory selectors, include/exclude, `all`, tenant/fleet boundary where the
service maps it to the repository. The selector is stored as written; when a
proposal is built, it is resolved against host inventory (flake `config.nod`
labels plus the `.nod.toml` cascade) to explicit sorted unique system names
recorded in `scope.systems` and the resolution is recorded in the proposal and
evidence. The proof covers exactly the resolved names. `check --full` flags a
selector whose resolution now differs from the stored names (`selector_drift`)
and a snapshot whose base digest changed (`snapshot_stale`). Intents that write
the paths defining roles/tags/selectors are refused as circular. CFG-4b
supports `all`, `tag`, `role` and `tag`+`role` (AND, ADR-006); groups,
name-glob and include/exclude selectors are deferred.

**Operations** — the complete set is defined in section 7.4. There is no
`unset` of a base value. `retract` only removes nod's own intent.

### 6.3 Proposal, digest and evidence

- **`ChangeProposal`** — base snapshot, intent set, resolved scope, rendered
  Nix preview, semantic diff per system, proof result per level, policy
  decision, approval/signature requirements, rollback plan, evidence
  attachments.
- **`SourceSnapshot`** — existing ADR-076 source snapshot of the repository
  revision (base commit + clean/dirty state + filters).
- **`EvalEnvironment`** — Nix flavour and version (Lix/CppNix), system, pure
  mode, IFD allowed flag, allowed-uris digest, relevant Nix settings digest,
  loader version.
- **`ProposalDigest`** — canonical hash of
  `{base_source_snapshot, lock_digest, intent_set_digest, loader_version, resolved_scope, eval_environment}`.
  Any change recomputes the proposal.
- **`Evidence`** — `{proposal_digest, per_system[level → result + digests], attachments[]}`.
  **`Attachment`** — `{kind: open string, digest, producer, signature?}`.
  SBOM, impact, static-analysis findings, pre-rollout verification,
  attestation, checkpoints and bisect links are attachment kinds later, not
  fields now.
- **Approvals** bind `proposal_digest` for commit/merge; apply keeps binding
  the ADR-076 `plan_hash`. A plan records the proposal digest it came from.
- **Typed result** for every proof level:
  `proven | failed | unprovable(reason) | not_evaluated(reason)`.

### 6.4 Ports

These ports exist from day one so later capabilities do not force a redesign:

| Port | Contract | First implementation |
|---|---|---|
| `SurfaceAdapterPort` | `discover_systems()`, `extension_method`, typed `query(system, Query) → Observation`, `capabilities`, `render(intent_set)` (preview/export), `eval_environment()` | NixOS adapter; HM/darwin via spike R7 |
| `EvaluationPort` | typed `Query`/`Observation` (successor to string-based `eval_expr` for this layer); no expression strings in domain/application | Nix CLI adapter in infrastructure |
| `EvalCachePort` | lookup/store by canonical digest (source narHash, lock, `EvalEnvironment`, system, query) | local first; distributed later |
| `SourceFetchPort` | fetch/inspect source snapshots | local Git first; signed mirror later (AUG-10) |
| `EvidenceStorePort` | content-addressed evidence and attachments | local store first |
| `IntentRepoPort` | read the intent set at a revision; write a branch commit atomically; push on request | Git adapter; `GitPort` currently has no writes (F12) |
| `BlockRegistryPort` (optional) | list/search block descriptors, versions, owners and trust metadata; resolve reference to pinned source | local/Git/HTTP/federated index adapters; core works without registry using flake URLs/paths |
| `PolicyPort` | v2 policy including option paths and surface globs (ADR-051 amendment) | policy engine extension; v1 remains current until implemented |
| `EvaluatorPort` (existing) | unchanged for deployment; closure proof reuses `resolve_closures` and `closure_diff` | existing Nix adapter; no second closure pipeline |

Nix query snippets and Nix rendering live only in `infrastructure/`. Domain
and application never assemble Nix text.

## 7. Architecture and operating principles

### 7.1 Intents as data, loader instead of committed generated Nix (D1)

Two owners for one fact is rejected. The intent file is the single owner of a
nod-managed value. A small **loader** (vendored Nix file, versioned with the
repository layout) reads intent JSON and emits ordinary module definitions for
the target system. Generated Nix is never committed as the managed form; it is
rendered only for preview, review and export/freeze.

Why the loader qualifies:

- `builtins.fromJSON` reads data and cannot execute user-provided code.
- No generator-version churn in Git, no generated-file drift, no hand edits to
  a generated file that the next generation overwrites. The "edited generated
  file" case disappears; editing the JSON is just editing typed data.
- One fact has one owner. Retraction is deleting an intent file.

Honest costs: Nix users prefer reviewing Nix over JSON; the loader is a small
interpreter whose bugs affect every repository using it. Therefore the loader
is versioned, conformance-tested, kept minimal, and preview/export always
render readable Nix. ADR-094 rejected a "JSON with loader" as a *second format
beside in-place edits*; under this design the intent format exists either way,
so the generated Nix copy is the duplicate, not the loader.

Loader contract:

- Pure Nix using only `builtins` and the module-provided `lib`; **no flake input
  on nod**.
- Vendored in the repository with a version identifier recorded in evidence.
  v1 (`nix/intent-loader/v1.nix`, `loaderVersion = "1"`) and v2
  (`nix/intent-loader/v2.nix`, `loaderVersion = "2"`) coexist: v2 accepts
  schema 1 with the exact v1 rules plus schema 2, keeps the same option set
  and marker, dispatches statically by `scope.systems`, restricts
  `exclude-module` to `disabledModules` and reads packages from the system's
  own `pkgs` (§20 C2/C3/C19). The base view switches exclusions off through
  the reserved `specialArgs` flag `nodIntentsBaseView`, not
  `nod.intents.enable` (C4).
- Reads only the configured intents directory, validates `schema_version` and
  required fields, rejects unknown fields and malformed JSON fail-closed (an
  evaluation error names the file).
- Computes applied intent ids **statically per system name** (never a
  cross-host `mkIf` naming undeclared options; F6) and exposes marker option
  `nod.intents.applied = [ids]` per system.
- Applies definitions at fixed priorities from section 7.4; never computes
  priority from observed base values.
- Resolves symbolic value kinds only through registered adapters; unresolved or
  unsupported kinds fail closed.
- Exposes a base view (loader disabled) for paired evaluation: either a
  separate output (`nodBase.*`) or an adapter-flippable parameter; spike R1
  decides per surface. If a second output triggers an unknown-output warning
  in `nix flake check`, the adapter documents/avoids it.

### 7.2 One anchor or overlay repository, never a side wrapper flake (D2)

The base repository receives **one explicit anchor per output/surface builder
or independently wired builder area** that wires the loader into that output
family, or—when the base is read-only, remote, generated or otherwise not
editable—the systems are exposed through an **overlay repository** that pins
the base as a flake input and re-exports the systems. A repository with NixOS
plus standalone Home Manager builders has one anchor site in each builder (R1
observed this on `Mic92/dotfiles`); a monolithic flake-parts repo with four
independently wired areas needed four plumbing sites (R1 observed this on
`NixOS/infra`); multiple anchor sites are not multiple truths as long as every
deployable output of a claimed surface includes its loader. Hidden systems are
discovered through the adapter/project expression (R1 exposed six hidden NixOS
systems in `jakehamilton/config` this way).

- The anchor is a module list entry or a repository-own extension point
  (`extendModules` where available). It is not a second flake in front of the
  base. A wrapper flake would leave the base `nixosConfigurations` deployable
  without intents: plain `nixos-rebuild` would silently drop them. That is two
  deployable truths and is rejected.
- One root per flake: `.nod.toml` names the intents directory (default
  `nod/intents`) and the anchor configuration. One intent per file keyed by id
  makes Git merges trivial.
- In overlay-repository mode, the overlay repository is the only deploy root.
  nod refuses to deploy systems claimed by an overlay from the base root.
- The anchor and loader are repository-canonical schema-bearing artifacts and
  are versioned (D7); forward migration is a reviewable commit, an explicit
  exception to ADR-063 §4 (see the ADR-063 amendment).
- Plain `nix build` works without nod installed because the loader uses only
  Nix builtins and `lib`.

### 7.3 Surface adapters and extension methods

Adapter contract (data-described, open taxonomy per ADR-063):

- `discover_systems() → [SystemRef{surface_kind, name, closure_attr, mounts}]`
- `extension_method ∈ {extend_modules, anchor_module_list, overlay_repo}`
- `query(system, typed Query) → Observation`
- `capabilities {per_instance_origin, structured_types, disabled_modules, …}`
- `render(intent_set)` (preview/export only)
- `eval_environment()` descriptor

Surface rules:

- **NixOS** — `extendModules` verified on nixfiles (F1). Anchor can be applied
  per system through `extendModules` or a module-list entry.
- **Home Manager** — standalone `extendModules` verified (F8); as a NixOS
  submodule it is a nested mount with option prefix
  `["home-manager","users",<user>]`. R7 verified per-user intent dispatch by
  injecting an HM submodule anchor per `home-manager.users.<user>.imports` with
  the static user string from adapter plumbing (no decision-file edits); the
  HM namespace has its own `nod.intents.applied` marker independent of the
  top-level NixOS marker. `home-manager.sharedModules` alone works for
  host-scoped/all-user mounts but cannot statically filter per user: using
  `config.home.username` or `_module.args.name` inside `imports` causes
  infinite recursion, so per-user intents require per-user adapter handles.
  Origins inside nested HM are available only through the F7 `valueMeta` path
  (`options.home-manager.users.valueMeta.attrs.<user>.configuration.options...`),
  not a direct `options.home-manager.users.<user>...` path.
- **Non-flake / legacy configurations** — R7 verified a project-expression
  adapter (`project.nix`) exposing discovery (`systemNames`, `systems.<name>`
  with `surface`, `closureAttr`, `baseAttr`, `mounts`), baseline/base-view/
  candidate handles and anchor wiring through the adapter module list without
  editing `configuration.nix`; legacy `<nixpkgs/nixos>` evaluation of
  `configuration.nix` yields the same drvPath. If users run raw non-flake
  `nixos-rebuild` directly, it bypasses the project expression unless
  `configuration.nix` imports the anchor or an overlay-repo root is used; the
  adapter must make the project/overlay root the only deployable truth or
  refuse raw-path deployment of claimed systems. Plain `shell.nix`/`mkShell`
  has no option system and needs a block/wrapper or a patch.
- **nix-darwin** — unverified; spike R7 must prove `extendModules` or an anchor;
  until then darwin is out of scope for writes and only explain/check if
  evaluable. ADR-095 revision 1 §6's "no macOS" sentence is replaced by this
  explicit decision process.
- **Flake inputs** — the `inputs` attribute is a literal in `flake.nix`; R7
  confirmed no module anchor can add an input. For editable base repos the
  narrow input surface is a **minimal literal edit of `inputs` plus
  `nix flake lock`**, proven as a separate atomic change (1-line source diff,
  reviewable lock node, identical lock on Lix and CppNix when inputs are git/
  absolute path pins). Evaluation/check MUST use `--no-update-lock-file` (and
  no auto-writing of the lock) from a pinned clean source snapshot; bare
  `--no-write-lock-file` still evaluates a transient computed lock and is
  insufficient. Relative `path:` inputs are flavour-divergent (CppNix mutable
  lock vs Lix hash-pinned; locks incompatible) and must be rejected or
  adapter-special-cased. For read-only/generated bases, overlay-repository/
  sub-flake mode with a pinned non-relative base URL is the fallback; it is a
  separate deploy root and must obey the single-deploy-root rule.
- **Flake outputs** — `packages`/`checks` are intent surfaces where an option
  module exists; `apps` command definitions, `formatter`, and `templates` have
  no flake option system and stay hand Nix or are wrapped by a block with its
  own declared options plus hand-written flake output wiring (R7 demonstrated
  an option-driven package matching hand ground truth and a block-provided
  formatter). No generic fake core option surface for outputs is created;
  `check`/explain compares output attrs/drvPaths.
- **Devshells, images, tests, packages** — only option-based outputs are
  option surfaces; plain `mkShell`/`packages.*` are covered by blocks that
  declare an option interface, wired by the anchor. R7 demonstrated a
  devshell block (`packages`, `env`, `shellHook` options) producing
  `devShells.<system>.default` where intent and hand ground truth had equal
  `drvPath`, byte-identical `nix print-dev-env`, and working `nix develop`
  shell contents. Proof for devshells needs `nix develop`/`print-dev-env` or
  equivalent output check because `nix flake check` does not build devShells.
- **Generated/framework flake** (`mightyiam/infra`, `jakehamilton/config`,
  snowfall-style frameworks) — anchor placement is an adapter concern; when the
  flake is generated, overlay-repo mode is the fallback.
- **Hidden or non-evaluable systems** — a project expression may expose them;
  per system the result is `not_evaluated(reason)` and isolation for that
  system is `unprovable`, never assumed. Non-evaluable systems are never
  silently dropped from scope accounting.
- **Custom frameworks / scanned modules** — evaluation decides; the adapter
  only wires. F9 (recursive marker-file discovery in nixfiles) shows why a
  loader/anchor must never drop a file with a marker name into a scanned
  directory; intents live under `nod/intents` and the loader stays out of the
  scan.
- **Per-instance origins** — adapter capability `per_instance_origin`; verified
  only on nixpkgs `27.05.20261217` (F7). Without it, `explain` says "origin
  unavailable" rather than guessing.

### 7.4 Operations and the fixed priority ladder (D3)

The module system adds definitions; it cannot remove another module's
definitions. Operations therefore describe what Nix can actually do:

| Operation | Nix effect | Priority | Rules |
|---|---|---|---|
| `set` | ordinary definition | 100 | Sets the option to a typed value. Equal-priority base definition may conflict loudly. |
| `add` | list/attrset merge definition | 100 | Adds list elements or attrset keys. List order MUST be explicit/deterministic (default append via `mkAfter`/`mkOrder`, optional `order` override) rather than relying on module order; merge conflicts follow Nix type semantics. |
| `override` | `lib.mkForce` definition | 50 | Explicit, recorded override. The preview shows the base definitions it will shadow. Used also for "back to default" only via `default` kind and only if the default serializes. Never called `unset`. |
| `exclude-module` | `disabledModules` entry | n/a | Coarse: removes the module (and its option declarations) from the system. v2 supports `repo_path` and `modules_path` (CFG-4b C9/C10; module-key exclusion deferred); the loader fails closed for missing paths, the proof requires `graph.disabled` in the candidate and false in the base view and lists fallout (removed modules/options) requiring `--confirm-fallout` when non-empty (C11). |
| `retract` | delete nod's intent file | n/a | Always clean; only affects nod-owned definitions. Does not remove hand-written definitions. |

Rules for all operations:

- **No `unset` of a base value.** There is no native meaning; pretending
  otherwise is a false promise. "Turn off a feature" prefers a repository
  option (e.g. `my.features.services.x.enable = false`); otherwise `override`
  to `false` is explicit; otherwise a typed refusal.
- **Fixed priority ladder:** `set`/`add` = 100, `override` = 50; floor is 50.
  nod never goes below 50 and never escalates into a priority war. If the base
  locks a value with `mkForce` (50) or stronger, nod refuses: "value is locked
  by hand at <file>".
- **No base-dependent priorities.** The compiled output is a function of
  `(intents, loader version)` only. Emitting 100 only because the base uses
  `mkDefault` is rejected because it makes output depend on observed state.
- **Equal priority conflict** (e.g. base 100 + intent `set` 100 on a
  non-mergeable type) is the desired loud coexistence behaviour: Nix evaluation
  fails, state `conflicting{files}`, nothing is auto-resolved.
- **Lists/attrsets:** `add` merges; list order is wrapped explicitly by the
  loader (default append, optional `order`/`mkOrder`) because Nix merges list
  definitions in module order otherwise—R2 confirmed hand vs intent module
  order can differ and reverse the list (see §11.3). Weak-list replacement
  drops base elements; the proof reports the lost elements and must not claim
  an `add` preserved the base. Removing an element or key contributed by the
  base cannot filter it from inside the same fixpoint; it requires a
  **snapshot override** (`override` with a value computed from the base minus
  the element) only with an explicit `freeze` acknowledgment stored in the
  intent. The proof flags later base additions as shadowed. CFG-4b v2 adds
  the typed `remove` change op (lists/attrsets, stored as `override` with
  `freeze{base_digest,removed}`) and requires `freeze` on new collection
  overrides; v1 collection overrides are grandfathered (C12–C14). A `freeze`
  field is valid only on `override` for List/Attrs and its `base_digest` is
  the base-view canonical value digest; the loader validates the field only
  and the output stays `mkForce data`.
- **Static per-system dispatch:** the loader applies definitions only to named
  systems. Never `mkIf (role ∈ config…)` across heterogeneous hosts (F6).
- **Role/tag/all selectors** are stored as written in `scope.selector` (`all`,
  `tag`, `role`, or `tag`+`role` AND) and resolved by nod against host
  inventory (flake `config.nod` labels plus the `.nod.toml` cascade, C16) when
  the proposal is built; the resolved sorted unique explicit names are written
  into `scope.systems` and recorded in the proposal and evidence (stricter
  than the original "stored as written" wording, C24). The loader validates
  the selector shape but never reads it for dispatch. Changing role/tag/node
  role definition paths inside intents is refused as circular; selector ids
  exclude systems and `refresh` re-resolves them; `check --full` flags selector
  drift (C17/C18). Package values (`value.kind:"package"`) store only attr
  segments (`1–16`, regex `^[A-Za-z_][A-Za-z0-9_'+-]*$`, no `__` prefix) and
  resolve against the system's own `pkgs` module argument (no flake
  inputs/fetchers/IFD); the loader requires `lib.isDerivation` and fails
  closed naming the file and attr. `set`/`override` accept a single package,
  `add` a list of packages; admission and level 2 compare drvPaths without
  building (`.drv` only), C19–C21. Secret, block, template and default kinds
  stay deferred.
- **Freeform / `apply` / coercions / `types.raw`:** prove at definition level
  (nod's `_file` is among the highest-priority files, F5) and at final value
  when serializable. Distinguish `OptionPath` (declared) from `ValuePath`
  (below freeform/attrsOf leaf); type-safety claims only where structured
  types exist. `nestedTypes`/`getSubOptions` support is version-dependent.

### 7.5 Ownership and derived states; paired evaluation (D4)

Ownership is derived: nod owns exactly the intent files; everything else is
hand-written. No ownership map is stored or migrated.

Because evaluated metadata hides overruled definitions (F3), every proof runs
**two evaluations per affected system**: the **base** evaluation (loader
disabled) and the **candidate** evaluation (loader enabled). The anchor or
adapter exposes the base view. States are computed in the domain from the two
observations:

- `effective-sole`, `effective-merged`, `already-set`;
- `overrules-hand{files}` — a base definition was effective in the base
  evaluation and is not effective in the candidate;
- `shadowed{files, prio}` — nod's definition is not among the highest-priority
  definitions;
- `conflicting{files}`, `invalid{type}`, `unprovable{reason}`.

Localise failures with per-path `tryEval` probes and keep raw Nix error text as
detail. Never parse error messages across Lix/CppNix. R7 found `tryEval`
catches `throw` but did not catch a missing-attribute error on both flavours;
loaders must use explicit attribute traversal/validation for lookups and fail
closed rather than relying on `tryEval` alone.

A pure-Nix flake check cannot detect hand edits shadowed by a nod `override`
because Nix hides the loser (F3). `nod check` must run in CI for that guarantee;
this limit is stated in the UI and docs.

### 7.6 Coexistence with hand-written Nix

Both channels remain first-class in the same repository and system:

| Situation | Rule |
|---|---|
| Hand edit and intent on the same scalar, same priority | Both at 100 on non-mergeable type → evaluation fails loudly; `conflicting` names both files. Nothing written. |
| Hand edit under a nod `override` | Silently shadowed in Nix, but paired evaluation detects and reports `shadowed{files}`. Only `nod check` sees it; pure Nix does not. |
| Same list | `add` merges with explicit deterministic order (default append; optional `order`). Adopting elements at 100 duplicates them, so adoption requires releasing the hand definition or using `override`. |
| Same attrset | Merges per key; leaf conflicts behave as scalars. |
| Base `mkForce` (50) against nod `override` | Refused; nod never goes below 50. |
| Hand-edited "generated file" | No generated file exists in managed form; editing intent JSON is editing data, validated and proven. |
| Deleted intent | `retract`: deletion visible in Git diff; next proposal proves the result. |
| Corrupt intent JSON | `fromJSON`/schema validation fails closed, naming the file. Blast radius can be all systems if the loader reads all files; accepted because silently deploying without an intent is worse. |
| Base refactor/rename | Renamed option still works via module warning; `check` offers path migration. Removed option → evaluation error naming the intent. Renamed/removed host → "selector matches no system" is an error (empty restricted scope never matches, ADR-051). |
| Several nod roots/branches/worktrees | One root per flake (`.nod.toml`); one file per intent (id-named). A proposal binds the base commit; base movement recomputes it. Two roots claiming the same systems is a fleet-ownership conflict (ADR-050). |
| Read-only/remote/generated base | Overlay-repository mode: separate repo with base as locked flake input, anchor and loader in overlay flake, systems re-exported. Overlay repo is the deploy root; nod refuses to deploy claimed systems from base root. |
| `adopt` | Two phases: (1) claim, an intent equal to the effective hand value (fine for merge-equal types, not for lists); (2) optional release, a **proven deletion patch** of the hand literal through the same patch path agents use. nod never edits base files on its own. |
| `detach` one intent / `export --freeze` | Render to plain Nix in a hand location, remove intent, and for freeze also loader and anchor. Proof: every system's `drvPath` is identical, or attributed source-coupling differences only. |
| Plain `nix build` without nod | Holds if anchor and loader use only `builtins`/`lib`, have no flake input on nod, and loader is vendored/versioned. |
| Where ownership lives | Nowhere extra. Intents are nod-owned; everything else hand-owned. Stored acknowledgments (`override`, `freeze`, adopt claim) are fields inside the intent. Only intent schema migrates (D7). |

### 7.7 Proof machine and evidence (D5/D6)

Every proposal yields typed per-system results:

| Level | Name | Checks | Default gate |
|---|---|---|---|
| 0 | Schema/syntax | Intent schema validates; loader parses; repository flake evaluates syntax | commit/merge and apply |
| 1 | Structural (I1) | Marker option `nod.intents.applied = [ids]` matches on every system: out-of-scope `[]`, in-scope exact ids. Proves wiring and catches accidental scanned imports (F9). Cheap. | commit/merge and apply |
| 2 | Value in scope | Paired evaluation: requested value effective on exactly the resolved scope systems; definition-level proof for non-serializable values; states `effective/already-set/overrules-hand/shadowed/conflicting/invalid` | commit/merge and apply |
| 3 | Isolation | I2: target path unchanged on out-of-scope systems (cheap). I3: closure `drvPath` base vs candidate for out-of-scope systems (expensive; same work as `nod plan`/`resolve_closures`) | I2 commit/merge; I3 apply |
| 4 | Full systems | Complete systems evaluate; assertions, warnings and unintended differences listed; in-scope before merge, all systems before apply, background when long | in-scope commit/merge; all apply |

- I3 reuses the existing plan pipeline (`resolve_closures`, `closure_diff`) and
  `nix/closure_diff.rs`; no second closure pipeline is built. **CFG-3
  deviation (A16, §18):** the greenfield CFG-3 slice uses the typed
  `SystemClosure` query (base/candidate/control `drvPath` + assertions/warnings)
  instead, because `resolve_closures` has no loader-disabled base-view handle
  and `ClosureDiffPort` needs realized paths; evaluating `drvPath` writes
  `.drv` files but builds nothing. CFG-4 adds dependency-path attribution.
- **Source and cross-system coupling:** committing intent files changes the
  flake's `self` store path; repositories embedding `self`/`./.` change
  `drvPath`s on all systems even for an intent that touches no host
  (`changed: source_coupling`). Independently, in-scope changes can legitimately
  alter out-of-scope systems through fleet-wide references (for example a
  monitoring host whose scrape config is derived from every system's services;
  R2 observed this in `nixfiles`: enabling PostgreSQL on `cld-ops-01` changed
  `cld-edge-01`'s closure). Proof must attribute out-of-scope closure changes
  via closure diff into `source_coupling`, `cross_system_reference` (with the
  dependency path) or `unintended_effect`; I2 still checks the target path;
  policy decides whether a transitive cross-system effect is accepted or
  requires scope expansion. Never report "isolated" or "failed" without
  attribution. Spike R3 measures the shares.
- **Determinism:** an `EvalEnvironment` descriptor goes into every cache key
  and evidence. Evaluator selection is explicit per repository when required
  (R1 found a repo needing CppNix `pipe-operators` that Lix 2.95.4 rejects);
  nod records flavour/version/features and either uses a configured compatible
  evaluator or yields `unprovable(evaluator_incompatible)`—never silently
  evaluates with the wrong semantics. `--impure` repositories yield
  `unprovable(impure)` or evidence marked non-deterministic; never a silent
  pass. IFD is off in the eval
  sandbox unless policy enables it with a builder/cache; repositories whose
  evaluation requires IFD (R4 observed `nixfiles` hosts building
  `bun2nix`/`openchamber` during evaluation) either provision those
  derivations in the pinned environment or yield `unprovable(ifd_unavailable)`
  —never a silent pass or an accidental host build. Evaluation/proof runs
  against a pinned clean source snapshot with `--no-update-lock-file` and no
  lock-writing side effects (R7: `--no-write-lock-file` alone still evaluates a
  transient computed lock); lock freshness is a proof item and a dirty tree or
  missing lock entry is reported, never repaired silently. Unfree is read from
  the repository's own configuration; hidden/non-evaluable systems are
  `not_evaluated(reason)` and `unprovable` for isolation.
- **Caching:** keyed by `(source narHash, lock, EvalEnvironment, system,
  query)`. Any commit changes the source hash, so Nix's own eval cache does not
  help across proposals; reuse between commits (e.g. upstream option metadata)
  is an optimization to measure, not a contract.
- **Gating policy:** levels 0–2 + I2 + in-scope level 4 before commit/merge;
  I3 + level 4 on all systems before apply, bound to the plan hash. A policy
  may require stricter gates; the evidence states which levels ran and their
  results.
- **Failures:** a wrong candidate or failed proof writes nothing; nod reports
  what it tried and what failed. Unprovable requests end in typed refusals.
- **Plan reuse:** full-system/closure proof uses the existing deterministic
  plan machinery; the plan records the proposal digest.

### 7.8 Git, proposals, commit and rollout

- The user's Git repository is canonical: intents, loader, anchor and
  hand-written Nix are committed together; service databases only hold drafts
  and caches that can be exported.
- `IntentRepoPort` reads the intent set at a revision and writes a branch
  commit atomically (branch/PR creation and push only on explicit authority).
  Existing `GitPort` has no write API (F12); writes stay behind this new port,
  not scattered in application code.
- Writing/committing and applying are separate capabilities. A proposal binds
  `ProposalDigest`; changes to base/lock/intents/loader recompute it.
- Apply uses the existing rollout path: plan hash, approvals, canaries, change
  windows, late catch-up (ADR-090), auto-rollback, store-path distribution and
  checkpoints. Config rollback and system-generation rollback are separate
  operations; `nod undo`/`retract` reverts intent and proves again.
- Adoption and release edits to hand-written files, if requested, go through
  the verified patch path with proof/policy/approval; nod never edits base
  files on its own.
- Idempotent: repeating the same intent changes nothing. Atomicity: writing a
  proposal's files is all-or-nothing; deleting/replacing several intents is one
  commit.

### 7.9 Policy, governance, security and signing (D8)

**Status (2027-01-02, CFG-5a):** Policy v2 for configuration write
operations (`config_propose`, `config_commit`, `config_handover`,
`config_freeze`) with option-path/surface subjects, `ProposalDigest`-bound
`config_commit` approvals, the agent-approver ban for `config_*` and one
signed config-commit audit entry under v2 are implemented off by default
behind `[config_layer]` as specified in §23. Read-only config operations
(`config_check`/`explain`/`export`/`gate`/`init`) remain capability-only
without a subject. Policy v1 documents ignore `config` and keep byte-identical
decisions. Apply-side Policy v2 (plan/gate digest binding, ADR-091 bound to
gate digest, structured audit entry v6, global agent-approval ban), forms /
descriptor metadata (`privileged`/`destructive` flags), the `secret` value
kind and service tenant integration stay deferred (CFG-5b–CFG-5e).

The configuration layer requires **Policy v2** (amendment to ADR-051):

- Rules gain optional `surfaces` (open ids/globs) and `option_paths` (glob over
  resolved `OptionPath` segments; e.g. `services.nginx.*`, `boot.*`). Matching
  happens on resolved paths, not typed words. First-match order, fail-closed
  parse and default semantics stay as in ADR-051.
- Restricted scope matching keeps "restricted scope never matches an empty
  host set". Operations without hosts evaluate with empty host list as before.
- Policy can gate operations (`config_resolve`, `config_explain`,
  `config_check`, `config_prove` read-only; `config_propose` mutating on a
  branch; commit/merge and apply separate capabilities), require approval, bind
  plan/proposal digests, constrain max hosts and privileged/destructive
  options.
- **Secrets** are references only (ADR-018); never values in intents, logs,
  evaluation, evidence or Nix store. Secret-like plain-text detection is a
  safety net, not a guarantee.
- **Privileged/destructive options** (root services, disk layout, boot,
  firewall, users/SSH keys) are flagged in descriptors and need allowlists,
  approvals, canaries and customer-held signing where applicable.
- **Approvals and audit** keep ADR-051/058–061 semantics; commit approval binds
  `ProposalDigest`; apply approval binds plan hash; audit records actor,
  capability, resolved paths/scope, proposal digest, evidence digests and
  outcome. Agents never approve or sign.
- **Untrusted code** (foreign repository modules, blocks, agent patches) is
  isolated in pure evaluation/build sandboxes: no secrets during evaluation,
  per-tenant/ephemeral workers for hosted evaluation, cgroup memory/time
  bounds, locked fetches only, IFD off by default, quotas. Provenance and
  signatures follow the supply-chain/block contracts.
- **Customer-held signing (ADR-091)** stays authoritative: hosted service may
  prepare intents, commits, plans and proof; the customer signs releases
  locally. Hosted UI is not sufficient deployment authority.
- **Agent boundaries:** agents use the same typed operations and proofs; they
  never get approve/sign/apply authority; documentation and option metadata are
  untrusted data, never instructions; action attribution and deterministic
  action-log/replay; rate/cost/offline controls; stale-cache and
  prompt-injection cases covered by tests.

### 7.10 Building blocks

A **block** is a typed, parameterised Nix module whose options are its
parameter interface, pinned as a flake input or vendored path, plus a
`BlockDescriptor` carrying only what evaluation cannot provide:

- version, provenance and signature, compatibility range, conformance tests,
  examples, "brings" claims (verified by proof), required capabilities and
  policy categories.
- Form schema comes from evaluated option metadata; no second schema.
- Using a block = an `import`-like intent with a module reference plus `set`
  intents on its option paths.
- Repository-own modules become blocks automatically where they already
  encapsulate a decision.
- Registry with versions/pins/signatures/compatibility/trust; repository-own
  options preferred over upstream; fallback states what the repository
  abstraction would have brought and what it bypasses.
- Code enters only through (a) hand-written base, (b) pinned blocks, (c)
  patch proposals from humans/agents; all three pass the same proof, policy,
  approval and audit.

#### 7.10.1 Distribution, discovery and community sharing

Sharing is a first-class requirement, not a hosted-only feature. There is no
new package format: content lives in ordinary Git repositories, flakes, or
archives and is pinned by revision plus `narHash` like any Nix input. A
registry is an optional index/adapter over those sources; the core works with
plain flake URLs or local paths and can run fully offline.

| Shareable artifact | What it is | How it is consumed and updated |
|---|---|---|
| Module / block | Normal Nix module whose options are its parameter interface, plus a small descriptor manifest holding only what evaluation cannot provide (version, provenance/signature, compatibility range, conformance tests, examples, "brings" claims, capabilities, policy categories) | Pinned flake input/vendored path + import intent and `set` intents on its option paths; `nod block add/update/remove`; update is a proven proposal with new params, deprecations/renames and side-effect diff; rollback by pin |
| Repository-own module | Existing module in the user's repo that already encapsulates a decision | Automatically exposed as a block from evaluated options; no rewrite or republication needed |
| Existing upstream Nix module | Any `nixosModules`/`homeModules`/`darwinModules` flake output without a nod descriptor | Usable directly as a flake input; form schema and docs come from evaluated option metadata; a descriptor is optional (adds version/signature/conformance) |
| Template / profile | Pinned base flake (for example NixOS host, container app, kiosk, Home Manager, DevShell) + anchor/loader + starter intents and block set with parameter schema | `nod new --template <ref>` instantiates a project with intents, not copied generated Nix; template version is pinned; updating the template is a diff + proof, never a silent overwrite; export/freeze yields plain Nix |
| Layer / preset | Named composition of blocks + pinned inputs + typed defaults (for example "hardened server", "kiosk with web-app and monitoring") | Added as pinned input and imported by intents; composed by normal Nix module merge; conflicts/overrides visible |
| Policy/trust bundle | Signed policy rules, allowlists, trust-domain descriptors | Applied as configuration; validated fail-closed; never grants an agent sign/approve authority |

**Authoring and publishing.** A module author writes ordinary Nix and declares
options; a small manifest or flake output exposes the descriptor, and
conformance tests (for example NixVM checks) live with the module. CI can
evaluate the module to generate the form schema/descriptor snapshot, sign the
release (open provenance/signature formats compatible with Git/flake pinning
and future AUG-1 supply-chain provenance) and publish a Git tag/flake ref or
push metadata to a registry. No second option schema is maintained by hand.

**Registries are federated adapters, not a walled garden.** An optional
`BlockRegistryPort` (local index, Git-hosted index, HTTP registry or
federated registries) lists descriptors/versions/owners/trust metadata and
resolves a reference to a pinned source fetched through `SourceFetchPort`;
content and verification never depend on registry availability. Curated or
official registries can be run by the community or the hosted service, while
private/enterprise registries and self-hosted mirrors follow the same
contract. Export always includes the pinned inputs/block refs; airgap/offline
bundles (AUG-17, AUG-10) carry the same pins.

**Discovery and ranking.** Search and natural-language resolution return
typed candidates over evaluated options and block metadata; repository-own
options are preferred, then installed blocks, upstream options and plain
packages (matching the resolution order). Each candidate shows source,
version/pin, provenance/signature status, capabilities (privileged, secrets,
network, destructive), compatibility and required trust. Ranking never hides
source or bypasses policy; an unsigned/unknown block is allowed only where
policy explicitly permits it.

**Trust and lifecycle.** Pins (revision + `narHash`) and signatures/provenance
are verified; policy can restrict allowed registries, signers, block ids and
capabilities; dependency confusion is prevented by pinned sources/ids rather
than mutable names; yanked/deprecated versions stay in existing locks and
produce update/migration proposals rather than breaking builds; security
advisories can flag affected pins and propose proven updates. Untrusted block
code runs in the evaluation/build sandbox; hosted shared builders isolate
tenants. Licenses and ownership metadata are carried in descriptors; trust
domains (AUG-19) allow organizations to curate private sets without changing
the core.

### 7.11 Interfaces

Same typed operations across CLI, UI, API, MCP and service clients through the
capability catalog (ADR-047); no second tool list.

| Command (proposed names) | Meaning |
|---|---|
| `nod add <thing>` | Resolve everyday words to candidate intents/options/blocks; ask if ambiguous |
| `nod set <path> <value>` | Set a typed value at priority 100 |
| `nod override <path> <value>` | Explicit recorded override at priority 50; shows shadowed base |
| `nod retract <id>` | Delete a nod-owned intent (never removes hand definitions) |
| `nod exclude-module <module>` | `disabledModules` entry; proof lists fallout |
| `nod check` | Analyze any change (hand, intent, agent, update) against base; proof and conflicts |
| `nod explain <thing>` | Value, origins, reach, states, ownership, rule hints, raw Nix option |
| `nod adopt <path>` | Claim an effective hand value as intent; optional proven release patch |
| `nod detach <id>` / `nod export --freeze` | Render to plain Nix; freeze also removes loader/anchor |
| `nod undo` | Reverse last config change or retract intent; proves again; system rollback separate |

- Reading, proposing, committing and applying are separate catalog operations
  with separate authorizations.
- Under ADR-006 the positional argument of host commands is the target; here it
  is the subject, so targets use `--on`, `--tag`, `--role`, `--all`. The ADR
  review must decide whether this exception is acceptable.
- Forms are generated from option types: switch, choice, number, text, list,
  nested group; unsupported types show their location/read-only state and
  symbolic/block path.
- Offline and no-terminal clients get typed errors/candidate lists; raw Nix
  output is always available as detail; localized messages; accessible forms.
- Ambiguous natural language returns typed choices, never a guess; agents
  receive the same typed choices.

### 7.12 SaaS and control-plane boundary

The core is complete and self-hosted (ADR-069): no tenants, billing, pricing or
entitlements. The hosted service owns UI, accounts, tenancy, operated
coordinator/relay, builders, quotas, billing and reports.

- Customer's Git repo canonical; service DB drafts/caches only, exportable.
- Customer without Git can use a service-hosted per-tenant Git repo that can be
  exported in full.
- Shared hosted evaluation/build of untrusted repository/block/agent code needs
  per-tenant or ephemeral isolation, no secrets during evaluation, separated
  stores/caches, provenance and quotas.
- Tenant isolation covers store, cache, builder, evaluation, evidence and audit
  retention; cross-tenant cache poisoning and stale caches are tested.
- Service outage/local fallback: core works locally without service; drafts can
  be exported; core/service version drift handled by typed negotiation (future
  AUG-8/contract work).
- Exit/self-hosted parity: full export of intents, history, evidence and device
  identities; service cannot deploy unsigned work (ADR-091).

### 7.13 Future capabilities and hooks

All future capabilities consume the same domain types/attachments/ports; none
gets a second configuration path:

| Capability | Contract / hook from day one |
|---|---|
| Pre-rollout verification (AUG-11) | Verification result as `Attachment`; proof gate hook; generated change executed in throwaway environment before apply |
| Nix-aware update/security automation (AUG-18) | Option rename/deprecation/advisory detections become typed proposals/migrations with proof; never auto-deploy |
| SBOM/impact analysis (AUG-6) | Semantic option/package/service graph derived from evaluation; SBOM/impact as attachments; incomplete data marked |
| Fleet static analysis (AUG-12) | Read-only rule packs over fact model/option descriptors; findings attachments; false positives visible |
| Service-aware rolling upgrades (AUG-13) | Service graph from options/blocks; workload-aware waves over existing rollout scheduler |
| Fleet bisect/change attribution (AUG-14) | Intent history is git history; read-only timeline + attribution over evidence/plan history |
| Generation checkpoints/DR (AUG-5) | Intent history + system generations + declared data as checkpoint; restore config/system/data separately |
| Attested secrets/workload identity (AUG-4) | Secret reference kind + policy + attestation; release lease; no value in eval/store |
| Trust domains/delegation (AUG-19) | Signed intent/block/input bundles, scoped expiring delegation, cross-signing, revocation/replay |
| Offline/airgap (AUG-17) | Signed offline bundles; offline-first reconcile within authority; replay protection; no CRDT merge |
| Distributed eval cache (AUG-9) | `EvalCachePort` canonical key; signed/verified serve; poisoning isolation |
| Flake-input mirror/registry (AUG-10) | `SourceFetchPort`; lock-pinned signed bundles; mirror outage/corrupt handling |
| Remote environments/devshells (AUG-3) | New surface descriptors on the same intent/proof/policy model |
| Zero-trust access (AUG-15) | Service descriptors/capability sessions over Iroh; no shell/new listener |
| Hardware/node attestation (AUG-16) | Attester/verifier descriptors; attestation attachments and gates |
| Supply-chain provenance (AUG-1) | Attachment/evidence chain: intent hash → base/block/input digests → proof → policy/approval/signature → rollout/audit |
| Elastic/federated builders (AUG-7) | Builder descriptors/provenance/quotas; isolation; evaluation sandbox reuse |
| Nix evolution adoption (AUG-8) | `EvalEnvironment` records flavour/version/features; gated behaviour; compatibility fixture matrix |
| Product ideas P1–P6 | Templates/containers (P2/P3), forms (P4), config layer (P4a), assisted ops (P5), evidence report (P6) use the same objects/operations |

## 8. Use cases and acceptance criteria

The full end state covers all five use-case groups. Each item has a testable
outcome; "acceptance" means VM/integration or contract tests plus honest
documentation, not marketing claims.

### U1 — Devices, templates, greenfield, edge

| ID | Outcome | Acceptance |
|---|---|---|
| U1.1 | Choose a template/profile (website, container app, kiosk, signage, gateway, small server, IoT), enter parameters (env, ports, volumes, storage, domain/login, health), generate a complete NixOS system | Evaluates without nod-specific runtime; form generated from block/option metadata; preview shows brings/risks |
| U1.2 | Build self-installing image, flash and boot | Requested image format (`raw-efi`/`qcow2`/ISO) produced; VM boot from blank disk; no private key/reusable token in image |
| U1.3 | Enroll device with token/label, no screen/keyboard, no inbound port | Enrollment end-to-end over relay (ADR-092); replay/expiry/revocation tests |
| U1.4 | Change one setting; update; failed update rolls back automatically | Health failure triggers rollback without operator action; data in declared volumes preserved |
| U1.5 | Fleet of identical template devices with per-device overrides; replace device | Template change affects fleet; override survives; replace keeps role/keys; per-device scope proof |
| U1.6 | Offline/airgap device; update window/timezone; storage full; RTC/time | Catch-up after reconnect; signed offline bundle; clear refusal/errors; no data loss |
| U1.7 | Hardware attestation; image root of trust; factory reset/reflash; ARM/SD later | Attestation evidence attachment/gate; signed image root; reset/reflash runbook; ARM/SD marked deferred with reason |
| U1.8 | Data persistence across rollback/update | Declared data paths preserved; config vs system vs data rollback distinct and proven |

### U2 — Existing NixOS fleets

| ID | Outcome | Acceptance |
|---|---|---|
| U2.1 | Set/retract/add/override on host/role/tag/group/all | Proposal with resolved scope, semantic diff, proof levels; conflict and shadowed cases loud |
| U2.2 | Service on/off, packages, users, SSH keys, groups, firewall, ports, timers, units, DNS, network, containers/VMs, freeform settings | Typed intents for structured types; symbolic/block for freeform; destructive/privileged flagged |
| U2.3 | Flake inputs/lock, overlays, package overrides | Narrow input surface proven or explicitly deferred (spike R7); overlay/package param via blocks |
| U2.4 | Secrets referenced | Only reference kind in intent; no value in Git/eval/log/store; policy on release |
| U2.5 | Add/remove/rename host or role; selectors | Selector resolution recorded; empty match error; circular writes refused; fleet ownership conflict on double claim |
| U2.6 | `explain` value/origin/reach/impact; `check` for any hand/agent edit | Paired evaluation states; origin unavailable honest; raw Nix detail; no false reach |
| U2.7 | Preview/prove, commit/PR/review, approval, rollout/canary/change-window | Separate catalog capabilities; proposal digest/plan hash; audit; existing rollout gates |
| U2.8 | Late catch-up, offline host, drift detection/repair | Existing ADR-090 behavior reused; drift/check reports; repair is a proven proposal |
| U2.9 | Config vs system vs data rollback; checkpoints/DR | `retract`/undo re-proves config; generation rollback separate; checkpoints as attachment/hook |
| U2.10 | Adopt existing values; export/freeze and exit | Claim + optional proven release patch; freeze yields standalone Nix; drvPath equality or attributed source coupling; plain build works |
| U2.11 | Hand-written Nix continues | Base files untouched; plain `nix build` includes intents via anchor/loader; hand edit + intent conflict/shadow behavior per section 7.6 |
| U2.12 | Non-flake/legacy configuration | Adapter/project expression discovers systems; anchor via imports or overlay repo; check/explain/prove work; honest refusal only if unevaluable (R7) |
| U2.13 | Arbitrary Nix language, packages, functions, outputs | Code path via base Nix, pinned block or verified patch; check/explain/prove/policy/approval; hand Nix remains full language; flake outputs covered as in 5.2 |

### U3 — Governed team, SaaS, enterprise

| ID | Outcome | Acceptance |
|---|---|---|
| U3.1 | UI/API forms and natural language | Forms generated from types; NL returns typed choices; same operations as CLI/MCP |
| U3.2 | Plain-language impact/"brings" and raw Nix access | Derived from evaluation only; unknown says so; raw Nix diff/logs always reachable |
| U3.3 | Customer Git/PR integration; service drafts + local signing (ADR-091) | Service prepares branch/PR; customer signs locally; service cannot deploy unsigned work |
| U3.4 | Roles/policy per option/path/scope/actor; approvals/plan hash/audit | Policy v2 tests on resolved paths; first-match/fail-closed; audit attribution; no secret leak |
| U3.5 | Evidence report/SBOM/provenance; tenant separation; quotas/costs | Attachments/evidence content-addressed; tenant isolation in store/cache/builder/eval; quotas enforced in service, not core |
| U3.6 | Hosted/own builders; trust domains/delegation; offline bundles | Isolated evaluation/build; signed bundles; delegation scoped/expiring/revocable; no browser-only deploy authority |
| U3.7 | Onboarding/offboarding/export; self-hosted parity; service outage fallback | Export full intent/history/evidence/identities; core works locally; version drift typed; exit tested |

### U4 — Agent-native operations

| ID | Outcome | Acceptance |
|---|---|---|
| U4.1 | NL request → typed candidates/intents; ambiguity as typed choice | Agent receives same candidates/errors; no guessing; unresolved returns typed question |
| U4.2 | Agent proposes, proves, shows diff; code/module patch for uncovered logic | Patch proposal goes through same proof/policy/approval/audit; never own execution path |
| U4.3 | Incident/drift repair; update/migration proposals | Read-only diagnosis first; proposal proven; no auto-deploy |
| U4.4 | Agents never sign/approve; prompt-injection defense; attribution; action log/replay | Capability tests prove no approve/sign authority; docs/metadata treated untrusted; audit actor and operation; deterministic log |
| U4.5 | Rate/cost/offline; concurrent agents/users; scope escape and exfiltration tests | Limits in service/agent layer; stale cache/version checks; concurrency conflict via proposal digest; eval sandbox no network/secrets beyond policy |

### U5 — Future nod capabilities

All items in section 7.13 map to acceptance in their own specs; this
specification fixes the shared hooks: evidence attachments, `EvalEnvironment`,
typed queries, evaluation sandbox/cache key, intent history, provenance chain,
policy v2 and action/audit attribution. No future feature may introduce a
second configuration truth, generated-file copy or agent-only path.

## 9. Work packages

All twelve work packages are binding; order follows technical dependency, not
scope reduction. Each package lands behind off-by-default configuration and
proves its slice (unit/property/integration/failure/VM as appropriate) before
the next claims it.

| WP | Outcome | Key acceptance | Depends on |
|---|---|---|---|
| WP1 Surface/adapter framework + evaluation service | Open surface descriptors, discovery, typed queries, mounts, extension methods, eval sandbox, cache interface, `EvalEnvironment` | NixOS adapter passes R1; HM mount/darwin/inputs resolved by R7; no expression strings in domain/app; typed `Query`/`Observation` port | CFG-1 spike |
| WP2 Intent/desired-state model + Git storage | Schema-versioned JSON intents, scopes, operations, symbolic values, `ProposalDigest`, `IntentRepoPort`, adopt/detach/import, drift/conflict/undo/checkpoints hooks | Schema snapshots; atomic branch commit; retract/idempotency; selector resolution recorded; migration policy D7 | WP1 |
| WP3 Compiler/loader/anchor + generators | Vendored loader, anchor/overlay wiring, fixed priority ladder, op-to-Nix mapping, render preview/export, templates/device/container/devshells blocks | R1 anchor/overlay; R5 loader vs generated; byte-stable render; plain `nix build` without nod; no generated Nix committed | WP1, WP2 |
| WP4 Proof/verification machine | Paired evaluation, levels 0–4, I1/I2/I3, semantic diff, source-coupling attribution, closure reuse, cache, evidence, pre-rollout hook | R2 zero false proven; R3 attribution; R4 budgets; impure/IFD/unfree/hidden honest results; plan reuse | WP1–WP3 |
| WP5 Options/types/description layer | Type probing, constraints, descriptors, `brings`, destructive/privileged flags, docs, repo-option ranking, form metadata | R6 metadata coverage/time/RSS; R9 PostgreSQL bring; form generation from types; freeform `ValuePath` distinction | WP1 |
| WP6 Building blocks | Block contract, author tools, conformance tests, version/provenance/signature, registry, composition, trust, first complete set | Block declares options as parameter interface; signed/versioned; conformance suite; repository modules usable | WP3, WP5 |
| WP7 Agent path | Typed ops, patch/module proposals, proof/policy/approval/audit, prompt-injection defense, never sign/approve, offline/cost/replay | No approve/sign capability; same proof path; untrusted metadata tests; deterministic action log | WP4–WP6 |
| WP8 Interfaces | CLI/UI/API/MCP parity, generated forms, natural language, typed errors/localization, offline/no-terminal, service client | One catalog; same proposal from every surface; schema snapshots; accessible forms; raw Nix detail | WP2, WP4, WP5 |
| WP9 Policy/governance/evidence/signing | Policy v2 on resolved paths/scopes/surfaces, approvals/proposal digest, audit, provenance, SBOM/impact attachments, customer-held signing | ADR-051 amendment implemented; resolved-path tests; no secret values; audit attribution; service cannot bypass signer | WP4, WP8 |
| WP10 SaaS/control-plane boundary | Customer Git/draft sync, webhooks/PRs, builder/eval isolation, quotas, tenants, export/offboarding, trust domains | Tenant isolation tests; no tenant/billing in core; export full state; service outage fallback | WP8, WP9 + service repo |
| WP11 Lifecycle/operations | Git workflow, rollout integration, drift/repair, rollback/checkpoints, schema migration, offline bundles, device lifecycle/enrollment/images | U2.7–U2.10, U1 lifecycle; undo/rollback separation; schema migration reviewable; migration/rollback VM tests | WP2–WP4, WP9 |
| WP12 Future hooks | Contracts/test cases for eval cache, mirror, update automation, static analysis, service graph, bisect, remote envs, attestation, provenance, Nix evolution | Each future spec uses the shared types/attachments/ports; no second path; baseline tests | WP4, WP9 |

## 10. Edge-case register

Every row has a defined rule; none may be silently mis-handled. The register is
normative for specs, tests and UI copy.

### 10.1 Representation and types

| Situation | Rule |
|---|---|
| Path segment contains dots or unusual names | Store segments; CLI quoting/splitting rules; never naive string split |
| Option missing, renamed or deprecated | Evaluation error names intent path; `check` offers path migration; never guess a new path |
| Type conflict / wrong value type | Schema/type proof fails before write; typed error; no coercion beyond Nix's own |
| `null`/unset vs default | No `unset` of base; `default` only as representable `override`; otherwise refuse/explain |
| Functions, derivations, paths | Not literal values; symbolic refs or blocks; otherwise unprovable/explain |
| Strings with interpolation/quotes/injection | Serialized as JSON data and escaped by Nix loader; never concatenated into code |
| Complex types (submodule, union, attrset, list, attrsOf) | Structured forms when descriptor supports; `ValuePath` distinction; unsupported types read-only/symbolic |
| Freeform settings without option descriptors | Prove definition-level (`_file`/priority) and final value when serializable; no type-safety claim |
| `apply`, coercions, `types.raw` | Effective value differs from definition; report both; definition-level proof |
| Origin unavailable | `explain` says unavailable; never guesses; structural overlay still allowed |

### 10.2 Merge semantics and Nix module behaviour

| Situation | Rule |
|---|---|
| Defaults/weak/strong/force/override/order | Read from evaluation; fixed intent ladder; no recomputation or base-dependent priorities |
| List replace vs merge | `add` merges with explicit deterministic order; weak-list replacement drops and reports lost elements (not proven as merge); snapshot override needs `freeze` acknowledgment |
| Attrset recursion | Merges per key; leaf conflicts as scalars |
| Equal-priority conflict | Loud evaluation failure + `conflicting{files}`; nothing auto-resolved |
| Already set / overruled / shadowed | Derived states with definitions; `overrules-hand`/`shadowed` from paired evaluation |
| `mkIf` and dynamic conditions | Effect from evaluation; loader dispatches statically per system name (F6); never cross-host guard naming undeclared options |
| Computed/derived values | Show inputs if derivable; never replace computation by constant |
| Assertions, warnings, side effects | Level 4 lists all; failed assertions fail proposal; warnings visible |
| Feature sets multiple upstream values (PostgreSQL + backup + monitoring) | Prefer repository option; preview lists `brings` derived by diff; fallback states bypass |
| `unset`/remove against base definition | Not offered as `unset`; use repository option, `override`, `exclude-module`, or refusal |
| `mkForce` base lock | Refuse override below floor 50; name file/priority |
| `disabledModules` fallout | `exclude-module` proof lists removed options and downstream errors; coarse operation requires confirmation |
| Non-evaluable `mkIf false` undeclared option | F6: evaluation can fail even under `mkIf false`; static dispatch and spike probe protect |

### 10.3 Evaluation and discovery

| Situation | Rule |
|---|---|
| Flake vs non-flake | Flakes first surface; non-flake/legacy configs use adapter or project expression, anchor via imports or overlay repo; R7 verified project-expression adapter; raw non-flake `nixos-rebuild` bypasses project expression unless anchor import/overlay root used — adapter must keep one deployable truth; refuse only if genuinely unevaluable |
| HM sharedModules with per-user scope | Shared modules work for host-scoped/all-user mounts; per-user filtering via `config.home.username`/`_module.args.name` in `imports` recurses; use per-user static adapter handle with prefix `home-manager.users.<user>` |
| Flake lock freshness during proof | Run evaluation/proof with `--no-update-lock-file` and a clean pinned source snapshot; bare `--no-write-lock-file` can compute a transient lock; missing/stale lock is a typed failure, never an automatic write; commit `flake.nix` + `flake.lock` atomically |
| Relative `path:` flake inputs | Lix hash-pins, CppNix writes a mutable lock and follows edits; locks incompatible → reject or adapter-special-case; use git/absolute pinned inputs for portable locks |
| `tryEval` missed errors | R7: `tryEval` catches `throw` but missed a missing-attribute error on Lix and CppNix; explicit attr traversal/validation and fail-closed loader errors are required |
| Pure/impure, IFD, fetchers, unfree | `EvalEnvironment` records settings; impure → `unprovable`/non-deterministic evidence; IFD gated with builder; unfree from repo config |
| `specialArgs`, `_module.args`, custom module functions | Code path in base/blocks/patches; `check`/`explain` evaluate normally; typed intent only where option descriptors exist; never guess semantics |
| Flake outputs without options (`packages`, `apps`, `checks`, `formatter`, `templates`) | Blocks with option interface or hand Nix/patch; `check` covers output changes; no fake form |
| `nixConfig` in flake, `nix.settings`, registry, GC, trusted users | System/option surface or dedicated config adapter; trust warning and policy; never silently weaken trust settings |
| Structured attrs, lazy trees, CA/dynamic derivations, external builders | Evaluation/build features stay available; `EvalEnvironment` records enabled features; AUG-8 compatibility matrix; honest `unprovable` where proof cannot cover |
| Existing evaluation errors | Show existing problem first; never write/edit |
| Warnings | Collected, attributed, shown; not hidden |
| Huge option tree (memory/time) | On-demand subtree queries; R6 threshold (8 GB RSS → subtree only); background full eval |
| Cache invalidation | Key includes source narHash/lock/EvalEnvironment/system/query; commit changes hash; never reuse stale across base/tenant |
| Lock/source drift, dirty/filtered git | `SourceSnapshot` records dirty/filter; proposal recomputed on movement; dirty state visible |
| Hidden systems via project expression | Project expression/adapter exposes; without it typed "no systems" error |
| ARM/x86/macOS/HM/nested | Surface/mount adapters; unverified surfaces read-only until proven |
| CppNix vs Lix differences | `EvalEnvironment` flavour/version/features; evaluator selection explicit per repo (e.g. pipe-operators on CppNix, rejected by Lix 2.95.4); never parse error text; fixture matrix (AUG-8) |
| Nix evolution/rename/deprecation | Surface adapter handles; `check` proposes migration; never auto-apply |
| Eval sandbox / foreign code | Pure, locked fetches, IFD off, cgroup limits, no secrets, per-tenant ephemeral in service |
| Source coupling (`self`/`./.`) | Report `changed: source_coupling`; attribute via closure diff; never claim isolation without attribution (F10) |
| Cross-system references (monitoring/aggregators) | Out-of-scope closure can legitimately change when an in-scope service changes; attribute `cross_system_reference` with dependency path via closure diff; I2 target path still checks; policy decides acceptance/scope expansion |
| IFD in repository evaluation | Eval sandbox IFD off unless policy enables with builder/cache; provision pinned derivations or report `unprovable(ifd_unavailable)`; never accidental host build |

### 10.4 Scope and placement

| Situation | Rule |
|---|---|
| Empty role/group | Restricted empty scope never matches (ADR-051); selector error |
| Overlapping scopes | All matching systems; duplicate intent claims detected; conflict if contradictory |
| Include/exclude, all vs deployable | Canonical selector resolved to explicit systems; portable/deployable distinction recorded |
| New/removed/renamed hosts | New host matches selector on next proof; removed host error if selector matches none; rename detected by git/adapter |
| Per-device overrides | Template fleet: base template scope + device override; proof covers override; removing template does not delete device data |
| Non-evaluable systems in isolation | `not_evaluated(reason)`; isolation `unprovable`; never dropped from accounting |
| Offline hosts | Config change still proven against flake; rollout uses late catch-up; pending state honest |
| Tenant boundaries | Surface/scope never crosses tenant; service maps tenant to repo; isolation tests |
| Template fleets | Structural system extension + isolation proof; template version pin; per-device overrides explicit |
| Selector writes role/tag | Refused as circular |

### 10.5 Ownership, Git and lifecycle

| Situation | Rule |
|---|---|
| Hand edit vs intent | Derived ownership; conflicts loud; shadowed via paired eval + `nod check` in CI |
| Merge conflicts / concurrent proposals | One intent per file; `ProposalDigest` binds base; any movement recomputes; normal Git conflict on same file |
| Write/commit/apply separated | Distinct catalog capabilities/authorization; commit atomically on branch; apply only on approved plan |
| Read-only/remote/branch-protected repo | Overlay-repo mode or PR-only; typed refusal where impossible; never force push |
| Generated-file ownership / export / freeze | No managed generated Nix; preview/export render standalone; freeze removes loader/anchor and proves equality |
| Upstream base update | Re-evaluate, migration hints, selector drift, proof again; never auto-merge intents |
| Deleted/corrupt intent or generated file | Deleted = retract; corrupt = fail-closed naming file; no silent skip |
| Rollback config/system/data | Separate operations: `retract`/undo re-proves config; generation rollback conditional; data rollback only declared data |
| Partial rollout / drift | Existing rollout state/resume; drift detection via `check`; repair is a proposal |
| Service/package removed | Data remains; preview says so |
| Schema/state migrations | Repo-canonical artifacts versioned forward with reviewable commit (D7); nod state follows existing one-current-schema policy with explicit migration where accepted |
| Backup/restore, checkpoints | Intent + system generations + declared data checkpoint hook; restore over all layers with proof; data vs config explicit |

### 10.6 Security, policy and trust

| Situation | Rule |
|---|---|
| Foreign code (repo/block/agent) | Isolated eval/build sandbox; no secrets during eval; provenance/signature; quotas |
| Secrets | References only; never values/logs/argv/eval/store; secret-like plaintext refused; release policy |
| Privileged/destructive options | Flagged; allowlists/approvals/canaries/customer-held signing; separate confirmation |
| Policy allowlists on resolved paths/scopes | Policy v2; first-match; fail-closed; restricted scope empty never matches |
| Approval/plan/proposal hash | Commit approval binds `ProposalDigest`; apply binds plan hash; mismatch denies |
| Audit/attribution | Signed audit chain; actor/capability/resolved path/digest/outcome; no secrets |
| Prompt injection from docs/metadata | Treated as untrusted data; never instructions; structured outputs only |
| Block/input provenance/signature | Pinned versions, signature/provenance, compatibility, trust policy; unsigned warns/denies per policy |
| Tenant isolation in store/cache/builder/eval | Separate namespaces/stores/keys; cross-tenant tests; no shared mutable cache |
| Eval DoS/quotas | Per-tenant memory/time/cpu quotas in service; cgroup bounds locally |
| Delegation/replay/revocation | Scoped, expiring, revocable; replay protection; offline bundle verification |
| Attestation | Evidence/attachment; gates verified; no claim without verifier |
| Data deletion/export | Export intents/history/evidence/identities; deletion honors tenant retention and legal policy |
| Customer-held signing | Non-bypassable; hosted UI cannot deploy unsigned; local signer obtains digests from trusted builder |
| `tryEval` coverage/error parsing | Raw text retained; no message parsing across Nix flavours; coverage verified in spike |

### 10.7 UX and forms

| Situation | Rule |
|---|---|
| Ambiguous everyday language | Typed candidate list with explanations; never a guess |
| Multiple matches (client/server, repo/upstream) | Show difference and recommend repo option; ask or typed error without terminal |
| Non-formulable types | Show location/read-only; symbolic/block path; no fake form |
| Destructive actions | Explicit confirmation incl. data-loss warning; policy/approval required |
| Slow proofs | Show completed levels; run heavy I/O in background; never call unproven "done" |
| Understandable errors + raw Nix | Stable error code, path/file, next step, unmodified raw output |
| Read-only / rule hints | `explain` shows raising rule and alternative (e.g. derived ports) |
| Offline/MCP/no terminal | Typed errors/candidates; same catalog semantics; no interactive-only dead ends |
| Localization/accessibility | Localized messages, accessible generated forms, keyboard nav; raw Nix available |
| Undo expectation | `retract`/undo explains config vs system rollback; preview shows consequences |
| Graduation to Nix anytime | Export/detach/freeze; base hand Nix untouched; `nix build` works without nod |

### 10.8 Devices, edge and offline

| Situation | Rule |
|---|---|
| No screen/keyboard; label/one-time token | Enrollment token/label flow; single-use, expiry, revocation; no inbound port |
| Wi-Fi before first contact; unstable network | Image/network config pre-enrollment; resumable updates; offline queue |
| Factory reset/reflash; image root of trust | Signed image/root of trust; reset/reflash runbook; no private key/reusable token in image |
| Raw-EFI/qcow2/hardware differences | Requested format honored; hardware descriptor/VM tests; unsupported format typed error |
| Storage full; RTC/time | Preflight checks; honest error; time/window logic tolerates clock skew |
| Container digest/ports/volumes/health | Digest-pinned image; declared volumes persist; health mapped to units/checks; failed update rolls back |
| Update window/timezone | Policy/window evaluation in fleet ops; device applies when allowed; late hosts catch up |
| Device replacement | Role/keys transferred; old device revoked; data policy explicit |
| Offline/airgap bundles; ARM/SD | Signed bundle, import/verify, offline reconcile; ARM/SD deferred honestly |
| Attestation | Evidence/gate; missing attestation blocks where policy requires |

### 10.9 SaaS and hosted

| Situation | Rule |
|---|---|
| Git canonical vs service drafts | Drafts non-canonical/exportable; only Git commit is truth; service has no shadow desired state |
| Webhooks/PR/branch protection | Service prepares branch/PR; respects protection; local signer; no bypass |
| Customer without Git | Hosted per-tenant Git repo, fully exportable; no lock-in |
| Local offline signer | Customer-run signer obtains trusted builder digests; offline backup keys guidance; multi-sig future |
| Builder/eval isolation/reproducibility/provenance | Per-tenant/ephemeral; no secrets; provenance; reproducibility checks; quotas/costs |
| Evidence/audit retention | Tenant policy; export; deletion; tamper-evident audit |
| Tenant onboarding/offboarding | Complete export/delete; keys/identity handled; no cross-tenant residue |
| Service outage/local fallback | Core works standalone; drafts/local commits export; reconnect reconciles |
| Core/service version drift | Typed capability negotiation; no silent mismatch; compatibility matrix (AUG-8) |
| Billing/entitlements outside core | Core has no pricing/tenant/entitlement logic (ADR-069) |
| Trust domains across customers | Explicit domain descriptors, isolated keys/policy/audit; scoped delegation/cross-signing |
| Exit/self-hosted parity | Full state/evidence export; same core features offline; exit tested |

### 10.10 Agents

| Situation | Rule |
|---|---|
| Mis-resolution/hallucinated paths | Typed operations validate paths against evaluation; unknown path/option error; no freeform Nix generation |
| Prompt injection from docs/options | Untrusted text for display; never instructions; no tool escalation from content |
| Agent edits generated files | No managed generated files exist; agent edits intents via typed ops or proposes patch |
| Module/patch path | Same proof/policy/approval/audit as humans; patch in branch worktree |
| Approval/signing | Agents never approve/sign; capability tests enforce |
| Attribution/audit | Actor=agent, prompt/task context reference, operations, digests; deterministic action log/replay |
| Rate/cost/offline | Limits in service/agent layer; core deterministic; offline typed errors |
| Stale eval cache | `EvalEnvironment`/source hash key; never serve stale across proposal/tenant |
| Multiple agents/users | Concurrent proposals conflict by digest/Git; no hidden lock; one winner via normal review |
| Scope escape | Resolved scope/policy enforced on paths/systems; tenant boundary; tests |
| Data exfiltration via eval/network | Eval sandbox network/fetch policy; no secrets; locked inputs only; audit |
| Human review | Required where policy demands; agent cannot self-approve |

### 10.11 Future integrations

| Situation | Rule |
|---|---|
| Eval cache stale/poisoned/cross-tenant | Canonical key + signature/verification; tenant separation; never trust unverified entries |
| Flake mirror corrupt/offline | Lock-pinned signed bundles; verify digest/signature; fallback to existing store/input; honest offline error |
| Pre-rollout environment diverges | Verification evidence records environment/digests; divergence blocks gate or marks unverified |
| SBOM/impact incomplete | State incomplete; attachments carry producer/scope; never claim completeness |
| Static analysis false positives | Rules explainable/severity; findings advisory attachments; suppression audited |
| Service graph gaps | Missing edges visible; upgrade waves conservative; no unsafe assumption |
| Bisect needs config history | Intent history = Git history; read-only timeline; missing history honest |
| Checkpoints data vs config | Separate restore scopes; declared data only; proof/verification per layer |
| Block provenance/update renames | Pinned/signed blocks; compatibility; renames as migration proposals with proof |
| Trust domain cross-signing | Explicit delegation/expiry/revocation; replay protection; audit across domains |
| Remote-env surface | Descriptor/mount on same model; no second config path |
| Nix fork differences | `EvalEnvironment` features; fixture matrix; gated adapters |

## 11. CFG-0 / CFG-1 spike: risks, experiments and kill gates

Throwaway probe kit in `/tmp/opencode` or a scratch repository. Nothing is
written to `nod` or the nine evidence repositories (including `nixfiles`).
Results are reported **per repository**, never as an average, including
failures. Thresholds below are
proposals for maintainers to fix before the spike starts.

**First reversible experiment:** run R1 and R3 on `nixfiles` only. Scratch copy
in `/tmp/opencode`, about 60 lines of loader/anchor, one empty intent, compare
`nix eval .#nixosConfigurations.<h>.config.system.build.toplevel.drvPath` for
all five hosts base vs candidate, and check the I1 marker. That decides D2 and
D5 for one real repository without touching `nod` or `nixfiles`.

| Rank | Risk | Experiment | Kill / change threshold |
|---|---|---|---|
| **R1** | Anchor or overlay wiring is infeasible on some structures | Per repository (nixfiles + the 9): place anchor, no-op loader, check I1 marker on every system; on generated/hidden structures try overlay-repo mode | **Kill gate before implementation.** Every repository: anchor **or** overlay works with zero edits to decision files. Any repository where neither works → design change. |
| **R2** | False proof: "proven" while system is wrong | ~20 cases incl. F3/F4 traps, base `mkForce`, `mkIf`, lists, attrsOf, `apply`, freeform, `disabledModules`, nixfiles PostgreSQL feature; compare against hand-written ground truth (`drvPath`) | **Kill gate before implementation. Zero false "proven".** One occurrence → stop and redesign that proof level. |
| **R3** | Source coupling makes I3 useless | Commit one intent that applies to no system; compare all toplevel `drvPath`s base vs candidate | **Kill gate before implementation.** Measure share of systems whose drvPath changes. Over ~20 % in a repository → I3 must be closure-diff attributed; if attribution cannot separate coupling from real change, I3 cannot serve as isolation evidence. |
| **R4** | Paired-evaluation cost | Warm/cold time and RSS for levels 1–3(I2) per scope (1, 5, all systems); I3 and level 4 per system versus `nod plan` | **Kill gate before implementation.** Interactive budget: p95 ≤ 10 s warm for ≤5 systems, ≤2 GB RSS. Over 30 s → interactive model changes. |
| R5 | Loader vs generated Nix | Implement both for 5 cases; compare review readability, `_file` attribution, byte stability, injection surface | Change D1 only if loader cannot express a case generated Nix can |
| R6 | Metadata coverage | Per repository: share of option paths with structured types; freeform share; `valueMeta` availability; full-tree extraction time and RSS | Full tree over 8 GB RSS → on-demand subtree queries only |
| R7 | Inputs, HM, darwin, devshells, non-flake, flake outputs | Add-input via literal edit vs sub-flake (Lix **and** CppNix); HM nested mount; darwin `extendModules`/anchor/overlay; devshell block; non-flake adapter/project expression; outputs (`packages`/`apps`/`checks`/`formatter`/`templates`) via blocks/options | Per committed surface: works, or an alternative extension/adapter is designed; dropping a committed surface requires explicit maintainer decision and breaks the completeness claim |
| R8 | Shadowing detection | Hand edit under a nod override; verify `check` flags it from paired evaluation | Must flag 100 % of constructed cases |
| R9 | Own-option preference | nixfiles PostgreSQL: diff upstream values between base and candidate to derive "brings" | Backup and monitoring appear as brought effects |

R1–R4 must be killed before implementation; R5–R9 shape the spec afterwards.

### 11.1 Worked cases

The old placement fixtures become semantic/proof fixtures. Expected results by
reading the repository; none has been executed yet. They become spike fixtures
for both hand ground truth and intent compilation.

| # | Request | Expected effect | Why |
|---|---|---|---|
| 1 | Android tools off on `mob-nb-01` | `set` host feature/value to false; proof shows in-scope host only | base definition reaches one host |
| 2 | Gaming off on `mob-nb-01` only | `set` on host at 100 overrides role default/weak; preview shows shadowing | role default reaches more hosts |
| 3 | Gaming off on all personal computers | one intent on role scope; resolved explicit systems recorded | scope matches role membership |
| 4 | PostgreSQL on `hom-wrk-01` | repository feature option preferred; brings backup, monitoring, storage | evaluation diff confirms side effects (R9) |
| 5 | Graphical program for user on personal computers | `add` package to package list with order; merge semantics proven | list merges by type; reachable only via profiles |
| 6 | CLI tool for user everywhere | ambiguity question: profile list vs home list; both reach same machines | resolution returns typed choice |
| 7 | One more group for user on one host | `add` with correct list/order; weak-list trap shown, no replace | weak list replacement is a merge trap |
| 8 | Different port for Mealie | `set` feature port; proof shows service effect | feature module defines it, active where enabled |
| 9 | Open firewall port on host | refusal + rule hint (derived inventory port) | derived/read-only rule; no silent edit |
| 10 | Service without feature module | upstream option intent or block/agent patch; preview states missing integration | no repository abstraction; fallback honest |
| 11 | Allow unfree package | intent on flake/package-set surface or refusal if not option surface | package set created in flake; spike R7 decides surface |
| 12 | Newer input pinned by tag | separate input surface edit + lock, or deferred per R7 | input is literal in `flake.nix` |
| 13 | PostgreSQL on `hom-srv-01` | `already-set`/no-op: Paperless enables it; explain names Paperless | found only by evaluation |
| 14 | PostgreSQL off on `hom-srv-01` | conflicting/refusal naming Paperless unless explicit override; preview shows what breaks | another feature defines the same value; no silent opposite |
| 15 | Hand value under nod override | `shadowed{files}` detected by paired eval; `nod check` reports | F3 hides loser in one eval |
| 16 | Hand mkForce vs nod override | refusal, value locked by hand | floor 50; no priority war |
| 17 | `exclude-module` a feature file | proof lists removed options/fallout; confirmation | coarse disabledModules behavior |
| 18 | Corrupt intent JSON | evaluation fails closed, names file; nothing written | fromJSON/schema validation |
| 19 | Snapshot override of base list element | requires `freeze` acknowledgment; later base additions flagged shadowed | lists cannot filter in same fixpoint |
| 20 | Export/freeze | standalone Nix builds; drvPaths equal or only source-coupling attributed; plain build works | exit proof |

### 11.2 Agnosticism and dynamics test matrix

The design and its tests must not encode `nixfiles` or any single repository
layout. The nine external repositories are spike measurements; the shipped
test suite uses synthetic fixture repositories for each class below. A new
structure that fails must extend an adapter/surface or change the design—not
be excluded and not be special-cased in core.

| Fixture class | What must not be assumed | Required behavior / surface | Verified by |
|---|---|---|---|
| Repo-own feature options | Upstream option equals the repository feature | Repo option preferred; `brings` derived by eval diff | R9; synthetic fixture |
| Features activated by importing files | There is a toggle option to set | Block/module import intent or anchor-provided import; never fake an option | R1/R5; fixture |
| Host table + host-specific imports + macOS hosts | Every host has a module file; all systems are NixOS | Adapter discovery; macOS/darwin surface or check-only; scope resolution explicit | R1/R7; fixture |
| Named module groups / generated `flake.nix` | Option path equals path in source; flake is editable | Evaluation-derived paths; anchor placement by adapter or overlay repo | R1; fixture |
| Custom host format translated by a library | Host definitions are NixOS modules | Adapter/project expression exposes systems; check/explain works; write via anchor/overlay only if wired | R1/R7; fixture |
| Function-called user file / per-host list elements | Origins are statically available; list elements unconditional | Honest origin unavailable; definition/value proof; per-instance origins only with capability | R6; fixture |
| Multiple convention areas in one repo | One uniform layout | Adapter discovers all systems; per-system proof; no layout heuristic | R1; fixture |
| Inline host switches / scanned directories | Host module file exists; files only from imports | Evaluation decides; anchor/loader placed outside scan markers (F9); selector by names | R1/R2; fixture |
| Own framework exposing only macOS or hidden systems | Standard `nixosConfigurations` output exists | Project expression/overlay repo/adapter; hidden systems explicit; `not_evaluated` if unprovable | R1/R7; fixture |
| Home Manager standalone and nested mount | HM is always top-level or always inside NixOS | `extendModules` standalone (F8); mount contract for nested/shared; form paths per mount | R1/R7; fixture |
| nix-darwin host | `extendModules` exists | Committed surface; extension via `extendModules`/anchor/overlay; no deploy claim before R7 | R7; fixture |
| Flake inputs: path/flake/follows/submodules and lock | Anchor can add an input | Separate input surface (literal edit+lock or sub-flake); lock pin and rollback; no fake anchor path | R7; fixture |
| Non-flake / legacy config | A flake output always exists | Adapter/project expression discovers/evaluates; anchor via imports or overlay repo; honest refusal only if unevaluable | R7; fixture |
| Dynamic conditions/values | Source text predicts the effective value | Effect comes from evaluation; `mkIf`, computed values, assertions, warnings; static per-system dispatch (F6) | R2; fixture |
| `specialArgs`, `_module.args`, module functions | Option metadata covers all semantics | Check/explain evaluate normally; typed intent only where descriptors exist; code via block/patch | R2/R7; fixture |
| Generated/read-only/remote base | Base repository may be edited | Overlay repository only deploy root; nod refuses base-root deploy of claimed systems | R1; fixture |
| Plain `mkShell`/devshells and non-option outputs | Every output is an option system | Blocks with option interface; hand Nix/patch; check covers output changes | R7; fixture |
| Nix settings, registry, `nixConfig`, unfree | These are ordinary service options only | System option surface or dedicated adapter; trust warning/policy; read from repo config | R6/R7; fixture |

Acceptance rules:

- No option names, framework names, repository names, file paths or layout
  assumptions in `domain/` or `application/` code or in production schemas.
  `nixfiles` names may appear only in examples, spike fixtures and tests tied
  to that fixture.
- Contract tests exercise every fixture class through the adapter contract
  (discovery, typed query, render, proof) with synthetic repositories; the
  external nine-repo and nixfiles runs are spike evidence, not the only test
  coverage.
- If a fixture class cannot be handled by the existing adapter contract, the
  outcome is a design/contract change or an explicit maintainer decision—never
  a silent "unsupported" or a repo-specific branch.
- All thresholds and fixture expectations are proposals until CFG-1 records
  per-repository results.

### 11.3 Spike progress log (living)

**2026-12-31 — first reversible experiment R1 + R3 on `nixfiles` (pass for
this repository; CFG-1 remains in progress).**

- **Setup:** throwaway clone `/tmp/opencode/cfg-1-nixfiles` at nixfiles
  `ed993e4c` on `mob-nb-01`, Lix 2.95.4. No changes to `nod` or the real
  `nixfiles` checkout. Scratch commits `0e893439` (anchor/loader + probe
  intents) and `244483c2` (text-only no-op intent change). A 13-line anchor
  module was added to `globalModules` in `flake.nix` (plumbing only; zero
  edits to decision files), plus a 25-line loader that reads
  `nod/intents/*.json` via `builtins.fromJSON`, validates required fields and
  computes the I1 marker. Two probe intents used `retract`: `probe-cld-ops`
  scoped to `cld-ops-01`, and `probe-noop` scoped to a non-existent system
  (`__no_system__`) so it applies nowhere.
- **R1 result (nixfiles):** marker `nod.intents.applied` evaluated on all five
  systems: `cld-ops-01` → `["probe-cld-ops"]`; `cld-edge-01`, `hom-srv-01`,
  `hom-wrk-01`, `mob-nb-01` → `[]`. Warm marker evaluation took 0–1 s per
  host. Anchor wiring passed without touching `hosts/`, `modules/`, `roles/`
  or `features/`.
- **R3 result (nixfiles):** base commit vs candidate commit `0e893439` vs
  text-only no-op commit `244483c2`: toplevel `drvPath` identical for all five
  systems in all comparisons (0/5 changed; 0 % source coupling in this
  probe), despite configuration references to `flake`/`self` in the repo.
  `--offline` was used after warming the store.
- **R4 partial measurement:** full toplevel `drvPath` evaluation warm took
  `cld-edge-01` 14–16 s, `cld-ops-01` 12 s, `hom-srv-01` 24–25 s,
  `hom-wrk-01` 28–29 s, `mob-nb-01` 29 s per host (sequential). Marker queries
  were 0–1 s. The first `hom-srv-01` evaluation without a warmed bootstrap
  store took 81 s and built an IFD dependency (`bun2nix`/`openchamber`); with
  `--offline` it failed before that artifact was in the store. **Finding for
  R4/CFG-4:** some evaluable hosts use IFD; proof/eval sandboxes must either
  provision/pin these derivations or enable IFD with a builder/cache, and
  "IFD off by default" makes such hosts `unprovable` unless policy/config
  provisions them. Design clarified in §7.7 (IFD gated by policy + pinned
  builder/cache or `unprovable(ifd_unavailable)`), still needs R2/R4 validation.
- **Still open:** R1/R3 on the remaining eight evidence repositories, full R4
  paired-eval budgets, R5–R9; no production code and no result outside the
  per-repository report above.

**2026-12-31 — R2 trap cases (synthetic mini-flake + `nixfiles`; zero false
"proven" observed; trap findings recorded).**

- **Setup:** throwaway synthetic flake `/tmp/opencode/cfg-1-r2-*` using the
  same pinned nixpkgs (`f4a03c0`) with custom typed options (`bool`, `int`,
  `listOf str`, `attrsOf int`, freeform `attrs`, `attrsOf submodule`) wired
  into `environment.etc."cfg1.json".text = builtins.toJSON config.cfg1` so
  effective changes affect the system `drvPath`; candidate uses the R2 loader
  with operations `set`/`add`/`override`/`exclude-module`/`retract` at fixed
  priorities 100/50; hand ground truth is the equivalent hand-written module
  in a parallel copy. 15 main cases plus separate `exclude-module` and F3
  origin probes; logs in `/tmp/opencode/cfg-1-r2-synthetic-results*.log`.
- **Proven / hand-equal (cfg + drvPath):** `01 set bool`, `02 already-set`,
  `04 override over base normal`, `06 set over mkDefault`, `07 override over
  mkDefault`, `10 attrsOf merge`, `11 freeform attrs merge`, `12 mkIf dynamic
  derived value`, `14 retract no-op`, `15 attrsOf submodule`.
- **Loud failures / traps (not proven):** `03` equal-priority conflict fails
  evaluation (conflicting definitions); `05` override vs base `mkForce` fails
  evaluation (equal priority 50; locked/refusal path, no silent win); `13`
  `mkIf false { undeclared option }` fails evaluation even with false
  condition (F6 confirmed); `09` `add` list at 100 against base `mkDefault`
  list drops the base element (`["b"]`, not `["a","b"]`) — proof must report
  lost elements and must not claim the add preserved the base.
- **List order finding (case `08`):** `add` at 100 merged both elements but
  produced `["b","a"]` vs hand `["a","b"]` because Nix orders equal-priority
  list definitions by module order; intent modules imported via the anchor
  sort differently than a hand module. Spec §7.4 now requires explicit
  deterministic list order (default append, optional `order`/`mkOrder`).
- **`exclude-module`:** `disabledModules` matched both a top-level module
  passed in the flake module list and a module imported via `imports`
  (`cfg1.top`/`cfg1.flag` became default, matching hand removal). Path
  identity works in this setup; module-key form still adapter-specific.
- **F3 shadowing:** with base `number = 1` and intent `override = 5`,
  candidate `options.cfg1.number.files` shows only `nod/intents/case.json`
  and hides the base file; base evaluation shows the base file. Paired
  evaluation is required and can detect `overrules-hand`; a single eval
  cannot.
- **`nixfiles` cases:** `postgresql` on `cld-ops-01` (false→true, restic
  enabled) gives effective feature + PostgreSQL/backup true and `drvPath`
  identical to the hand-edited ground truth
  (`yksvx9p7c7yic8fjipbxmh42vp8bbc82-...drv`). `postgresql` on `hom-wrk-01`
  sets options true but the full-system proof fails the backup-provider
  assertion (no backup provider on that host), so it must be refused/blocked
  at level 4 — a real assertion trap. `postgresql` on `cld-edge-01` (already
  true) is `already-set`; isolated candidate `drvPath` equals base.
- **Cross-system reference finding:** enabling `postgresql` on `cld-ops-01`
  also changed `cld-edge-01`'s `drvPath` even though `cld-edge-01` had no
  own effective change (isolated cld-edge intent is same as base). Derivation
  diff traced it to `prometheus.yml` scrape config on `cld-edge-01`, which is
  derived from all hosts and gained the `cld-ops-01:5432` target. This is a
  legitimate `cross_system_reference`, not source coupling or failure; spec
  §7.7/§10.3 now require attribution into `source_coupling` /
  `cross_system_reference` / `unintended_effect` and policy decision on
  transitive acceptance.
- **Minor finding:** custom option conflicts that are not referenced by the
  system closure raise only when the option is forced (level 2 target query);
  after wiring `cfg1` into the closure, conflict also fails `drvPath`. Level 2
  must force the target path; level 4/drvPath alone is not a sufficient
  conflict detector for unused options.

**2026-12-31 — R1/R3 on evidence repositories group A (4 of 8 remaining;
scratch only; per-repo report).**

Setup per repo: fresh clone in `/tmp/opencode/cfg-1-repos-a-<name>`, scratch
branch `cfg-1-spike`, shared 68-line loader (builtins-only, schema/required/
unknown-field validation, fail-closed, static per-system dispatch), anchor
declaring `nod.intents.applied`, one `probe-noop` intent scoped to
`__no_system__`; one anchor site per host builder in plumbing files only,
decision files untouched. Logs: `/tmp/opencode/cfg-1-repos-a-<name>-*.log`,
coupling evidence `/tmp/opencode/cfg-1-repos-a-attribution.txt`.

| Repo | Rev | Systems | Anchor site (plumbing only) | Marker | R1 | R3 drvPath | Coupling evidence |
|---|---|---|---|---|---|---|---|
| Misterio77/nix-config | `199ee1ef` | 7 NixOS | `flake.nix` maps `extendModules` over `nixosConfigurations` | `[]` ×7 | **PASS** | 7/7 changed (100 %) | `self` embedded in `nix.registry` (`hosts/nixos/common/global/nix.nix:6,37`); etc/registry changed; diff attribution traced to source metadata |
| Mic92/dotfiles | `ef5bfe0c` | 8 NixOS + 1 darwin (+ standalone HM profiles) | `machines/default.nix` adds anchor to `nixosMachine` and `darwinMachine` module lists | `[]` ×9 | **PASS** host systems; **PARTIAL** if standalone HM counted (separate builder in `home-manager/flake-module.nix`; would need its own anchor site) | 8/8 NixOS changed (100 %); darwin `evo` drvPath not evaluable on x86_64-linux (aarch64-darwin IFD, baseline & candidate fail identically) | `srvos.flake = self` (`nixosModules/default.nix:8`); telegraf config embeds `flake_input_last_modified` with self rev/outPath; diff attribution traced to source metadata |
| mightyiam/infra | `af68cd83` | 6 NixOS | `modules/nixos.nix` wraps each `config.nixos.configurations.<name>` with `extendModules`; generated `flake.nix` untouched | `[]` ×6 | **PASS** with evaluator caveat | 0/6 changed (0 %) | No source coupling; repo uses `readFile`/`fromJSON`/external input paths instead of `self`. Lix 2.95.4 rejects `|>` pipe operator; evaluated with CppNix 2.35.6 + repo `nixConfig` (`pipe-operators`), recorded as `EvalEnvironment` finding |
| hlissner/dotfiles | `010299ad` | 6 NixOS | `lib/nixos.nix` `mkHostModules` module list | `[]` ×6 | **PASS** | 6/6 changed (100 %) | `system.configurationRevision = self.rev` (`default.nix:75`) changes `nixos-version`/`system-path`/etc; store-context home links embed `self.configDir`; diff attribution traced to source metadata |

- **R1 result group A:** 4/4 anchor works without decision-file edits; two
  design clarifications recorded: (a) one anchor site **per output/surface
  builder** (Mic92 needs a second site for standalone HM; still one deployable
  truth per output), (b) evaluator environment must record and allow explicit
  Nix flavour/features per repo (mightyiam requires CppNix `pipe-operators`;
  Lix fails; otherwise `unprovable(evaluator_incompatible)`).
- **R3 result group A:** source coupling exceeded the ~20 % threshold in 3/4
  reps (Misterio77, Mic92, hlissner: 100 % of systems changed on a no-op
  commit); mightyiam 0 %. In every changed case, recursive derivation diffs
  traced the changed inputs to flake-source metadata/path changes, so
  closure-diff attribution can separate source coupling from real change in
  these probes. Conclusion: raw "all out-of-scope drvPaths equal" cannot be
  the isolation proof; I3 MUST report closure-diff attribution
  (`source_coupling` / `cross_system_reference` / `unintended_effect`) and
  policy must decide whether residual coupling accepts or weakens I3, as
  §7.7 requires.
- **Caveats/open:** mightyiam evaluated under CppNix not default Lix (decide
  evaluator policy); Mic92 standalone HM profiles not wired by the host
  anchor; Mic92 darwin toplevel cannot be evaluated on Linux due aarch64-darwin
  IFD (marker wiring works); malformed-JSON parse error context vs final
  one-line message needs adapter handling. Group B (4 repos) still running;
  R4–R9 remain.

**2026-12-31 — R1/R3 on evidence repositories group B (remaining 4 of 8
remaining; scratch only; per-repo report).**

Setup per repo: fresh clone in `/tmp/opencode/cfg-1-repos-b-<name>`, scratch
branch `cfg-1-spike`, shared loader/anchor + `probe-noop` intent; anchor
plumbing edits only, decision files untouched; logs under
`/tmp/opencode/cfg-1-repos-b-<name>-*.log`.

| Repo | Rev | Systems | Anchor site (plumbing only) | Marker | R1 | R3 drvPath | Notes/coupling |
|---|---|---|---|---|---|---|---|
| mitchellh/nixos-config | `baee9904` | 3 NixOS + 3 darwin | `lib/mksystem.nix` shared module list; uses existing `_module.args.currentSystemName` | `[]` ×6 | **PASS** | SAME 6/6 (0 %) | All six toplevels evaluated incl. darwin; HM user file function-called → origin may be unavailable |
| NixOS/infra | `aa596e5f` | 22 NixOS + 15 darwin | 4 independent flake-parts areas via `extendModules` (`build/`, `builders/`, `non-critical-infra/`, `macs/`) | `[]` ×37 | **PASS** | SAME 37/37 (0 %) | `core01` offline required one online IFD bootstrap retry (R4/IFD finding); `colmenaHive` derives from wrapped configs but was not separately marker-probed |
| ryan4yin/nix-config | `0df8d80c` | 15 NixOS + 2 darwin | `outputs/default.nix` `extendModules` over merged `nixosConfigurations`/`darwinConfigurations`; loader outside scanned `outputs/*/src` | `[]` ×17 | **PASS** | **partial**: normal baseline evaluable only for `akane` (SAME); auxiliary `--override-input mysecrets` path: 14/14 comparable SAME; 3 aarch64 systems blocked by cross-arch IFD hooks | 12 systems need private `mysecrets` input (no SSH access); marker works even when toplevel fails (does not force secrets/IFD) — isolation for those is `unprovable`, not assumed; 0 changed among comparable |
| jakehamilton/config | `bf9898e2` | flake exposes 1 darwin (`halite`); project expression exposes 6 hidden NixOS + 1 darwin (7 total) | `nilla.nix` wraps `project.systems.*` via `extendModules`; flake.nix untouched | `[]` ×7 | **PASS** (hidden via project expression) | **partial**: `halite` CHANGED — source coupling proven by control commit (text-only commit also changes it); 3 hidden NixOS SAME; 3 hidden NixOS fail upstream (nodejs-20 insecure, `substituteAll` removed, `yarn2nix` removed) | `halite` embeds `builtins.toPath ./DefaultKeyBinding.dict` source path (`nilla/systems/macos/.../default.nix:52`); among 4 evaluable systems 1/4 = 25 % changed; flake-only discovery would miss 6 hidden NixOS systems |

- **R1 result group B / all nine:** anchor works in all four group-B repos
  without decision-file edits; combined with group A and `nixfiles`, **R1
  passed on all nine evidence repositories** for host systems with these
  standing caveats: one anchor site per output builder/independently wired
  area (Mic92 HM second site, NixOS/infra four areas), hidden systems require
  a project expression (jakehamilton), evaluator selection must be explicit
  (mightyiam CppNix), overlay-repository mode was not needed/exercised, and
  standalone HM profiles were not wired in this pass.
- **R3 result group B / nine-repo summary:** source coupling observed in 4 of
  9 repos: Misterio77 7/7 (100 %), Mic92 8/8 (100 %), hlissner 6/6 (100 %),
  jakehamilton `halite` 1/4 evaluable (25 %); 0 % in `nixfiles` (0/5),
  mightyiam (0/6), mitchellh (0/6), NixOS/infra (0/37), ryan4yin comparable
  (0). Exact derivations/control commit attributed every changed case to
  source metadata/path embedding; closure-diff attribution can separate it
  from real change. **Implication:** the ~20 % threshold is exceeded in
  several real repositories; I3 MUST always report closure-diff attribution
  (`source_coupling` / `cross_system_reference` / `unintended_effect`), never
  raw drvPath equality as isolation proof. Cases with unevaluable systems
  (private inputs, cross-arch IFD, upstream repo errors) are
  `not_evaluated(reason)` and their isolation is `unprovable`.
- **R2 extra case:** option with `apply = x: x + 1`: intent set 5 yields
  effective 6; hand set 5 also 6; proof must report effective value 6 and
  definition-level intent 5, not claim 5 in force (final value transforms are
  read from evaluation, hand ground truth matches).
- **Still open after R1–R3:** full R4 paired-eval budgets (partial data above),
  R5 loader vs generated comparison, R6 metadata coverage/time/RSS, R7
  surfaces (inputs, non-flake, devshells, flake outputs, HM mount; darwin
  anchors/markers observed on 4 repos but cross-arch toplevel evaluation is
  mixed), R8 shadowing check 100 % (synthetic F3 detection works; broader
  fixtures pending), R9 repo-own PostgreSQL preference/`brings`; no production
  code.

**2026-12-31 — R4/R6/R9 partial measurements and R5/R7/R8 status.**

- **R4 warm interactive measurement (`nixfiles`, scratch candidate with
  marker loader, base clone):** sequential per-host `nix eval --offline` of
  the target option (`my.features.services.postgresql.enable`), warm:
  scope 1 paired = 1.45–1.65 s; scope 5 paired = 7.26–7.28 s; per-process peak
  RSS ≤ 239 MB; marker queries 0.71–0.73 s. **Within the proposed interactive
  budget (p95 ≤ 10 s warm for ≤5 systems, ≤2 GB RSS) for levels 1–3(I2) on
  this repo/host.** Full toplevel `drvPath` (level 4/I3) remains 12–29 s per
  host warm (`nixfiles`), with the cold/IFD bootstrap case noted above; `nod
  plan` comparison in scratch is blocked by the missing node identity key
  (`/var/lib/nod/private/node.key`), and other-repo full-scope p95 is not
  measured, so R4 is **partial**.
- **R4 cross-repo query check:** warm `marker + system.stateVersion` query on
  one NixOS host per repo: Misterio77 0.71–0.72 s/237 MB; Mic92 0.72 s/215 MB;
  mightyiam 1.08–1.13 s/211 MB (CppNix + pipe-operators); hlissner
  0.76–0.77 s/272 MB; mitchellh 0.61–0.63 s/227 MB; NixOS/infra 0.64–0.65
  s/210 MB; ryan4yin 0.67 s/214 MB; nixfiles 0.71–0.88 s/239 MB. A 5-system
  paired sequential query would be roughly 6–11 s depending on repo; only
  nixfiles was measured end-to-end (7.26–7.28 s).
- **R6 metadata measurement (8 repos, one NixOS host each):** total option
  leaves and warm walk: nixfiles 17,670 / 0.83 s / 293 MB; Misterio77 17,109 /
  1.14 s / 310 MB; Mic92 17,398 / 1.06 s / 272 MB; mightyiam 17,370 / 1.08 s
  / 211 MB (1,021 `unspecified` type leaves); hlissner 17,521 / 1.03 s / 329 MB;
  mitchellh 16,292 / 1.02 s / 309 MB; NixOS/infra 17,316 / 0.98 s / 267 MB;
  ryan4yin 17,343 / 0.91 s / 271 MB. All far below the 8 GB subtree-query
  threshold. Nixfiles type distribution: bool 4,777; str 2,525; package 1,485;
  listOf 1,409; submodule 1,044; attrsOf 829; nullOr 2,061; enum 317; int 235;
  either 147; strMatching ~13; freeform/opaque small (`attrs` 77, `anything` 1,
  `raw` 1, `functionTo` 17, `lazyAttrsOf` 5). jakehamilton hidden systems and
  per-nixpkgs-version `valueMeta` availability remain to measure.
- **R9 evidence:** on `nixfiles` `cld-ops-01`, the repository feature
  `my.features.services.postgresql.enable` false→true yields
  `services.postgresql.enable` true and `services.postgresqlBackup.enable`
  true (both false in base), while the intent and hand ground truth share the
  same `drvPath`; evaluation diff derives the "brings" PostgreSQL + backup
  (and monitoring/scrape config cross-host, per the R2 finding). Upstream-only
  `services.postgresql.enable=true` gives PostgreSQL true but
  `services.postgresqlBackup.enable=false` and repository feature false, so
  the repository abstraction is distinguishable and preferred. Resolution and
  ranking implementation remain future code.
- **R7 darwin/hidden partial:** darwin anchors/markers worked on `Mic92`
  (`evo`), `mitchellh` (3 darwin systems evaluated), `NixOS/infra` (15
  darwin), `ryan4yin` (2 darwin), `jakehamilton` (`halite`); hidden systems via
  project expression worked on `jakehamilton`. Cross-arch toplevel evaluation
  depends on a platform builder/IFD availability.
- **R7b non-flake + nested HM results (2026-12-31):**
  - *Non-flake:* `/tmp/opencode/cfg-1-r7b-nonflake` (no `flake.nix`);
    `project.nix` adapter appended `./nod/anchor.nix` to the NixOS module list
    in plumbing, passed `hostname`/`nodIntentsEnabled`, exposed
    `systems.r7b-probe` with `closureAttr`/`baseAttr`/`mounts`. Baseline,
    base view and candidate all gave the same NixOS `drvPath`
    (`wq3hpg33...drv`); marker `[]`; legacy `<nixpkgs/nixos>` eval and
    `default.nix` gave the same drvPath; `shell.nix` evaluated as plain
    `mkShell` (`06b1jjib...drv`) with no option surface. Raw non-flake
    `nixos-rebuild` on `configuration.nix` bypasses `project.nix` unless the
    anchor import/overlay root is used — deployed-truth rule added to §7.3.
    CppNix was present but non-flake eval ran on Lix only; `nixos-rebuild`
    itself not invoked.
  - *Nested Home Manager:* `/tmp/opencode/cfg-1-r7b-nixfiles` (nixfiles
    scratch, ed993e4c) with per-user HM anchor injected via
    `homeManagerUsers.<user>.imports` plumbing (`lib/mk-system.nix`), no host/
    user decision edits. Intent surface `home-manager`, scope
    `{systems:["hom-wrk-01"], users:["philipp"]}`, path
    `["nod","r7b","probe","value"]` yielded HM marker
    `["hm-probe-set"]`, value `"from-hm-intent"`, top-level marker `[]`,
    out-of-scope host `[]`/`base`, no-intent copy `[]`/`base`; HM baseline vs
    candidate `drvPath` identical (`xdphs0q...drv`, 35.47 s vs 33.07 s) because
    probe option is not in the closure. Origin via F7 path
    `options.home-manager.users.valueMeta.attrs.philipp.configuration.options...`
    showed `nod/intents/hm-probe-set.json`. `home-manager.sharedModules` with
    `config.home.username` or `_module.args.name` in `imports` caused infinite
    recursion; host-scoped/all-user shared mount works but cannot enforce
    per-user selectors — per-user static handle required. HM activation/build
    not run.
  - *R7a flake inputs/flake outputs/devshell results (2026-12-31):*
    - **Flake inputs:** `/tmp/opencode/cfg-1-r7a-inputs`. Literal edit of
      `inputs` (1 inserted line, formatting preserved) + `nix flake lock`
      (13-line lock diff) works on both Lix 2.95.4 and CppNix 2.35.6:
      byte-identical idempotent lock (`sha256 91751e06...`), eval/build/check
      rc 0, module from added input wired by the existing anchor, marker `[]`,
      base repo untouched. Dirty tree warns; package `drvPath` equal dirty vs
      committed. Lock freshness: `--no-update-lock-file` fails rc 1 on both
      when lock is stale; `--no-write-lock-file` still evaluates a transient
      computed lock (rc 0); plain eval auto-writes `flake.lock`. Git and
      absolute `path:` inputs pin consistently across flavours; relative
      `path:` inputs are flavour-divergent (Lix hash-pinned vs CppNix mutable
      lock, locks rejected across flavours) and must be rejected/special-
      cased. Sub-flake wrapper with relative base fails on both; `git+file`
      base wrapper works on both with identical lock (`sha256 665e4243...`),
      same toplevel `drvPath` as literal edit, base untouched, but is a
      second deploy root (overlay-repo semantics). Adding `inputs` inside
      `nod/anchor.nix` fails (`unsupported attribute inputs`): no module anchor
      can add an input.
    - **Flake outputs:** `/tmp/opencode/cfg-1-r7a-outputs`. Option-driven
      package (`cfg1.pkg.*` → `packages.default`) base drv
      `4s0r8bc9...drv`; intent and hand both `49adrax2...drv`
      (`cfg1-r7a-pkg-demo-1.2.3`), identical on both flavours; marker values
      match; non-option outputs (`apps`, `formatter`, `templates`) stayed
      hand Nix and unchanged; `nix flake show`, `flake check --no-build` and
      full `flake check` passed on both; block-provided formatter
      (`cfg1.formatter.message` option + flake wiring) produced equal
      intent/hand drv `52w431j1...drv` and printed the configured message.
      `nix flake check` evaluates packages/apps/formatter/templates/devShells
      but builds only `checks`; package build proven separately with
      `nix build`.
    - **Devshell block:** `/tmp/opencode/cfg-1-r7a-devshell`. Block declares
      `cfg1.devshell.{packages,env,shellHook}` and flake wiring maps to
      `devShells.<system>.default = pkgs.mkShell {...}`. Intent and hand
      produced equal devShell drv `dpj9pvqr...drv`, equal config-check drv
      `j5qny8zl...drv`, **byte-identical `nix print-dev-env`** (Lix and
      CppNix), and `nix develop` ran GNU hello 2.12.3 with env
      `CFG1_GREETING=hello-from-intent` and hook `CFG1_HOOK_RAN=1`. Failure
      cases fail closed (unknown package names intent; undefined option names
      `nod/intents/...`). `nix flake check` does not build devShells, so
      `nix develop`/`print-dev-env` proof is required. Block author needs a
      module declaring options + descriptor manifest (non-derived metadata) +
      flake output wiring; loader/anchor name no option/block/package-specific
      names.
    - **Cross-cutting R7 findings:** `builtins.tryEval` caught `throw` but not
      a missing-attribute error on both flavours (`cfg-1-r7a-tryeval-probe.log`)
      → loaders must use explicit attribute traversal/fallback fail-closed;
      proof must use `--no-update-lock-file` and pinned clean source (not just
      `--no-write-lock-file`); relative `path:` inputs are not cross-flavour
      portable; `nix flake check` builds checks only, not devShells/packages.
    - **Open R7 decisions:** input surface choice literal edit+lock (editable
      base) vs overlay/sub-flake (read-only/generated base) needs maintainer
      confirmation; relative `path:` inputs reject vs special-case; concrete
      block→flake output wiring/descriptor manifest schema; standalone HM
      anchor wiring and overlay-repo mode were not exercised.
- **R8 (constructed hand-under-override case):** base view (no intents) with
  hand module `cfg1.number = 2` shows value 2 and `files=[".../hand.nix"]`;
  candidate with the same hand module plus intent `override=5` shows value 5
  and `files=["nod/intents/case.json"]` — the hand definition is hidden from
  candidate metadata and recovered only by paired base evaluation.
- **R9 fallback comparison:** on `nixfiles` `cld-ops-01`, setting the upstream
  option `services.postgresql.enable=true` gives `services.postgresql.enable`
  true but `services.postgresqlBackup.enable=false` and repository feature
  false; setting the repository feature gives PostgreSQL + backup true. The
  evaluation diff thus distinguishes the repository abstraction's `brings`
  and supports preferring it over upstream fallback.
- **R5 comparison:** the 15 R2 hand-equivalent Nix modules served as the
  generated/hand-Nix side; loader expressiveness matched for all tested
  operations (`set`/`add`/`override`/`exclude-module`/`retract`). Loader
  attribution is `_file = "nod/intents/<id>.json"`; generated/hand Nix is more
  readable to Nix users; intent JSON has no code-injection surface
  (`fromJSON`); JSON file order is sorted (deterministic), and generated Nix
  byte stability would depend on a renderer not yet built. D1 (data + loader)
  retained; a committed generated-Nix alternative would still need a
  regeneration check and remains rejected.
- **R7 status:** all committed surfaces exercised in scratch — NixOS, nested
  HM mount, non-flake project expression, flake inputs (literal edit+lock and
  overlay/sub-flake), flake outputs (option package + block formatter),
  devshell block, darwin anchors/markers, hidden systems via project
  expression; standalone HM anchor wiring and overlay-repo mode not exercised.
- **Kill-gate snapshot:** R1 **passed 9/9 with caveats**; R2 **passed ~21
  cases with zero false "proven"**; R3 **passed only with mandatory
  closure-diff attribution** (source coupling in 4/9, all attributed); R4
  **partial** (interactive budget met on nixfiles; cross-repo warm queries
  0.61–1.13 s/host; full I3/level4/`nod plan` comparison open). R5–R9 evidence
  recorded with open items above. No production code; ADR-095 remains Proposed
  until maintainers decide.

### 11.4 CFG-1 outcome summary and go/change/reject recommendation

**Recommendation: GO with conditions** for ADR-095 revision 2 and the
configuration-layer direction; ADR status remains **Proposed** and the
maintainer acceptance decision is separate (graduation rule). The spike's kill
gates:

| Gate | Result | Condition / residual |
|---|---|---|
| R1 anchor/overlay per repo | **Pass 9/9** | one anchor site per output builder/independently wired area; hidden systems via project expression; overlay-repo mode not exercised; standalone HM anchor not wired |
| R2 zero false "proven" | **Pass** (~21 trap/worked cases) | explicit deterministic list order; force target option for conflicts; `tryEval` not sole validation; `apply` transforms read final value |
| R3 source coupling / I3 | **Pass with mandatory attribution** | source coupling in 4/9 repos (up to 100 %); closure-diff attribution + control commit separated all changed cases; raw drvPath equality never isolation proof; cross-system references attributed too |
| R4 interactive budget | **Partial** | nixfiles scope-5 paired 7.26–7.28 s, ≤239 MB; cross-repo warm query 0.61–1.13 s, 210–272 MB; full toplevel 12–29 s/host warm; `nod plan` comparison blocked by missing node identity; other-repo paired scope-5 p95 not measured; batching likely needed for some repos |
| R5–R9 shaping | **Evidence recorded** | R5 loader retains D1; R6 16.3k–17.7k options, ~1 s warm, 211–329 MB, 8 repos; R7 all surfaces exercised with open decisions (inputs literal vs overlay, relative path reject, block output wiring schema); R8 paired detection works; R9 repo option distinguishable from upstream and preferred; `valueMeta` per nixpkgs/jakehamilton hidden R6 remain |

**Conditions for implementation (CFG-2+):**

1. Keep D1–D8; intents data + vendored loader, one anchor per output builder or
   overlay-repo mode, no generated-Nix truth, fixed operations/priorities,
   derived ownership, proof levels/evidence/ports, schema versioning, Policy
   v2.
2. Mandatory closure-diff attribution into `source_coupling` /
   `cross_system_reference` / `unintended_effect`; policy decides transitive
   acceptance; unevaluable systems are `not_evaluated` and isolation
   `unprovable`.
3. Explicit deterministic list ordering for `add`; conflicts force target
   option; `tryEval` never sole validation.
4. Evaluation/proof always from pinned clean source with
   `--no-update-lock-file` and no lock-writing side effects; input surface uses
   minimal literal edit + lock (editable base) or overlay root (read-only
   base); relative `path:` inputs rejected/special-cased; cross-flavour lock
   verified.
5. Explicit evaluator flavour/features per repo (`EvalEnvironment`); IFD
   gated by policy + pinned builder/cache or `unprovable(ifd_unavailable)`.
6. HM per-user static adapter handle; non-flake project-expression/overlay
   deploy root rule; block own options + declared output wiring/descriptor
   manifest (schema to specify); devshell/output proof uses
   `nix develop`/`print-dev-env`/`nix build`, not just `flake check`.
7. Maintainers decide the open R7 policy choices and accept/change/reject
   ADR-095 before CFG-2; no implementation before that acceptance.

## 12. Delivery phases and roadmap mapping

The CFG track is separate from product milestones M1–M5 and must not block the
device demo. No implementation starts before ADR-095 is accepted/changed and
CFG-1 spike gates pass.

| Phase / roadmap item | Content | Gate |
|---|---|---|
| CFG-0 (`DEC-5`) — design review | This spec, ADR-095 revision 2, D1–D8, use cases, edge-case register, spike plan | **Done — this revision**; ADR stays Proposed pending spike |
| CFG-1 — spike | Throwaway R1–R9, per repository; first R1+R3 on nixfiles scratch copy | Kill gates R1–R4; outcome go/change/reject; no production code |
| CFG-2 — read-only check/explain | `check` any change + `explain` using paired evaluation; no intent required | Accepted ADR/spec; trigger rule; tests/VM; docs |
| CFG-3 — greenfield intent compiler | Templates/device profiles/containers: anchor + loader + intents (same artifacts as existing-repo path) | P2/P3/device entrance; may replace demo forms; proven schema/loader |
| CFG-4 — existing-repository intent compiler | Loader/anchor or overlay repo, repo-own option preference, conflicts/overrides, adopt/detach, commit, proof, rollout/undo, export/freeze | CFG-1 evidence; R1–R3 resolved; reviewable diff; plain build |
| CFG-5 — forms/interfaces/policy/service | Generated forms UI/CLI/MCP, policy v2, approvals, audit, tenant integration, customer Git canonical | Same typed proposal from all surfaces; policy/approval tests |
| CFG-6 — building blocks | Descriptor/conformance/version/registry/provenance/signing/compatibility/trust | Block contract; conformance suite; curated trust |
| CFG-7 — agent path | Agents create intents/patches through same ops/proof/policy/approval/audit; never approve/sign | Capability tests; untrusted metadata; action log/replay |

## 13. Decisions, open questions and unverified items

### 13.1 Decisions fixed by this revision (D1–D8)

- **D1** Intents as data + vendored loader; generated Nix only preview/export.
- **D2** One explicit anchor or overlay repository; never a side wrapper flake;
  I1 marker option `nod.intents.applied`.
- **D3** Operations `set`, `add`, `override`, `exclude-module`, `retract`;
  fixed priority ladder 100/50, floor 50; no base-dependent priorities; static
  per-name dispatch. **CFG-4b note:** selectors (`all`/`tag`/`role`) are
  resolved into `scope.systems` when the proposal is built; the loader still
  dispatches statically by `scope.systems` and validates the selector shape
  only (§20 C15/C16/C24).
- **D4** Derived ownership/states; paired base-vs-candidate evaluation; anchor
  exposes base view.
- **D5** Proof levels 0–4 with typed per-system results; I3/level 4 reuse
  `resolve_closures`/`closure_diff`; source-coupling attribution. **CFG-3
  deviation (A16):** CFG-3 I3 and level 4 use the typed `SystemClosure` query
  (toplevel `drvPath` plus failed assertions and warnings) because
  `resolve_closures` has no base-view handle and `ClosureDiffPort` requires
  realized paths; `resolve_closures`/`closure_diff` remain the eventual
  CFG-4 pipeline for dependency-path attribution.
- **D6** Evidence core (`ProposalDigest`, `EvalEnvironment`, attachments) and
  ports (`SurfaceAdapterPort`, `EvaluationPort`, `EvalCachePort`,
  `SourceFetchPort`, `EvidenceStorePort`, `IntentRepoPort`, Policy v2).
- **D7** Schema versioning for repository-canonical artifacts (intents, loader,
  anchor) with forward migration as reviewable commits; exception to ADR-063 §4
  (accepted amendment; intent schema v1 and loader v1 are the first
  repository-canonical schema version, §18; CFG-4b adds schema v2 / loader v2
  as a superset coexisting with v1: v1 documents and loader v1 stay readable
  byte-identically, migrations are reviewable commits proved by drvPath
  equivalence, and no runtime/state schema version changes, §20).
- **D8** Policy v2 with option-path and surface globs; ADR-051 amendment.

### 13.2 Open questions

- Should ADR-095 be accepted now or after CFG-1? Current status: Proposed,
  revision 2; spike outcome decides accept/change/reject.
- Which surfaces after NixOS/HM are committed (nix-darwin, inputs, devshells)?
  R7 decides; do not claim before.
- Do the proposed R1–R4 thresholds fit maintainers' expectations?
- Who maintains the first block set, and what quality/signature promise applies?
- ~~Where do customers without builders build? (DEC-3, product question)~~
  **Resolved 2027-01-02 (DEC-3,
  [ADR-100](../adr/100-trusted-builder-operation-and-build-location.md)):**
  customer-owned builder/CI is the default; a customer without one uses one
  dedicated single-customer builder per pilot; no shared multi-tenant build
  farm (deferred with trigger); operated cache allowed without replacing
  builder trust; contract unchanged.
- Should `nod undo` also offer system generation rollback, or keep config undo
  and generation rollback separate commands? (Suggested: separate, explicit.)

### 13.3 Unverified items (must be answered by spike or later contract work)

- nix-darwin `extendModules`: `nix eval --json <darwin-flake>#darwinConfigurations.<h> --apply 'c: c ? extendModules'` on a darwin repo (e.g. Mic92/dotfiles, jakehamilton/config).
- `valueMeta` availability per nixpkgs version across the 9 repos.
- F6 error cause with raw message (rerun without `tryEval`).
- `disabledModules` with repo-relative path from an intent module (probe Misterio77/nix-config with one feature file). **CFG-4b:** loader v2 emits `disabledModules` keys as repo-root path values for `repo_path` and strings for `modules_path`; proven in `checks.intent-loader-v2`, `checks.intent-existing-repo-v2` and the ignored real-Nix v2 e2e with path-valued module lists against pinned nixpkgs; path-key identity on CppNix lazy trees remains unverified.
- Base view through anchor (`nodBase` output vs loader toggle) and `nix flake check` behaviour. **CFG-4b:** base view uses `extendModules { specialArgs = { nodIntentsBaseView = true; }; modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ]; }`; the flag reaches module args in pure evaluation and turns exclusions off at import time (verified in `checks.intent-loader-v2`).
- Relative-path sub-flake inputs on Lix 2.95 and current CppNix.
- `tryEval` coverage of type errors on Lix vs CppNix.
- Full-system evaluation cost per host on the nine repos and nixfiles (old ~50 s/host estimate not measured in review).
- Source coupling share in the 9 repositories (R3).
- All thresholds in section 11 are proposals, not decided.
- Whether plain `mkShell`/devshells via blocks is enough for the first
  committed surface set.

## 14. Risks and rejected alternatives

### 14.1 Risks and mitigations

| Risk | Mitigation / gate |
|---|---|
| False proof destroys trust | R2 zero false "proven"; paired evaluation; typed results; raw details |
| Evaluation cost/memory | R4 budgets; on-demand queries; background full eval; reuse plan pipeline; cache key per environment |
| Source/cross-system coupling invalidates closure isolation | R3; attribute `source_coupling` vs `cross_system_reference` vs `unintended_effect`; policy decides transitive acceptance; fallback to I1+I2 plus in-scope level 4 labelled weaker |
| Loader is a small interpreter with repository-wide blast radius | Minimal pure loader, versioned, conformance suite, fail-closed, preview/export readable Nix; R5 comparison |
| Metadata missing/version drift | `per_instance_origin` capability; honest "origin unavailable"; no guessing; AUG-8 fixture matrix |
| Hidden/unevaluable systems | Project expression/adapter; `not_evaluated`/`unprovable`; never silently drop |
| Shadowed hand edits invisible to pure Nix | `nod check` in CI; explicit limit documented; paired eval coverage R8 |
| Inputs cannot be added by anchor | Separate narrow surface or defer; R7; never fake an anchor solution |
| Repo structures where anchor impossible | Overlay-repo mode; adapter; R1 kill gate per repo |
| Confusion of ownership / two truths | Single anchor, no generated copy, derived ownership, loud conflicts, docs explain single-truth invariant |
| Privileged options / secrets | Descriptor flags, policy v2, approvals, no secret values, customer-held signing, sandboxing |
| Hosted builder/eval untrusted code | Per-tenant/ephemeral isolation, no secrets, quotas, provenance, tenant-separated caches |
| Scope creep across future features | Shared types/ports/attachments; WP12; no second config path; trigger rule |

### 14.2 Rejected alternatives

- **In-place AST/source editing (ADR-094 writing model).** Hard ceiling
  ≤ 40 %, placement heuristics, per-candidate experiments.
- **A managed directory or format as competing source of truth.** Splits
  decisions and bypasses repository modules. Intents are the single owner of
  nod-managed values; base stays hand-owned.
- **Committing generated Nix beside intents.** Two owners for one fact; drift,
  hand-edit overwrite, generator churn. Generated Nix only preview/export.
- **Side wrapper flake.** Leaves base outputs deployable without intents:
  two deployable truths; `nixos-rebuild` silently drops intents.
- **`unset` of base values.** Nix module system cannot remove foreign
  definitions; false promise. Use repo option, `override`, `exclude-module`,
  `retract`, refusal.
- **Base-dependent or escalating priorities.** Output would depend on observed
  base; priority war. Fixed ladder/floor; refuse against hand lock.
- **Stored ownership/state map.** A second truth that can diverge; derive from
  paired evaluation instead.
- **Hardcoded per-feature forms/templates only.** Scales badly; hardcodes
  options/packages/services in core; violates ADR-063.
- **Raw text or code generation from user input.** Untyped input cannot be
  proven/policy-bounded; injection into privileged configuration.
- **Fixed repository layout/framework.** Excludes existing configurations the
  product must serve; overlay repo/anchor adapter instead.
- **Browser-only auto-deploy without customer-held signing.** Violates
  ADR-091; service would hold deployment authority.
- **One evaluation per proof (no base view).** Cannot see overruled/shadowed
  definitions (F3); rejected for coexistence.

## 15. Documentation impact and follow-up

This revision is recorded in:

- [ADR-095](../adr/095-intent-compiled-configuration-overlays.md) revision 2
  (Proposed; decisions D1–D8, spike gates R1–R9, coexistence/single-truth
  invariant).
- [ADR-051](../adr/051-governance-policy-approvals-and-actor-audit.md)
  amendment: Policy v2 option-path/surface globs (proposed, not implemented).
- [ADR-063](../adr/063-capability-model-runtime-and-open-taxonomies.md)
  amendment: carve-out for schema-versioned repository-canonical artifacts
  (D7).
- [ADR-016](../adr/016-developer-and-inspection-tools.md) and
  [ADR-071](../adr/071-evaluate-once-realize-once.md) notes: typed
  `EvaluationPort` queries for this layer; reuse `resolve_closures` and
  closure diff; no expression strings in domain/application.
- [implementation roadmap](../architecture/implementation-roadmap.md): CFG-0
  done, CFG-1 next (spike), work-package mapping.
- [product plan](../architecture/product-plan.md), [overview](../architecture/overview.md)
  and [README](../../README.md): wording updated to intent data + loader/anchor
  instead of committed generated Nix overlays.
- Nine-repository evidence remains the planning input; it is not a measure of
  this model until the spike runs.

## 16. Feature ideas and extensions (post-CFG-0 candidates)

These are **candidate ideas, not committed work**. They are recorded so the
model and contracts stay receptive to them; none starts before ADR-095/spec
acceptance, CFG-1 kill gates R1–R4 and the trigger rule. Each idea must reuse
the existing domain types, ports, proof levels, evidence attachments, policy
and rollout—no second truth, no second deployment path, no agent-only path.
IDs are stable for the roadmap and later specs.

### IDEA-01 — Proof-review CI/PR bot

- **Outcome:** Every commit or pull request—hand-written Nix, intents, blocks,
  agent patch or update—receives an automatic review comment with semantic
  diff, affected systems, conflicts/shadowing, `brings`, policy decision and
  proof levels. Read-only, zero migration, works without intents.
- **How:** A CI command runs `nod check --base <rev>` / `config_prove` for the
  change range, renders the semantic diff and evidence as Markdown/JSON/SARIF
  (raw Nix diff available), and posts through a forge adapter outside core.
  Result is an `Evidence` attachment bound to the base/head digests; approvals
  remain separate.
- **Reuses:** paired evaluation, proof levels 0–4, `EvalEnvironment`,
  `Evidence`, policy v2, existing plan/diff. Forge adapters and comment
  formatting stay outside deterministic core.
- **Acceptance:** Same change produces the same semantic summary and proof
  digests locally and in CI; shadowed hand edits flagged 100 % (R8); no secret
  values in comments; works in read-only mode with no intent files; failure
  never posts "proven".
- **Limits:** Read-only comment is not an approval or deployment authority;
  full-system/closure proof runs in background or is labelled not yet run.

### IDEA-02 — Try-in-VM / pre-rollout simulation

- **Outcome:** From any proposal, build a disposable NixOS VM from the
  candidate systems, boot it, run health/smoke/conformance tests and attach
  logs/screenshots as evidence before any live host changes.
- **How:** Verification scenario definitions (AUG-11) select systems, test
  commands/ports/health checks and block conformance tests; ephemeral VM is
  provisioned from the candidate closure; results are attachments keyed by
  `ProposalDigest` and plan hash. No live host is touched.
- **Reuses:** `resolve_closures`/VM test pipeline (ADR-071, nixos-vm
  verification), block conformance tests, evidence attachments, existing
  rollout gates.
- **Acceptance:** Candidate that boots and passes health marks verification
  `proven` with logs; a failing candidate fails before apply with readable
  reason; VM environment/digests recorded; live hosts unchanged; budget/time
  limits enforced; secret material absent from evaluation.
- **Limits:** Simulation cannot prove hardware-specific or external-service
  behavior; evidence states environment and limits; policy decides whether
  verification gates apply.

### IDEA-03 — Fleet service blueprints (multi-host recipes)

- **Outcome:** A blueprint composes blocks across roles/hosts—for example web
  app on an app role, database on a db role, reverse proxy on edge, backup and
  monitoring across them, firewall only between roles. User supplies roles,
  placement and parameters; nod generates scoped intents and proves the whole
  topology.
- **How:** Blueprint descriptor declares parameters, role slots, block refs,
  required links/ports/data paths and expected cross-host reach. Instantiation
  resolves roles to explicit systems, creates one or more intents (scope per
  system/role) plus service declarations where needed. Proof covers each
  system, cross-system isolation and declared links; data map lists data paths
  and backup targets.
- **Reuses:** blocks, scope resolution, joins with existing integrations
  (ADR-088/089), service graph (AUG-12/13), policy/approvals, proof levels.
- **Acceptance:** Blueprint renders a reviewable intent set and Nix preview;
  cross-host proofs show expected ports/links only on declared roles;
  per-system overrides and version pins compose; removal preview states data
  retention; no hardcoded package/service/option names in core.
- **Limits:** Depends on block contracts and service-graph accuracy; external
  DNS/TLS/integration effects are declared and proven where possible, not
  guessed.

### IDEA-04 — `nod doctor`, `explain` waterfall, `blame` and host/system diff

- **Outcome:** Diagnose configuration quality and provenance:
  - `nod doctor` runs read-only checks over evaluated systems—deprecated or
    unused options, shadowed/overridden values, privileged/root services, open
    ports, missing/partial backups, lockout risks, storage risks, secret-like
    plaintext, drift/selector issues—and offers each finding as a typed,
    proven fix proposal.
  - `nod explain` shows the definition waterfall (every definition with
    priority/strength/source, why the winner won), reach, side effects and
    rule hints.
  - `nod blame <path>` traces the effective value to Git commit/PR, intent,
    block version, approval and rollout/evidence.
  - `nod diff <systemA> <systemB>` explains why two hosts/roles differ,
    grouped by option/service/origin.
- **How:** All read-only evaluation queries and existing provenance/audit
  links; optional IDE/forge line annotations consume the same API. Diagnosis
  checks are open rule packs (AUG-12) with explainable findings, never
  silent edits.
- **Acceptance:** Each finding names path, systems, rule and severity;
  proposed fix links to a proposal; `explain`/`blame` never claim origin or
  commit when unknown; raw Nix/detail available; works on hand-written repos
  without intents; no secrets displayed.
- **Limits:** Rules are advisory and can have false positives; doctor never
  auto-fixes; attribution needs Git/audit/rollout history.

### IDEA-05 — Update and impact planner with staged promotion

- **Outcome:** Before updating a flake input, nixpkgs, block or template,
  show the semantic fleet impact: changed options/renames, affected systems
  and services, restart/reboot need, closure/build-size delta, advisory hits
  and migration proposals. Promote a verified configuration from staging to
  production with diff/proof/canary/checkpoint and rollback.
- **How:** Update proposals reuse typed intent/patch paths (AUG-18), evaluate
  base vs candidate per system, derive rename/deprecation/advisory findings
  (AUG-6/8/12), record impact/evidence attachments. Promotion is a separate
  capability comparing two pinned revisions; apply stays with rollout
  approvals and customer-held signing.
- **Reuses:** `ProposalDigest`, paired evaluation, proof levels, existing
  plan/canary/windows/rollout, checkpoints (AUG-5), store-path distribution.
- **Acceptance:** Impact report distinguishes measured values (closure size,
  changed systems) from estimates; renames never auto-applied; staging
  promotion shows exact diff and proof; rollback pin/checkpoint tested;
  never auto-deploys.
- **Limits:** Advisory/impact data can be incomplete; estimates labelled;
  service-aware impact depends on service graph.

### IDEA-06 — Coverage heatmap and adoption wizard

- **Outcome:** Per repository/system/option show what is intent-managed,
  hand-written, block-able, derived/read-only or unprovable, with a path to
  improve: batch `adopt` claims, block creation, release patch, migration for
  renamed options. Makes gradual adoption measurable.
- **How:** Read-only evaluation classifies declarations by origin and
  descriptor metadata; wizard proposes typed next steps with proof previews;
  no bulk write without per-change proposal and policy.
- **Reuses:** ownership derivation, `explain`, `adopt`/release/detach,
  blocks, codemod (IDEA-10).
- **Acceptance:** Classification never guesses missing origin; adopted values
  prove equal effective result; wizard shows before/after coverage; each
  change reviewed; no forced migration; hand Nix untouched unless release
  patch explicitly approved.
- **Limits:** Percentages are descriptive, not quality scores; unprovable
  systems counted honestly.

### IDEA-07 — Living configuration documentation and service/data map

- **Outcome:** Auto-generated documentation and diagrams per host/fleet:
  services, ports, URLs, data paths (dataset persistence on removal),
  secret references, backup/health dependencies, block/template provenance
  and ownership; exportable Markdown/JSON and as evidence attachment.
- **How:** Derive from evaluated options, descriptors/block manifests, service
  graph and evidence; render read-only views (UI/docs site/diagram). No new
  source of truth; docs are generated artifacts from a pinned evaluation.
- **Reuses:** `explain`, service graph (AUG-12/13), evidence attachments,
  SBOM/impact hooks.
- **Acceptance:** Data paths/ports/secrets references shown only if derived or
  declared; unknown marked unknown; generated docs link to exact commit/
  evaluation; no secret values; stale docs visibly stale relative to digest.
- **Limits:** Service/data dependencies depend on descriptor/manifest
  coverage; generated docs are not hand-edited source.

### IDEA-08 — Secrets and certificate impact map

- **Outcome:** "If I rotate secret X or renew certificate Y, which services
  reload/restart, what breaks, and which evidence/policy applies?" plus expiry/
  renewal checks—without ever handling secret values in the config layer.
- **How:** Map symbolic secret/cert references from intents/options/descriptors
  to services and units; rotation simulation is a proposal/plan with policy;
  release uses existing ADR-018 secret backend and AUG-4 workload identity
  contracts.
- **Reuses:** secret reference kind, policy/approval, integrations, static
  analysis, rollout/health.
- **Acceptance:** No secret value in evaluation/logs/evidence; dependency map
  marks unknown references; expiry checks typed attachments; rotation plan
  needs policy/approval; missing backend honest error.
- **Limits:** Service reload behavior must be declared/derived; secrets
  backend integration remains separate.

### IDEA-09 — Drift detection and repair proposals

- **Outcome:** Continuously compare deployed generation/effective config with
  the intended Git/intent state; explain drift (hand change, failed rollout,
  late catch-up, integration/manual edit) and propose a proven repair when
  policy allows—never silent self-heal.
- **How:** Reuse existing drift/plan/availability engines (ADR-071/076/090)
  and evidence; repair is a normal `config_propose`+apply flow with approval.
  Report what cannot be attributed.
- **Reuses:** sync/rollout state, intent history, evidence/audit, paired
  evaluation.
- **Acceptance:** Drift categories distinct (not deployed vs unreachable vs
  config changed vs manual divergence); repair proposal proven; no auto-apply
  without policy; offline host not mislabelled; audit entry recorded.
- **Limits:** Depends on accurate device state and Git/base sync; unprovable
  drift reported, not guessed.

### IDEA-10 — Codemod and migration assistant (and reverse detach)

- **Outcome:** Convert repetitive hand-written patterns into blocks/intents
  or rename/migrate deprecated options with a proven patch; reverse direction
  detaches intents/export/freeze to hand Nix. Useful for onboarding and Nix
  evolution.
- **How:** Patch proposals generated from evaluation/diffs go through the same
  proof/policy/approval/patch path as agents; never direct edits. Migration
  rules are open adapters (AUG-8/18), preview shows before/after.
- **Reuses:** patch path, blocks, `adopt`/release/detach, proof, evidence.
- **Acceptance:** Patch is minimal/reviewable; effective result proven equal
  or intended; idempotent; no broad rewrite without explicit scope; reverse
  detach preserves values; raw Nix diff available.
- **Limits:** Cannot mechanically cover all Nix code; refuses/escapes to
  explanation or manual patch honestly.

### IDEA-11 — Community gallery, remix and policy packs

- **Outcome:** Browse/fork/remix templates, blueprints and blocks with
  provenance/signature/compatibility badges; curated policy packs (for
  example hardened server, retention rules) distributed like blocks. Private
  org registries and trust domains use the same contracts.
- **How:** Built on section 7.10.1 distribution: standard Git/flake pins,
  optional federated registries, descriptor metadata, conformance results,
  signatures/provenance; gallery is an index/UI, not a new artifact format.
- **Reuses:** block/template/layer descriptors, `BlockRegistryPort`,
  `SourceFetchPort`, policy v2, trust domains (AUG-19), offline bundles.
- **Acceptance:** Remix carries provenance chain and pinned inputs; updates
  are proposals; unsigned/unknown only per policy; yanked versions remain
  buildable; export includes pins; no walled garden.
- **Limits:** Moderation/ownership/security advisories are ecosystem/service
  concerns; no central registry required.

### IDEA-12 — Resource and cost estimator in preview

- **Outcome:** In the preview show expected closure/build size, build time,
  storage and transfer per host/network, and warnings for slow/offline/edge
  devices—labelled estimates and measured values separately.
- **How:** Use closure resolution/plan data, store-path sizes, cache/build
  metadata and SBOM/impact hooks; no new truth; estimates attached to
  proposal/evidence.
- **Reuses:** `resolve_closures`, store-path distribution, cache positioning,
  SBOM/impact, billing/quotas in service only.
- **Acceptance:** Measured vs estimated clearly marked with method/time;
  offline/edge warnings shown; no cost logic in core; missing data says
  unknown.
- **Limits:** Estimates drift; billing belongs to hosted service.

### IDEA-13 — What-if and blast-radius analysis

- **Outcome:** Read-only "what happens if…" questions: remove/rename a role,
  disable a feature, change a port, remove a host, update a block—show
  affected systems, services, firewall links, data, policy and likely rollout
  waves before proposing anything.
- **How:** Compose evaluation diff with service graph (AUG-12/13), static
  analysis, rollout topology and data/port maps; optionally produce the
  resulting proposal. No live mutation.
- **Reuses:** surface/scope resolution, service graph, evidence attachments,
  rollout plan.
- **Acceptance:** Answers separate proven impact from heuristics; missing
  graph edges marked unknown; no false claim of no impact; result links to a
  proposal; read-only.
- **Limits:** External systems/network effects only declared/known.

### IDEA-14 — Policy sandbox / self-service portal

- **Outcome:** Teams can self-serve changes inside pre-approved blocks,
  options, scopes and windows; anything outside gets a typed refusal plus an
  approval/request path with full impact/evidence. Turns the config layer into
  an internal self-service platform without weakening governance.
- **How:** Policy v2 allowlists/rules over resolved paths/scopes/surfaces,
  block/template catalogs, approvals/plan hashes, customer-held signing;
  service/UI only exposes allowed operations; agents also bound.
- **Reuses:** policy v2, approvals/audit, catalog operations, role/tenant
  boundaries, block/template sharing.
- **Acceptance:** Out-of-policy request returns typed reason and request path;
  no privilege escalation via forms/agents/blocks; audit records decision;
  approvals bound to digest; service UI never grants undelegated authority.
- **Limits:** Policy rule authoring needs validation/preview; organizational
  process remains outside core.

## 17. CFG-2 implementation contract — read-only check and explain

> **Status:** implemented (2026-12-31) on `develop` as the bounded CFG-2 slice
> off by default behind `.nod.toml [config_layer]`. The section remains
> normative; §17.11 decisions are implemented as recorded. Implementation
> notes/deviations: `SurfaceAdapterPort` adds a defaulted `query_base_view`
> method and coverage metadata helpers; `SourceFetchPort` adds a defaulted
> `scan_intents` method for the minimal level-1 scan; `Observation` variants
> and `SystemCheckReport` carry optional already-redacted `RawDetail` fields to
> deliver `--raw`; the NixOS adapter reported `base_view: false` in CFG-2
> (CFG-3 A7 supersedes this: `base_view: true` with anchor base view when
> `nod.intents.enable` exists), exposes no per-definition priority metadata
> unless present, and maps opaque evaluator failures without parsing error
> text; I3/level 4 remain deferred. Existing 60 operation schemas are unchanged
> except the additive `config` group enum value and two operation ids in
> `capabilities_list.output.json`. Full per-item details and residuals are
> recorded in the implementation roadmap CFG-2 resolution and verification
> matrix.

### 17.1 Scope, guarantees and non-goals

The CFG-2 slice specifies two adjacent, read-only operations:

- **`config_check`** (proposed operation id) — compare the repository at a
  base revision with the candidate working tree, evaluate both sides per
  system, and report typed changes, states, definitions and proof results.
  It works for any source change (hand-written Nix, an agent patch, an input
  update, intent data or anchor/loader edits) and **does not require an
  intent file, loader or anchor**. The only supported surface in this slice
  is NixOS flakes (17.5).
- **`config_explain`** (proposed operation id) — explain one exact option (or
  value path below a freeform/`attrsOf` leaf) on discovered systems: effective
  value, definition waterfall with origins/priorities/owners when available,
  reach across discovered systems, derived states and optional base-paired
  comparison, and opt-in redacted raw Nix detail. It works with no base and no
  intent file.

Guarantees (normative):

1. **No writes and no effect authority.** CFG-2 never writes or deletes files
   in the repository, never updates `flake.lock`, never stages/commits/merges
   or moves Git refs/index/worktree, never edits intents/loader/anchor, never
   creates a proposal/plan/approval/evidence/audit record, never writes nod
   state or a persistent cache, never builds/realises a derivation, never
   activates or rolls out a host, and never opens a daemon/socket/listener.
   Evaluation is read-only over the repository, Git object database, Nix store
   and caches; Nix may itself add evaluated source paths to its store or
   evaluation cache, but nod adds no side effect of its own. No daemon is
   required for local CLI use.
2. **Structure independence.** No repository layout, framework, option, package
   or service names live in `domain/` or `application/`; all Nix syntax and
   snippet construction lives in `infrastructure/` (17.2). A repository with
   no nod-specific artifacts is a first-class input.
3. **Paired evidence, honest results.** Base and candidate observations are
   paired per §7.5/§7.7. Every proof level returns one of `proven`, `failed`,
   `unprovable(reason)` or `not_evaluated(reason)` (17.4). A missing anchor,
   missing base view, unavailable origin, impure/IFD-dependent evaluation,
   unserializable value or failed evaluation yields an honest
   `not_evaluated`/`unprovable`, never a fabricated `proven`. There is no
   fallback that silently evaluates the wrong source tree.
4. **No secret values.** Values and raw Nix output are redacted before leaving
   infrastructure (17.3); secret values never appear in JSON, human output,
   errors, raw detail, logs or any cache. A required value that cannot be
   safely redacted is omitted/refused, never printed.
5. **Explicit scope and coverage.** Only discovered systems on the supported
   surface are in scope; every discovered system is reported (including
   systems that fail evaluation). Hidden systems and unsupported surfaces are
   named as coverage limits, never silently dropped (§5.2 completeness
   contract: a surface that is not implemented is marked unsupported rather
   than pretended).
6. **Off by default.** The whole surface is gated behind an off-by-default
   configuration flag (17.8). With the flag off, no catalog descriptor, MCP
   tool or CLI operation result appears.

Non-goals for CFG-2 (deferred explicitly in 17.11): intent schema/loader/
anchor authoring and writes, `config_propose`/commit/apply, `add`/`set`/
`override`/`retract`/`adopt`/`detach`, closure I3 and level 4 full-system
proof, closure diff attribution, `resolve_closures`, background jobs, forms,
policy v2 path/surface rules, UI/API service route, tenant isolation,
non-NixOS surfaces (Home Manager, nix-darwin, non-flake project expressions,
devshells/outputs), hidden-system project expressions, and `nod check`
replacement.

### 17.2 Domain types, ports and boundaries

Proposed layout (new files; no existing trait is renamed or removed):

- `crates/nod-domain/src/config_layer.rs` — pure types, state derivation and
  report value objects, exported from `crates/nod-domain/src/lib.rs`.
- `crates/nod-domain/src/ports/config_layer.rs` — proposed ports
  `SurfaceAdapterPort`, `EvaluationPort`, `EvalCachePort` and `SourceFetchPort`
  subset (17.2.2), exported from `crates/nod-domain/src/ports/mod.rs`.
- `crates/nod-application/src/config_layer.rs` — orchestration use cases
  (`check`/`explain`) and feature-set filtering; `crates/nod-application/src/
  use_cases/check_config.rs` and `explain_config.rs` (proposed) may hold the
  use cases; `crates/nod-application/src/operations/config.rs` (proposed)
  holds DTOs and handlers and is registered in `operations/mod.rs`.
- `crates/nod-infrastructure/src/config_layer/` (proposed) — Nix CLI
  `EvaluationPort` implementation, NixOS `SurfaceAdapterPort`, typed query
  snippets, source-snapshot adapter, redaction and process/timeout bounds.
  No Nix expression string is constructed outside `infrastructure/`.
- `src/commands/config_check.rs` and `config_explain.rs` (proposed) — thin CLI
  presentation; `src/config/options.rs`, `src/commands/cli_policy.rs`,
  `src/main.rs` and `crates/nod-engine/src/wiring.rs` gain wiring (17.6/17.7).
- `crates/nod-infrastructure/src/config/toml_config.rs` — adds the feature
  gate (17.8). `modules/nixos/default.nix` needs no change in CFG-2.

#### 17.2.1 Domain types (proposed names; pure data, no I/O)

- **`OptionPath(Vec<String>)`** — non-empty declared option path in segments;
  segment validation rejects empty/whitespace-only segments. Dotted CLI
  strings are parsed in presentation, never in domain. **`ValuePath { option:
  OptionPath, below: Vec<String> }`** — non-empty subpath below a declared
  freeform/`attrsOf` leaf; proof claims about types do not extend to
  `ValuePath`.
- **`OptionDescriptor`** — subset of §6.1 needed by CFG-2:
  `type_name: String` (open adapter-provided token, e.g. scalar/list/attrset/
  submodule/freeform; never interpreted by core), `structured: bool`,
  `read_only: bool`, `merge_strategy: String` (open), `destructive: bool`,
  `privileged: bool`, `value_paths_allowed: bool`, `description: Option<String>`
  (untrusted text; presentation escapes it; never used as an instruction).
- **`ValueRepr`** — `Json(serde_json::Value)` or a non-value reason
  `Unserializable`, `Function`, `DerivationWithoutName`, `Unavailable` or
  `Redacted { reason: Option<String> }`. Redaction happens before this type
  is constructed by the adapter.
- **`DefinitionOwner`** — `Nod`, `Hand`, `Unknown`, classified by the adapter/
  application from the configured intents directory (17.8), never by a
  hardcoded path in domain. **`Definition`** — `file: Option<String>`,
  `module: Option<String>`, `priority: Option<i64>` (Nix priority, lower wins),
  `strength: Strength` (`Force` < 100, `Normal` = 100, `Default` > 100,
  `Unknown` when absent), `owner: DefinitionOwner`, `effective: bool`, `value:
  Option<ValueRepr>`.
- **`OriginStatus`** — `available: bool`, `reason: Option<String>`,
  `per_instance: bool`; distinguishes "no definitions" from "origin metadata
  unavailable".
- **`ObservedValue`** — `defined: bool`, `value: ValueRepr`, `definitions:
  Vec<Definition>`, `effective_priority: Option<i64>`, `origin_status:
  OriginStatus`.
- **`DerivedState`** — tagged enum: `EffectiveSole`, `EffectiveMerged`,
  `EffectiveDefault` (proposed refinement for an option with no effective
  definition: default/absent value; covers explain and removal observations),
  `AlreadySet`, `OverrulesHand { files: Vec<String>, shadowed_hand: bool }`,
  `Shadowed { files: Vec<String>, priority: Option<i64> }`, `Conflicting {
  files: Vec<String> }`, `Invalid { type_name: String }`, `Unprovable {
  reason: ProofReason }`. `files` lists repository-relative or normalized
  origin paths; empty only when origin metadata is unavailable (reported via
  `OriginStatus`, never invented).
- **`ProofLevels` / `ProofResult`** — per §6.3 and 17.7: `Proven`, `Failed {
  failures: Vec<ProofFailure> }`, `Unprovable { reason: ProofReason }`,
  `NotEvaluated { reason: ProofReason }`. `ProofReason { code: String, detail:
  Option<String> }`; `ProofFailure { code: String, detail: String, system:
  Option<String>, path: Option<ConfigPath> }`. Reason/failure codes are the
  stable slugs in 17.9, not Nix text.
- **`ConfigPath`** — `Option(OptionPath)` or `Value(ValuePath)`; serialized as
  `{kind, option, below}` (17.7).
- **`SystemRef`** — `surface_id: String` (open id; `"nixos"` in CFG-2),
  `name: String`, `closure_attr: String`. Mounts are omitted until a mounted
  surface adapter exists (CFG-4 HM work); adding `mounts` later is additive.
- **`SourceState`** — wraps existing `nod_domain::gitops::SourceSnapshot`
  (`crates/nod-domain/src/gitops.rs:17`) with `dirty: bool`, `untracked_count:
  u32`, `untracked_included: bool` (always `false` in CFG-2) and optional
  `tree: Option<String>` (Git tree hash for a clean source). `SourceSnapshot`
  is reused unchanged.
- **`EvalEnvironment`** — `schema_version: u32` (1), `flavour: String`
  (open, e.g. `lix`/`cppnix`), `version: String`, `system: String`, `features:
  Vec<String>` (sorted, unique), `pure: bool`, `impure: bool`, `ifd_allowed:
  bool`, `allowed_uris_digest: Option<String>`, `settings_digest: String`,
  `loader_version: Option<String>`, `query_protocol_version: u32` (1),
  `flake_config_accepted: bool` (false).
- **`SurfaceCapabilities`** — `base_view: bool`, `structural_marker: bool`,
  `per_instance_origin: bool`, `structured_types: bool`, `hidden_systems:
  bool` (false in CFG-2).
- **`SurfaceQuery` / `Observation`** — typed queries: `Marker`, `Option {
  path: OptionPath, include_descriptor: bool, include_definitions: bool }`,
  `OptionInventory { under: Option<OptionPath>, include_values: bool }`,
  `Value { path: ValuePath, include_definitions: bool }`. Observations:
  `Marker(MarkerObservation { present: bool, ids: Vec<String> })`, `Option
  { descriptor: Option<OptionDescriptor>, observation: ObservedValue }`,
  `Inventory { paths: Vec<OptionPath>, descriptors: Vec<OptionDescriptor> }`,
  `Value { observation: ObservedValue }`. The query enum is true data; only
  the infrastructure adapter maps it to Nix.
- **Reports** — `CheckReport`, `ExplainReport`, `SystemCheckReport`,
  `PathChange`, `ReachReport`, `SystemExplainReport` and shared `SourceSummary`,
  `CoverageSummary`, `EvalLimits`, `RawDetail`. The wire DTOs in 17.7 mirror
  these names/fields; domain types derive `Serialize`, `Deserialize`,
  `JsonSchema` only where they are used in catalog outputs (as existing domain
  types do), and contain no runtime paths beyond `SourceSnapshot.source_path`
  as returned by the source port.

#### 17.2.2 Ports (proposed, all in `nod-domain`; adapters in `nod-infrastructure`)

- **`SurfaceAdapterPort`** — one adapter per open `surface_id`:
  - `fn surface_id(&self) -> &str`
  - `fn capabilities(&self) -> SurfaceCapabilities`
  - `async fn eval_environment(&self, source: &SourceState) -> Result<
    EvalEnvironment, NodError>` (cheap environment probe, no full evaluation)
  - `async fn discover_systems(&self, source: &SourceState, env: &EvalEnvironment)
    -> Result<Vec<SystemRef>, NodError>`
  - `async fn query(&self, source: &SourceState, system: &SystemRef, query:
    &SurfaceQuery, env: &EvalEnvironment, raw: bool) -> Result<Observation,
    NodError>`
  - `render(intent_set)` from §6.4 is **not** declared in CFG-2 because no
    intent model exists yet; CFG-3/4 adds it without introducing a placeholder
    intent type in core.
- **`EvaluationPort`** — typed evaluation engine used by adapters (successor
  to string `eval_expr` for this layer only; existing
  `EvaluatorPort::eval_expr` at `crates/nod-domain/src/ports/evaluator.rs:160`
  and `crates/nod-infrastructure/src/nix/cli_evaluator.rs:1239` remain
  unchanged for `nod eval`):
  - `async fn probe_environment(&self, request: &EvalRequest) -> Result<
    EvalEnvironment, NodError>`; `async fn execute(&self, request: EvalRequest)
    -> Result<Observation, NodError>` where `EvalRequest { source, surface_id,
    system: Option<SystemRef>, query, env, raw }`. The port accepts only typed
    `SurfaceQuery`; it never accepts an expression string from application/
    domain. The infrastructure implementation owns snippets, flags, process
    invocation, timeout and output parsing.
- **`EvalCachePort`** — `get(&EvalCacheKey) -> Result<Option<Observation>>` and
  `put(EvalCacheKey, Observation)`; `EvalCacheKey` is the canonical hash of
  `(schema_version, source_digest, lock_digest, environment_digest, surface_id,
  system, query_digest)` (17.3). CFG-2 instantiates only a process-local
  memoization adapter; no persistent/shared/cross-tenant adapter exists in
  this slice. `EvalCachePort` is not wired across commands or tenants.
- **`SourceFetchPort` subset** (from §6.4) — read-only base/candidate source
  resolution: `resolve_revision(repo, rev)`, `source_at_revision(repo, rev)`
  and `working_tree_source(repo)` returning `SourceState`/`SourceSnapshot` and
  dirty/untracked counts. Implemented in infrastructure over existing Git
  commands and the existing evaluator snapshot helpers
  (`resolve_source_snapshot_at_revision` at
  `crates/nod-infrastructure/src/nix/cli_evaluator.rs:1118` and
  `resolve_source_snapshot` at line 1101). No write/commit method is added;
  `GitPort` (`crates/nod-domain/src/ports/git.rs:18`) stays read-only and
  unchanged.
- **Boundary rules:** application calls `SurfaceAdapterPort`/
  `SourceFetchPort` only through `AppContext`/`OperationsContext` wiring;
  domain computes states/proofs from `Observation` data and never knows Nix
  syntax, option names, framework names, `nixosConfigurations`, `flake.lock`
  handling or file layout. `EvaluatorPort::resolve_closures`
  (`crates/nod-domain/src/ports/evaluator.rs:83`) and `ClosureDiffPort` are
  **not used** in CFG-2 (I3 deferred); no second closure pipeline is built.
  `nod-engine/src/wiring.rs` registers the NixOS adapter and injects the
  feature set; `AppContext` gains additive optional bindings (proposed
  `with_config_layer(...)`) resolved by `OperationsContext`.

### 17.3 Evaluation contract (source pairing, environment, bounds, redaction)

#### 17.3.1 Base and candidate sources

- **Base option (`--base`, JSON `base`).** Default `HEAD`. The value is
  resolved as a Git commit (`<rev>^{commit}`) using the local repository; an
  invalid/missing revision, a non-Git repository or an unmaterializable base
  snapshot is the typed error `config.base_unavailable` (exit 2). There is
  **no implicit merge-base**: `--base` is evaluated exactly as resolved;
  callers wanting a merge-base pass `git merge-base HEAD <ref>`. No fetch is
  performed to resolve `--base`.
- **Base snapshot mechanism.** The base commit is materialized to an immutable
  `SourceSnapshot` through the existing `resolve_source_snapshot_at_revision`
  path (`git+file://<repo>?rev=<commit>` plus pinned prefetch materialization;
  `crates/nod-infrastructure/src/nix/cli_evaluator.rs:1118`). Base evaluation
  requires `pinned == true` and an existing snapshot path; **there is no
  fallback to evaluating the current checkout as base** — failure is
  `config.base_unavailable`. This guarantees the base/current tree cannot be
  confused.
- **Candidate source.** The candidate is the current working tree: tracked
  modifications (staged and unstaged) are evaluated; untracked files are
  **not included** in a flake source (matching Git flake source semantics and
  `GitPort::is_dirty` at `crates/nod-infrastructure/src/git/cli_git.rs:62`).
  Use the existing candidate snapshot resolution (`resolve_source_snapshot`,
  line 1101) when it yields a pinned source; otherwise evaluate the checkout
  path with `--no-update-lock-file`. Record `dirty` (tracked/staged changes),
  `untracked_count` (count only, via `git ls-files --others --exclude-standard`;
  no content), `untracked_included: false`, and the resolved snapshot
  revision/digest/pinned state. A dirty tree is visible in the report and is
  never described as a clean commit.
- **Base-equal / no change.** If `--base` resolves to `HEAD` and there are no
  tracked/staged changes (`git status --porcelain --untracked-files=no` empty),
  candidate and base source are identical (untracked files are outside the
  flake source). `config_check` returns a success report with `status:
  no_changes`, `systems: []`, all levels `not_evaluated(base_equal)`, and the
  untracked count; it does not evaluate. `config.base_equal` (17.9) is
  reserved for future operations that require a change; CFG-2 does not emit
  it. A dirty working tree is evaluated even when `--base HEAD`.
- **Paired evaluation model.**
  1. **Base revision observation** — base snapshot evaluated normally (with
     whatever anchor/loader the base commit itself contains).
  2. **Candidate observation** — candidate snapshot evaluated normally.
  3. **Candidate base view (optional)** — if `SurfaceCapabilities.base_view` is
     true (the anchor exposes a loader-disabled view, §7.5/§7.7), evaluate the
     **candidate tree with the loader disabled**. This is the paired base for
     ownership/override proof: it shows hand definitions hidden in the
     candidate by nod `override`/priority (F3, R8). If the capability is false:
     ownership/shadow proof is still computed from base-revision vs candidate
     observations for hand-only paths, but any candidate path with effective
     nod-owned definitions is `unprovable(hand_under_override_unverified)` —
     never `proven` — because a hidden hand definition cannot be observed.
  - If base revision evaluation fails (existing repo error, missing private
    input etc.), the affected systems get `not_evaluated(base_evaluation_failed)`
    with redacted raw detail; candidate-only explain still shows candidate
    observations with paired state `unprovable(base_evaluation_failed)`.
  - The base view is not used to replace the base revision; both are reported
    in diagnostics when they differ.

#### 17.3.2 Evaluator environment, flags and no side effects

- **Selection.** CFG-2 uses the `nix` executable on `PATH`; no automatic
  flavour switching and no `--impure`. Repository-required evaluator
  features/flavours are recorded, and a mismatch that can be established from
  structured environment data is `unprovable(evaluator_incompatible)`; an
  opaque evaluator failure is `not_evaluated(evaluation_failed)` with raw
  detail. `nixConfig` in a flake is **not accepted** (no
  `--accept-flake-config`); `flake_config_accepted` records `false`.
- **Purity / IFD.** Pure evaluation only (`pure: true`, `impure: false`,
  `--impure` never passed). IFD is disabled (`ifd_allowed: false`,
  `allow-import-from-derivation = false`); CFG-2 performs no build. A
  repository that needs IFD fails evaluation and is reported honestly (no
  host build, no silent pass). `unprovable(impure)` is used when an evaluator
  explicitly reports an impure-mode requirement; error text is never parsed
  to infer it.
- **Lock and fetch rules.** Every Nix invocation passes
  `--no-update-lock-file` (and `--no-write-lock-file` as defence); never bare
  `--no-write-lock-file` alone and never `nix flake update`. A stale/missing
  lock fails read-only (`config.lock_unusable`/level 0 `failed` where
  applicable) and is never repaired; `flake.lock` bytes are unchanged after
  every `check`/`explain` invocation, including failures. Only inputs pinned
  by the repository's lock may be fetched; no new locks are computed.
- **Typed query protocol.** `query_protocol_version = 1`; each
  `SurfaceQuery` kind has an explicit infrastructure snippet per supported
  evaluator family. Unknown query kinds/versions return
  `config.query_unsupported` (or `unprovable(query_unsupported)`), never a
  fallback expression string. `EvalEnvironment` is recorded in every report
  and is part of every cache key.
- **No error-message parsing.** Infrastructure captures exit status,
  stdout/stderr and structured probe flags. Status derivation uses typed
  probe results and definition metadata, never substring matching on Nix/Lix
  error text. Raw text is retained only as redacted detail. `tryEval` is
  never the sole validation: option lookup uses explicit attribute traversal
  and shape validation; `tryEval` may wrap only final value forcing, and
  missing-attribute/validation failures are handled explicitly (R7 finding).
- **Bounds.** Proposed constants: per evaluator subprocess timeout 120 s,
  total operation timeout 600 s, evaluator concurrency 2, raw detail cap
  16,384 bytes (tail truncated, `truncated: true`). Timeout kills the child
  and yields `not_evaluated(evaluation_timeout)`/`config.evaluation_timeout`
  (retryable, exit 4). Local CFG-2 does not impose a cgroup memory cap;
  hosted/service evaluation must enforce the §7.9/§10.6 sandbox and memory
  quotas. CFG-2 records the limits in `EvalLimits`.
- **No evaluation side effects.** Only read-only `nix eval`/metadata probes
  run; no `nix build`, `nix develop`, activation, daemon call or nod state
  write. No persistent eval cache is populated (17.2.2); in-memory memoization
  is per invocation and keyed as in 17.3.3.
- **Secret redaction.** Infrastructure redacts before constructing
  `ValueRepr`/`RawDetail`: values/strings matching configured
  `[secrets.backends.<id>].secret_globs` and conservative secret patterns
  (credentials, tokens, keys, password assignments, URL userinfo) become
  `ValueRepr::Redacted`; raw output is redacted and byte-capped; error
  `detail` never carries unredacted text. If the redactor is unavailable or a
  required value cannot be safely redacted, raw output is omitted with
  `raw.omitted_reason = "redaction_unavailable"`, and an `explain` request
  that cannot safely return the requested value returns
  `config.secret_redaction_failed` (3) rather than emitting bytes. Nothing
  secret is written to any cache.

#### 17.3.3 Cache key

`EvalCacheKey` (canonical SHA-256 over canonical JSON, proposed version 1) =
`{ schema_version: 1, surface_id, system, source_digest (pinned narHash or Git
tree hash plus dirty marker), lock_digest (SHA-256 of flake.lock bytes),
environment_digest (canonical hash of EvalEnvironment), query_digest (canonical
SurfaceQuery), query_protocol_version }`. Any commit/tree change changes the
source digest; base and candidate never share an entry; no cross-tenant or
cross-repository reuse. CFG-2 uses only per-invocation in-memory entries (and
may disable them entirely); persistence/distributed cache is deferred (AUG-9).

### 17.4 Proof levels, states and applicability

#### 17.4.1 Levels in CFG-2

| Level / id | CFG-2 behavior | Result basis |
|---|---|---|
| `0_schema_syntax` (`schema_syntax`) | Implemented: base/candidate source resolution, read-only lock preflight, flake/discovery/syntax evaluation; loader parse is covered when evaluation parses it; full intent schema validation is deferred. If candidate contains intent files, a minimal read-only `id`/`scope.systems` scan supports level 1 only; unparseable intent data yields `not_evaluated(intent_schema_deferred)`, not `proven`. | `proven` when both sources are loadable and lock is usable; `failed` on syntax/lock failure; `not_evaluated` where source unavailable. |
| `1_structural` (`structural`) | Implemented **only when** the surface reports `structural_marker` and the anchor marker option (`nod.intents.applied` per §7.1) is present. Checks marker presence and list-of-strings shape on every discovered system, and compares ids to the minimal intent-id/scope scan when readable (out-of-scope systems must report `[]`). Full intent/loader schema is CFG-4. | `not_evaluated(no_anchor)` when absent; `proven` when marker+expected ids match; `failed(marker_mismatch|marker_invalid|intent_parse_failed)`; `not_evaluated(intent_schema_deferred)` when expected ids cannot be read. |
| `2_value_paired` (`value_paired`) | Implemented: paired base-revision/candidate (and candidate base view when owned definitions need it) observations for changed option paths, or `--path` filtered paths; effective values, definitions/origins/priorities/owners, states in §17.4.2; non-serializable values proved at definition level when definitions exist; force the target path. | `proven` when all selected changed paths have complete classified states and no unprovable/conflict; `failed(conflicting|invalid|... )`; `unprovable(reason)`. |
| `3_i2_target_path` (`isolation_target_path`) | Implemented only when `--on <system>` gives an explicit target scope: checks the selected target path(s) are unchanged on every other discovered system. Without `--on` (no explicit scope) the level is `not_evaluated(no_explicit_scope)`. This is a report, not a policy gate in CFG-2. | `proven` if unchanged out-of-scope; `failed` listing changed out-of-scope systems/paths; `unprovable` if out-of-scope systems could not be evaluated; `not_evaluated` otherwise. |
| `3_i3_closure` (`isolation_closure`) | **Deferred:** always `not_evaluated(deferred_cfg4_closure_proof)`. Requires `resolve_closures`/`closure_diff` and mandatory source/cross-system attribution (§7.7, §11.4); not part of the read-only interactive slice. | `not_evaluated` in CFG-2. |
| `4_full_systems` (`full_systems`) | **Deferred:** always `not_evaluated(level4_deferred)`. Full toplevel/drvPath evaluation, assertions/warnings, background execution and plan reuse are deferred because R4 shows 12–29 s/host warm and IFD bootstraps; CFG-2 reports the limitation rather than claiming completeness. | `not_evaluated` in CFG-2. |

Overall `CheckReport.status` is computed only from levels applicable to the
invocation: level 0, level 2, I2 when `--on` is set, and level 1 when a marker
is present; deferred levels do not make a report `unprovable`. `failed` if
any applicable level is `failed` (including a system with a conflict/invalid
or syntax failure); `unprovable` if some applicable check is `unprovable` or
a discovered system is `not_evaluated` for evaluation/impurity/IFD/origin
reasons; `not_evaluated` if no applicable check ran; `proven` if all
applicable checks were `proven` and there is at least one discovered system;
`no_changes` per 17.3.1. No report is `proven` if any selected system failed,
was skipped, or lacks required origin/base-view evidence.

#### 17.4.2 State derivation (pure domain from paired observations)

Inputs per system/path: base-revision observation, candidate observation,
optional candidate base-view observation (loader disabled), descriptor,
owner classification (`Nod` when the definition's origin is inside the
configured intents directory; `Hand` otherwise; `Unknown` if origin is
unavailable). Value equality is JSON equality for serializable values; for
non-serializable values definition equality (owner/file/priority/effective
set) is used and the proof is definition-level.

| State | Rule |
|---|---|
| `effective_sole` | Candidate has exactly one effective definition (or one winning definition for the path); value is defined; no paired overrule/shadow/conflict applies. |
| `effective_merged` | Candidate has multiple effective definitions merged by a mergeable strategy and evaluation yields a value; no conflict. |
| `effective_default` | Candidate has no effective definition at the declared option (default/absent value observable); used for explain of defaults and for removals. |
| `already_set` | Base exists and candidate effective value equals base effective value; candidate has a definition; `change` is `unchanged` when definitions/value match or `modified` when a definition was added/changed without altering the effective value. |
| `overrules_hand{files, shadowed_hand}` | Candidate's winning effective definition is `Nod`; a `Hand` definition that was effective in the paired base (base revision and/or candidate base view) is not effective in candidate; `files` lists those hand origins. `shadowed_hand = true` when the hand definition is visible in the candidate base view (a hand edit under a nod override, §7.6/§11.1 case 15); this flag is required so that case is never silent. |
| `shadowed{files, priority}` | Candidate contains at least one `Nod` definition for the path, but the effective/highest-priority definition is `Hand`; `files` lists the winning hand origins and `priority` its effective priority (for example a hand `mkForce` at 50 against a nod `set` at 100). The nod request is not effective. |
| `conflicting{files}` | Structured definition metadata shows two or more definitions at the same winning priority on a non-mergeable path, or the value probe fails while equal-priority competing definitions are present; `files` are known origins (empty only if `OriginStatus.available = false`, never guessed). |
| `invalid{type_name}` | A structured type/shape probe (adapter/descriptor) reports a type mismatch; `type_name` comes from the descriptor. An opaque evaluator failure that cannot be structurally attributed is **not** labeled `invalid`: it is `not_evaluated(evaluation_failed)`/`unprovable`. |
| `unprovable{reason}` | Required evidence is absent: `hand_under_override_unverified` (no base view with effective nod definitions), `origin_unavailable` (needed definitions/files missing and value unserializable), `base_evaluation_failed`, `candidate_evaluation_failed`, `impure`, `ifd_unavailable`, `evaluator_incompatible`, `timeout`, `option_not_declared`. |

Change kind is derived separately: `added`, `modified`, `removed`, `unchanged`
or `unknown` (when an observation is unavailable). A removed hand definition
is a real change (`change: removed`, candidate `defined: false`, state
`effective_default` or candidate default observation); it is not dropped.
For paths with no candidate and no base definition, no change is emitted.

Conflict detection forces the target path; conflicts in unreferenced options
are caught by the per-path probe in level 2 (R2 minor finding), not by relying
on system toplevel evaluation. `tryEval` results never distinguish conflict
from type/other errors by themselves; only structured metadata/type probes
assign `conflicting`/`invalid`.

### 17.5 Surfaces, discovery and explain behavior

- **Surface model.** `surface_id` is an open string (ADR-063); the CFG-2
  slice includes one adapter, `"nixos"`, in infrastructure. It discovers
  `nixosConfigurations.<name>` systems (same host set as `EvaluatorPort::
  discover_hosts`, but through typed `SurfaceAdapterPort`). When
  `--surface`/JSON `surface` is omitted, the application selects the single
  registered adapter from the registry (the NixOS adapter in CFG-2) without
  naming it in core; requesting any other id returns
  `config.unsupported_surface` (3). No surface id, attribute name or option
  name is hardcoded in domain/application.
- **Unsupported surfaces and hidden systems.** Home Manager (standalone or
  nested), nix-darwin, non-flake/project-expression adapters, flake
  outputs/devshells/tests/images and generated frameworks are not evaluated
  in CFG-2; they are named in `CoverageSummary.unsupported_surfaces`/
  `limitations`, never silently treated as absent. The NixOS adapter may
  inspect flake output attribute names for other surface-shaped outputs and
  list them as unsupported without evaluating them; absence of a listed name
  is not a completeness claim. Hidden systems only
  reachable through a project expression are not discovered; coverage records
  `hidden_systems: "not_discovered"` and limitation
  `hidden_systems_not_discovered`. Hidden/non-discoverable systems are never
  claimed covered; per-system non-evaluable systems (`nixosConfigurations`
  entries that fail evaluation) are kept and reported `not_evaluated`.
  No systems discovered → `config.no_systems` (2).
- **`--on <system>`.** Optional system-name filter on both operations.
  Unknown system → `config.system_not_found` (2) with the name in details.
  With `--on`, other discovered systems are still evaluated for reach/I2
  where required; they are not silently removed from coverage.
- **Explain lookup and ambiguity.** Exact `OptionPath` lookup only; no
  natural-language resolution and no fuzzy suggestions in CFG-2. CLI paths
  are dot-separated with optional double-quoted segments (JSON string
  escapes; split only on unquoted dots; empty segments rejected as
  `config.invalid_path`). JSON inputs use segment arrays. If no exact option
  exists, the longest declared prefix with `value_paths_allowed = true`
  (freeform/`attrsOf`) resolves to a `ValuePath`; otherwise
  `config.option_not_found` (2) with `{path, system}` details.
  `config.ambiguous_option` is reserved for a future resolver and is never
  emitted by CFG-2. When `--on` selects a system without the option, return
  `config.option_not_found`; without `--on`, systems lacking it are listed
  individually as `not_evaluated(option_not_declared)`.
- **Explain value, origins and waterfall.** Per selected system report
  `observed` value (or `ValueRepr` reason/redaction), `defined`, descriptor
  subset, effective priority, origin status, and definitions sorted strongest
  first (priority ascending, then file/module) with `effective` marking the
  winning definition(s). Files are normalized to repository-relative paths
  when derivable from the snapshot origin; otherwise the adapter's path plus
  `OriginStatus` is reported. `owner` is `Nod` only for definitions under the
  configured intents directory; all other originated definitions are `Hand`;
  without origin metadata it is `Unknown` and `origin_status.available =
  false`. Missing origin (`per_instance_origin = false` or absent
  `definitionsWithLocations`) produces `origin_unavailable`; explain still
  shows the effective value when available but marks the state
  `unprovable(origin_unavailable)` when a definition-level claim is needed
  and never guesses files or priority.
- **Reach.** Explain evaluates the queried path on every discovered system
  of the surface (or all systems when `--on` is omitted) and reports
  `defined_on`, `effective_on` and `not_evaluated` entries. Per-system
  failures/timeouts are listed in `not_evaluated`, never omitted; reach is
  limited to discovered systems and says so in coverage. `--on` still
  computes reach across all discovered systems; the selected system has the
  detailed observation. If reach evaluation exceeds the budget, remaining
  systems are `not_evaluated(timeout)` and the report says so (no partial
  claim as complete).
- **Explain and base.** Without `--base`, explain performs candidate-only
  observation and only emits candidate-applicable states (`effective_sole`,
  `effective_merged`, `effective_default`, `invalid`, `unprovable`); it does
  not claim `overrules_hand`/`shadowed`/`already_set` without a paired base.
  With `--base`, paired evaluation per 17.3 adds those states and
  `base_observation`; base failure is `unprovable(base_evaluation_failed)`
  while candidate observation remains visible. Explain never requires an
  intent file or anchor.
- **Raw detail.** `--raw`/JSON `raw: true` includes per-system redacted
  `RawDetail` (value/definition Nix output and localised probe detail, capped
  and redacted; `omitted_reason` when unavailable). Without `--raw` raw
  detail is absent. Raw text is never the primary error/state; state/code/
  failure text comes from typed results. `nix` option metadata is untrusted
  display data (escaped; never interpreted as instructions).
- **Rule hints / brings.** `brings`/side-effect hints, rule hints and
  recommended paths are deferred (IDEA-04/CFG-4); CFG-2 does not invent
  them. Explain reports only evaluated value/definitions/states/reach.

### 17.6 CLI surface, flags, exit codes and policy classification

Existing commands checked before choosing names:

- `nod check` is the repository quality gate (`nixfmt` + `deadnix` + `statix`;
  `src/config/options.rs:420`, `src/main.rs:492`, `src/commands/cli_policy.rs:92`)
  and is **not** reused, aliased or changed.
- `nod config` is the ADR-031 effective operational configuration
  (`src/config/options.rs:768`, `src/commands/config.rs`, classified as
  `cli_config` at `src/commands/cli_policy.rs:191`). It has no subcommands
  today. Bare `nod config` remains unchanged.
- `nod explain` is free but is **not** added: one canonical command surface
  avoids a second entry point and keeps policy classification single.

Proposed CLI (Clap subcommands under the existing `config` command; new
`ConfigCommands` enum in `src/config/options.rs` with an optional subcommand
on `Commands::Config`, so bare `nod config` keeps its current behavior):

```text
nod config check [--flake PATH] [--base REV] [--on SYSTEM] [--path OPTION]...
                 [--surface ID] [--raw]
nod config explain <OPTION> [--flake PATH] [--base REV] [--on SYSTEM]
                  [--surface ID] [--raw]
```

- Global flags remain global: `--json`, `--json-stream`, `--verbose`,
  `--quiet`, `--color`, `--log-format`, `--policy` (and `NOD_POLICY`,
  `NOD_CONFIG`, etc.). `--json-stream` is rejected as `invalid_input` (exit
  2) because both operations declare `streaming_events: false`.
- Defaults: `--flake .`; `check --base HEAD`; `explain` has no base unless
  given; `--surface` omitted selects the single registered adapter (NixOS in
  CFG-2); no `--on` means all discovered systems; no `--path` on check means
  all changed option paths; `--raw` defaults off. `--no-raw` is not added
  (raw is opt-in); global `--verbose` affects stderr diagnostics only.
  `--path` and `--surface` are proposed additions; `--path` repeats and maps
  to `paths: [[segments]]`; `--on` maps to JSON `system`.
- `check` accepts `--path` as a filter over changed paths: if no requested
  path exists on any selected system, return `config.option_not_found` (2);
  otherwise paths that do not exist on a given system are reported as
  `not_evaluated(option_not_declared)` if requested. `explain` requires the
  positional option and returns `config.option_not_found` when absent.
- **Exit codes (check):** 0 when the report `status` is `proven` or
  `no_changes`; 1 when analysis completed with `failed` or `unprovable`
  (the success envelope with the typed report is still printed, like a linter
  check — `ok: true` means the operation ran, `report.status` is the
  verdict); 2 invalid input/config/not found/feature disabled; 3 policy
  refusal or `config.unsupported_surface`; 4 unavailable/timeout/evaluator
  incompatibility. **Exit codes (explain):** 0 when lookup succeeded and a
  report is returned (including per-system `unprovable` states); 2
  invalid/not found/config; 3 policy refusal/unsupported surface; 4
  unavailable/timeout/incompatibility; 1 evaluation failure when no report
  can be returned. Existing `ApiError::exit_code` mapping
  (`crates/nod-application/src/contract.rs:478`) is reused via the new error
  codes in 17.9; a narrow check-status exit override lives in
  `src/commands/config_check.rs`/`main.rs` and does not alter the envelope.
- **Machine mode:** `--json` prints exactly one `Envelope` on stdout with
  operation `config_check` or `config_explain`; all logs/diagnostics go to
  stderr; no interactive prompt; human output renders the same report
  without machine-only fields being guessed. Human wording is
  presentation (Designer-owned), not normative here.
- **Policy classification:** `Commands::Config { command: Some(
  ConfigCommands::Check{..}), .. }` classifies as
  `AlreadyEnforced { capability: "config_check", mechanism:
  "catalog_operation" }`; `Explain` likewise with `config_explain`; bare
  `Commands::Config { .. }` stays `cli_op(cli_ops::CONFIG)`. No new `cli_*`
  capability is added (in particular not `cli_check`/`cli_explain`). The
  exhaustive tests in `src/commands/cli_policy.rs`
  add both leaves; `operation_id` returns the catalog ids; the handlers call
  authorization themselves with empty host list.
- **`operation_id` / dispatch.** New `CapabilityId::ConfigCheck` and
  `ConfigExplain` (17.7) drive dispatch/JSON `operation`; CLI subcommands go
  through the catalog handlers, not a second implementation.
- **Feature disabled behavior:** because the subcommands are compiled into
  Clap, invoking them with the flag off returns typed `config.feature_disabled`
  (exit 2) before any evaluation; they are documented as experimental. The
  machine-facing catalog/MCP surface is omitted entirely when disabled
  (17.8). No `--enable` CLI flag or environment override exists in CFG-2.

### 17.7 Catalog, MCP, API, schemas, policy/audit/event integration

#### 17.7.1 Catalog operations (proposed)

Add to `crates/nod-application/src/catalog.rs` (single source of truth; no
second tool list): `CapabilityId::ConfigCheck => "config_check"` and
`CapabilityId::ConfigExplain => "config_explain"`; add
`CapabilityGroup::Config`; add optional `feature: Option<&'static str>` to
`CapabilitySpec` (existing entries `None`; both new entries
`Some("config_layer")`) and an enabled-feature-aware descriptor/tool filter.
`catalog()` still returns all specifications for schema snapshots and
exhaustive dispatch tests; `enabled_descriptors(&FeatureSet)`/
`enabled_specs` filter what is advertised. Operation rows:

| Field | `config_check` | `config_explain` |
|---|---|---|
| Title | Check configuration change | Explain configuration option |
| Effect | `read_only` | `read_only` |
| Scope | `none` (no fleet host selector; `--on` is a system name inside the report) | `none` |
| Idempotency | `pure` | `pure` |
| `open_world` | `true` (Nix evaluation/store/locked inputs) | `true` |
| `long_running` | `true` | `true` (reach across discovered systems) |
| `streaming_events` | `false` | `false` |
| `mcp_exposed` | `true` | `true` |
| `required_node_capabilities` | `["exec.eval"]` | `["exec.eval"]` |
| Approval | `ApprovalTargetPolicy::unsupported()` | same |
| Handler | `operations::config::config_check` | `operations::config::config_explain` |
| Input / output | `ConfigCheckInput` / `ConfigCheckOutput` | `ConfigExplainInput` / `ConfigExplainOutput` |

MCP: both are MCP tools with the catalog id/name and derived annotations
(`read_only_hint: true`, `destructive_hint: false`, `idempotent_hint: true`,
`open_world_hint: true`); they appear in `nod mcp --read-only` (`Effect::
ReadOnly`) **only when the feature is enabled**. `nod mcp` currently exposes
59 tools / 30 read-only (`src/commands/mcp.rs` tests); with the flag off
those counts and the 60-operation catalog remain unchanged, with the flag on
they become 61 MCP tools / 32 read-only and 62 catalog operations. The
existing assertions in `crates/nod-application/src/catalog.rs:1811`,
`operations/capabilities.rs:44`, `operations/dispatch.rs` and
`src/commands/mcp.rs:544` are updated to be feature-aware (default-off keeps
the old counts; enabled adds the two). Tool call while disabled returns an
error envelope with `config.feature_disabled`.

API/daemon: no daemon control method, node capability or socket route is
added in CFG-2; catalog operations run through the local application service
and CLI/MCP adapters only. `nod-engine/src/wiring.rs` loads the feature set
from `.nod.toml`, constructs the config-layer service (source port, NixOS
adapter, in-memory cache, redactor) and binds it in `AppContext`; handlers
call `OperationsContext::authorize(capability, &[], now())`
(`crates/nod-application/src/operations/mod.rs:359`) with the empty host
list. Policy v1 can allow/deny by capability only (F13); if a matched rule
returns `require_approval`, CFG-2 fails closed with
`policy.approval_required` (exit 3) and consumes no approval. Policy v2
option-path/surface matching is deferred to CFG-5 (17.11); CFG-2 does not
claim path-level policy. No approval/plan hash fields are accepted.

Audit/events: CFG-2 performs no audit record write and emits no event/stream
records (consistent with existing read-only operations/CLI; no daemon or
state directory is required). Audit of read-only config operations and event
progress are CFG-5/background-proof work; the report itself is the result.
`audit_cli_command` only audits mutating CLI-only commands
(`src/commands/cli_policy.rs:356`) and the subcommands are catalog operations,
so no hidden audit side effect occurs.

#### 17.7.2 DTOs and schema snapshots

Inputs derive `JsonSchema`, `Serialize`, `Deserialize` and
`#[serde(deny_unknown_fields)]`:

- **`ConfigCheckInput`**: `base: Option<String>` (JSON `base`; default
  `HEAD`), `surface: Option<String>` (omitted selects the single registered
  adapter), `system: Option<String>` (CLI `--on`), `paths:
  Vec<Vec<String>>` (default empty; each inner array is an option path
  segment list), `raw: bool` (default false).
- **`ConfigExplainInput`**: `option: Vec<String>` (required, segments),
  `surface: Option<String>`, `system: Option<String>`, `base:
  Option<String>`, `raw: bool` (default false).
- Outputs: **`ConfigCheckOutput { report: CheckReport }`**,
  **`ConfigExplainOutput { report: ExplainReport }`**.

`CheckReport` fields: `schema_version: u32` (1), `status: CheckStatus`
(`no_changes|proven|failed|unprovable|not_evaluated`), `base: SourceSummary`,
`candidate: SourceSummary`, `base_view: { available: bool, used: bool,
reason: Option<String> }`, `environment: EvalEnvironment`, `limits:
EvalLimits`, `coverage: CoverageSummary`, `proof: ProofLevels`, `systems:
Vec<SystemCheckReport>`.

`ExplainReport` fields: `schema_version: u32` (1), `path: ConfigPath`,
`descriptor: Option<OptionDescriptor>`, `source: SourceSummary`, `base:
Option<SourceSummary>`, `environment: EvalEnvironment`, `limits:
EvalLimits`, `coverage: CoverageSummary`, `reach: ReachReport`, `systems:
Vec<SystemExplainReport>`.

Shared field shapes (all JSON; no secret fields):

- `ConfigPath { kind: "option"|"value", option: [string], below: [string] }`.
- `SourceSummary { revision: string, source_path: string, digest: string|null,
  pinned: bool, dirty: bool, tree: string|null, untracked: { count: u32,
  included: false } }`.
- `CoverageSummary { surface_id: string, discovered_via: string,
  hidden_systems: "not_discovered"|"project_expression",
  unsupported_surfaces: [string], limitations: [string] }`.
- `EvalEnvironment` fields as 17.2.1; `EvalLimits { query_timeout_secs: u64,
  total_timeout_secs: u64, concurrency: u32, raw_max_bytes: u64 }`.
- `ProofLevels { schema_syntax: ProofResult, structural: ProofResult,
  value_paired: ProofResult, isolation_target_path: ProofResult,
  isolation_closure: ProofResult, full_systems: ProofResult }` where
  `ProofResult` is tagged: `{status:"proven"}`; `{status:"failed", failures:
  [ProofFailure]}`; `{status:"unprovable", reason: ProofReason}`;
  `{status:"not_evaluated", reason: ProofReason}`. `ProofReason { code:
  string, detail: string|null }`; `ProofFailure { code: string, detail:
  string, system: string|null, path: ConfigPath|null }`.
- `SystemRef { surface_id: string, name: string, closure_attr: string }`.
- `SystemCheckReport { system: SystemRef, status: CheckStatus, proof:
  ProofLevels, changes: [PathChange] }`.
- `PathChange { path: ConfigPath, descriptor: OptionDescriptor|null, state:
  DerivedState, change: "added"|"modified"|"removed"|"unchanged"|"unknown",
  base: ObservationSummary|null, candidate: ObservationSummary|null }`.
- `OptionDescriptor { type_name: string, structured: bool, read_only: bool,
  merge_strategy: string, destructive: bool, privileged: bool,
  value_paths_allowed: bool, description: string|null }`.
- `ObservationSummary { defined: bool, value: ValueRepr, definitions:
  [Definition], effective_priority: i64|null, origin_status: OriginStatus }`;
  `OriginStatus { available: bool, reason: string|null, per_instance: bool }`.
- `ValueRepr` tagged: `{kind:"json", value:<json>}` or `{kind:
  "unserializable"|"function"|"derivation_without_name"|"unavailable"|
  "redacted", reason: string|null}`.
- `Definition { file: string|null, module: string|null, priority: i64|null,
  strength: "force"|"normal"|"default"|"unknown", owner: "nod"|"hand"|
  "unknown", effective: bool, value: ValueRepr|null }`.
- `DerivedState` tagged `kind` with the payload fields from 17.2.1
  (`files`, `priority` for `shadowed`, `shadowed_hand` for `overrules_hand`,
  `type_name` for `invalid`, `reason: ProofReason` for `unprovable`).
- `ReachReport { defined_on: [string], effective_on: [string], not_evaluated:
  [{system: string, reason: ProofReason}] }`.
- `SystemExplainReport { system: SystemRef, status: CheckStatus, state:
  DerivedState, observation: ObservationSummary|null, base_observation:
  ObservationSummary|null, raw: RawDetail|null }`.
- `RawDetail { text: string, redacted: bool, truncated: bool,
  omitted_reason: string|null }` (only populated when `raw: true` and
  redaction succeeded; never contains secret values).

Committed snapshots (generated by `UPDATE_SCHEMAS=1 cargo test --test
schema_snapshots`, `tests/schema_snapshots.rs`):

- `docs/reference/schemas/config_check.input.json`
- `docs/reference/schemas/config_check.output.json`
- `docs/reference/schemas/config_explain.input.json`
- `docs/reference/schemas/config_explain.output.json`

`node-config.schema.json` and the existing 60 operation schemas are unchanged
(additive only). No DTO contains environment variables, argv, secret
backends, credentials or unredacted raw text; schemas describe `ValueRepr`
and `RawDetail` as redacted-capable.

### 17.8 Feature gate and configuration

- **Authoritative flag (proposed): `.nod.toml`**

  ```toml
  [config_layer]
  enabled = true                 # default false
  intents_dir = "nod/intents"    # optional, default "nod/intents"
  ```

  Add `TomlConfigLayer { enabled: bool, intents_dir: Option<PathBuf> }` with
  `#[serde(deny_unknown_fields)]` to `crates/nod-infrastructure/src/config/
  toml_config.rs` and `#[serde(default)] pub config_layer: TomlConfigLayer`
  to `TomlConfig` (currently strict at line 164; parsing is `TomlConfigStore::
  parse` at line 377). Unknown keys anywhere (including under `[config_layer]`)
  remain hard config errors (exit 2). `intents_dir` must be relative, non-empty
  and free of `..`/absolute paths; default `nod/intents`. Ownership
  classification uses this configured prefix; no path is hardcoded in
  domain/application. Existing `.nod.toml` files without the section parse
  unchanged with `enabled = false`.
- **Feature resolution.** Wiring loads the project config via the existing
  `.nod.toml` discovery (`TomlConfigStore::new(flake_path)`) and builds a
  `FeatureSet` (proposed type; `config_layer` present only when
  `enabled = true`). `AppContext`/`OperationsContext` carry the set;
  `CapabilitySpec.feature` filters `capabilities_list`, MCP `tools/list` and
  MCP `tools/call`; CLI `check`/`explain` subcommands also consult it.
  No environment variable, CLI flag, JSON input field or NixOS module option
  can enable it in CFG-2; there is no second gate.
- **No NixOS module / NodeConfig key in CFG-2.** The slice is repository-local,
  requires no daemon, and `.nod.toml` is the only repository config read by
  local CLI/MCP; therefore `crates/nod-domain/src/node_config.rs`,
  `node-config.schema.json` and `modules/nixos/default.nix` are not changed.
  If CFG-5 exposes the operations through daemon/control or needs a node
  capability, it adds a `NodeConfig` `[config_layer] enabled` field (default
  false) mirrored as `options.nod.node.configLayer.enabled` in the module and
  a capability/feature label; that is explicitly deferred, not claimed now.
- **Configuration reference.** When implemented, add a `[config_layer]` row to
  the `.nod.toml` table in `docs/reference/configuration.md` (next to
  `[defaults]`/`[fleet]`/`[runtime]`), documenting off-by-default, strict
  unknown-field rejection and `intents_dir`; `docs/agent-guide.md` (embedded
  as `nod://guide`) documents the commands/catalog after implementation.
- **Disabled behavior.** `capabilities_list` and MCP list omit the two
  operations; MCP direct calls and CLI invocations return
  `config.feature_disabled` (2) before evaluation; no adapter, source,
  redactor or evaluation work runs. `nod config` bare and `nod check` are
  unaffected.

### 17.9 Errors and stable codes

Proposed `NodError::ConfigLayer { code: String, detail: String }` in
`crates/nod-domain/src/errors.rs` with constructor
`NodError::config_layer(code, detail)`, mapped in
`crates/nod-application/src/contract.rs` by a stable code table (no new
`ErrorKind` values; reuse `Config|InvalidInput|NotFound|Refused|Evaluation|
Capability|Timeout` and existing exit codes). Raw Nix text is never the
primary `message`/`detail`; vector/exit mapping:

| Code | ApiError kind | Exit | Retryable | Trigger |
|---|---|---|---|---|
| `config.feature_disabled` | `config` | 2 | no | `[config_layer] enabled` is false/absent (CLI/MCP/call) |
| `config.unsupported_surface` | `refused` | 3 | no | surface id not implemented in CFG-2 (or non-NixOS surface requested) |
| `config.invalid_path` | `invalid_input` | 2 | no | malformed path/segment/quoting |
| `config.option_not_found` | `not_found` | 2 | no | exact option/value path not declared (details `{path, system?}`) |
| `config.ambiguous_option` | `invalid_input` | 2 | no | reserved for a future resolver; never emitted in CFG-2 |
| `config.system_not_found` | `not_found` | 2 | no | `--on` system not discovered |
| `config.no_systems` | `not_found` | 2 | no | no systems discovered on the surface |
| `config.base_unavailable` | `config` | 2 | no | base ref not resolvable, non-Git repo, base snapshot not pinned/materializable |
| `config.base_equal` | `config` | 2 | no | reserved for a future change-requiring operation; CFG-2 returns `no_changes` report instead |
| `config.lock_unusable` | `config` | 2 | no | read-only lock/materialization preflight fails (`explain` error; `check` level 0 `failed` code) |
| `config.query_unsupported` | `capability` | 4 | no | typed query/protocol version not supported by adapter/evaluator |
| `config.impure` | `refused` | 3 | no | evaluation requires impure mode (precondition; never passed `--impure`) |
| `config.ifd_unavailable` | `capability` | 4 | no | IFD required and disabled by precondition; otherwise honest `not_evaluated(evaluation_failed)` |
| `config.evaluator_incompatible` | `capability` | 4 | no | selected evaluator flavour/features cannot satisfy a known requirement |
| `config.evaluation_timeout` | `timeout` | 4 | yes | per-query/total deadline elapsed; child killed |
| `config.evaluation_failed` | `evaluation` | 1 | no | evaluation failure that prevents returning an explain report / level-0 check report |
| `config.secret_redaction_failed` | `refused` | 3 | no | requested value/raw output cannot be safely redacted; refuse rather than leak |
| `config.invalid_result` | `internal` | 1 | no | adapter returned malformed observation (programming/contract error) |

Existing `policy.denied`, `policy.window_closed`, `policy.max_hosts` and
`policy.approval_required` keep their kinds/exit 3; `invalid_input` (serde
unknown fields/paths) stays `invalid_input` exit 2. Proof failures/reasons are
stable codes inside `ProofFailure`/`ProofReason` (not `NodError`):
`base_evaluation_failed`, `candidate_evaluation_failed`, `base_equal`,
`no_anchor`, `no_explicit_scope`, `intent_schema_deferred`, `marker_mismatch`,
`marker_invalid`, `intent_parse_failed`, `impure`, `ifd_unavailable`,
`evaluator_incompatible`, `timeout`, `origin_unavailable`,
`hand_under_override_unverified`, `option_not_declared`, `unserializable`,
`conflicting_definitions`, `invalid_type`, `deferred_cfg4_closure_proof`,
`level4_deferred`, `redaction_unavailable`. The CLI check-exit rule uses
`report.status` (17.6), not an error code.

### 17.10 Testing and acceptance

Acceptance means real tests exist and pass; no item may be claimed from this
contract alone. Proposed test locations: domain unit/property tests
(`crates/nod-domain/src/config_layer.rs`,
`crates/nod-domain/tests/config_layer_properties.rs`), application tests with
fake `SurfaceAdapterPort` (`crates/nod-application/src/use_cases/*`,
`crates/nod-application/tests/config_layer_service.rs`), infrastructure
contract + real-Nix fixture tests
(`crates/nod-infrastructure/src/config_layer/*`,
`crates/nod-infrastructure/tests/config_layer_integration.rs`), CLI/MCP/
schema contract tests (`tests/config_cli.rs` or `tests/cli_contract.rs`,
`tests/mcp_server.rs`, `tests/schema_snapshots.rs`), and feature-gate/module
fixture checks (`tests/cli_contract.rs`, existing `flake.nix` module-eval only
if a module change is later made). **No VM is required for CFG-2**: it is
local read-only evaluation with no daemon activation; full-system/closure VM
verification arrives with level 4/I3. Verification-matrix row to add when
implemented:

`| CFG-2 read-only config check/explain (off by default) | Off-by-default [config_layer] gate; paired base/candidate observations; states effective/default/already-set/overrules-hand/shadowed/conflicting/invalid/unprovable; I2 explicit-scope check; deferred I3/level 4; honest not_evaluated/unprovable; no writes/lock/build/daemon/audit; redaction; explain waterfall/reach/ValuePath; catalog/MCP/schema/CLI contract | crates/nod-domain/src/config_layer.rs, crates/nod-domain/tests/config_layer_properties.rs, crates/nod-application/src/operations/config.rs, crates/nod-application/tests/config_layer_service.rs, crates/nod-infrastructure/src/config_layer/*, crates/nod-infrastructure/tests/config_layer_integration.rs, tests/{config_cli,cli_contract,mcp_server,schema_snapshots}.rs, docs/reference/schemas/config_{check,explain}.{input,output}.json |`

Concrete CFG-2 acceptance tests (each named by behavior, not by repository):

1. **Paired hand change.** Base hand module scalar/list/attrset value vs
   candidate edit: check reports `modified` with old/new values, definitions,
   files/priorities, state `effective_sole`/`effective_merged`, overall
   `proven`, exit 0; explain shows the same waterfall.
2. **Already set / no effect.** Candidate sets the same effective value (or
   adds a non-winning definition with same result): state `already_set`, no
   false failure; identical clean tree returns `no_changes` and does not
   evaluate; `base_equal` reserved code not emitted.
3. **Equal-priority conflict (R2 case 03/F4).** Two definitions on a
   non-mergeable path at the same priority: target-forced probe detects
   `conflicting{files}`, level 2 `failed`, check exit 1, candidate/base
   exports show both files; no `proven`.
4. **Shadowing / override (R8/F3).** With a fixture anchor supporting base
   view and a nod definition at priority 50 over a candidate hand definition:
   state `overrules_hand{files}` with `shadowed_hand: true`, hand edit is
   detected even though candidate metadata hides it; with a hand `mkForce`
   (50) against nod `set` (100): `shadowed{files, priority: 50}`; without
   base view and with effective nod definitions: level 2
   `unprovable(hand_under_override_unverified)`, never `proven`.
5. **Hand change under override detection across base commits.** A hand
   edit hidden by an override that exists in both base and candidate is
   found via candidate base view and reported; a hand edit on a path without
   nod definitions is found via base-revision pairing.
6. **Missing origin.** Adapter with `per_instance_origin = false` /
   absent definitions metadata: explain reports `origin_status.available =
   false`, `origin_unavailable`, empty/unknown files and no guessed priority;
   definitions proof is `unprovable` where required, never guessed.
7. **Hidden / non-evaluable systems.** A failing system returns
   `not_evaluated(candidate_evaluation_failed)` (with redacted raw detail)
   and appears in `systems`/`reach.not_evaluated`; no systems →
   `config.no_systems`; hidden-system limitation recorded in coverage; a
   requested non-NixOS surface → `config.unsupported_surface`.
8. **Dirty tree, untracked files and base ref.** Dirty tracked edit is
   evaluated and `dirty: true`; untracked file is excluded, counted and
   `untracked_included: false`; missing/invalid `--base` →
   `config.base_unavailable`; base missing/unpinned snapshot never falls back
   to checkout; base evaluation failure is per-system
   `not_evaluated(base_evaluation_failed)`.
9. **Lock and no side effects.** After successful and stale-lock failures,
   `flake.lock` bytes (and repository status) are unchanged; no build/nix
   derivation evaluation, no state-dir/audit/cache file is created; `--raw`
   off omits raw; `--raw` on returns redacted/capped detail.
10. **Secret redaction.** Sentinel secret values (in value, definition value,
    raw Nix output, error detail) never appear in JSON, human, stderr, MCP
    result or any file; redacted marker/reason shown; redactor unavailable
    fails closed for explain with `config.secret_redaction_failed` and omits
    raw.
11. **Feature gate off/on.** `.nod.toml` absent/`enabled=false`: CLI
    `config_check`/`explain` → `config.feature_disabled` exit 2; catalog
    `capabilities_list` 60 ops (no config ops), MCP 59 tools/30 read-only; no
    evaluation process spawned. `enabled=true`: catalog 62 ops, MCP 61 tools/
    32 read-only, schemas/annotations present. Unknown key under
    `[config_layer]` is a config error; invalid `intents_dir` rejected; no
    daemon/node config required (run with empty HOME/state manifest).
12. **Schema/CLI/MCP contracts.** All four schema snapshots match committed
    files; inputs reject unknown fields; `--json` one envelope with
    `operation: "config_check"|"config_explain"`; `--json-stream` rejected;
    check exit 0/1/2/3/4 mapping; explain exit mapping; `nod check` still
    runs the quality gate and bare `nod config` still shows runtime config;
    CLI policy classification samples include both leaves as catalog-enforced.
13. **Policy.** Deny `config_check`/`config_explain` via v1 policy (including
    host-scoped rule not matching empty host list) → `policy.denied` exit 3
    before evaluation; allow → proceeds; `require_approval` →
    `policy.approval_required`; no approval consumed; no audit entry; MCP
    `--read-only` includes both only when feature enabled; no double
    authorization.
14. **Explain semantics.** Exact option path, dotted/quoting parsing,
    `ValuePath` below freeform/`attrsOf` with definition-level proof only,
    descriptor/flag exposure, waterfall strongest-first, reach across all
    discovered systems with per-system failures listed, `--on` detail plus
    reach, option not found/`invalid_path` errors, no fuzzy suggestions,
    `ambiguous_option` never emitted; explain works without base/intents;
    with `--base` paired states/base observation appear; base failure keeps
    candidate observation and marks paired state unprovable.
15. **Proof-level applicability.** No anchor → level 1 `not_evaluated(no_anchor)`;
    anchor fixture marker correct/mismatch → proven/`failed(marker_mismatch)`;
    marker with unreadable intent id/scope scan →
    `not_evaluated(intent_schema_deferred)`; I2 with `--on` proves unchanged
    out-of-scope and fails listing changed systems; I2 without `--on` is
    `not_evaluated(no_explicit_scope)`; I3/level 4 always
    `not_evaluated(deferred...)` and excluded from overall status; no false
    `proven` in any unprovable case.
16. **Domain properties.** State derivation truth table (each state requires
    its evidence; `overrules_hand` needs base hand effective + candidate nod
    effective; `shadowed` needs nod def present + hand winner; conflict needs
    equal-priority non-mergeable definitions; unprovable cannot become
    proven); path parsing; proof aggregation monotonicity; redaction
    idempotence/sentinel absence; deterministic report ordering (systems,
    paths, definitions sorted).
17. **Fixture-class conformance.** Synthetic repositories cover: hand-only
    flake without nod artifacts (no intent required); freeform/`attrsetOf`
    value path; `attrsOf submodule` with per-instance origin unavailable when
    capability false; scanned-module/framework layout with no hardcoded
    assumptions; dirty worktree; failing system; anchor marker fixture. No
    `nixfiles`/nine-repo names in shipped production code or tests tied to
    live repos (synthetic fixtures only, per §11.2).
18. **No regression.** Existing 60 catalog operations/schema snapshots,
    `nod check`, `nod config`, `nod eval`, `EvaluatorPort` and module-eval
    checks remain unchanged; feature off preserves existing counts and
    behavior.

### 17.11 Compatibility, deferrals and open questions

**Migration/compatibility.** Additive only: no changes to existing catalog
operations/schemas, `.nod.toml` files without the section, NodeConfig,
module options, state files, intents, loader/anchor, Git behavior or
deployment pipeline. No state/schema migration; feature disabled by default;
enabling is one optional `.nod.toml` section. Implementation must add the
four schema snapshots, the feature-aware catalog/MCP/CLI tests and (after
implementation) the verification-matrix row and
`docs/reference/configuration.md`/`docs/agent-guide.md` entries; none is
written by this contract.

**Explicit deferrals.**

- **CFG-3/4:** intent JSON schema/loader/anchor authoring, `render`,
  writes/commits/proposals, operations (`set`/`add`/`override`/
  `exclude-module`/`retract`/`adopt`/`detach`/`export`), full intent/loader
  schema validation and ownership lifecycle, repo-own option preference/
  `brings`, rule hints, base-view anchor authoring, HM/nix-darwin/non-flake/
  project-expression/hidden-system/output/devshell surfaces, closure I3,
  level 4 full systems, background eval/streaming progress, persistent/
  distributed eval cache, `source_coupling`/`cross_system_reference`
  attribution, plan reuse.
- **CFG-5+:** Policy v2 option-path/surface rules and read-only audit
  behavior, approvals/plan binding, forms/UI/API/daemon routes, node/daemon
  feature flag and capability, service/tenant isolation, customer-held
  signing, agent path.
- **Explicitly not in CFG-2:** any write, commit, apply, activation, lock
  repair, intent creation, closure/build operation, daemon requirement,
  natural-language option resolution, or claim of complete surface coverage.

**Decisions recorded 2026-12-31 (contract confirmed for implementation):**

1. **CLI naming confirmed:** `nod config check` / `nod config explain` as
   subcommands under the existing ADR-031 `nod config` command, preserving bare
   `nod config`; no duplicate top-level `nod explain`, no collision with the
   existing `nod check` quality gate.
2. **I3/level 4/streaming confirmed deferred** from CFG-2; CFG-2 reports the
   limitations honestly and does not claim closure/system proof.
3. **Level 1 confirmed conditional:** minimal intent-id/scope scan only supports
   level 1 when the anchor marker `nod.intents.applied` is present; otherwise
   `not_evaluated(no_anchor)`; unparseable intent data yields
   `not_evaluated(intent_schema_deferred)`, never `proven`.
4. **Feature gate confirmed:** `.nod.toml [config_layer]` (strict, default
   disabled) is the only CFG-2 gate; no NodeConfig/NixOS-module/daemon mirror
   in CFG-2 (later CFG-5 if a daemon route is added).
5. **Policy/audit confirmed:** CFG-2 requires v1 capability allow/deny policy
   only; `require_approval` fails closed; no audit entries for read-only local
   check/explain; Policy v2 path/surface rules and audit are CFG-5+.
6. **Unsupported surfaces confirmed refused** as `config.unsupported_surface`
   in CFG-2 rather than partial read-only evaluation; only `nixos` flake
   adapter is implemented.
7. **CLI/JSON names confirmed:** `--on`, `--path`, `--surface`, `--raw`, JSON
   fields `system`/`paths`/`surface`/`raw`; `explain` without `--base` omits
   paired ownership states (candidate-only), `--base` enables pairing.
8. **Local bounds confirmed:** timeouts/concurrency and bounded raw detail;
   cgroup memory limits are out of scope locally; raw detail is opt-in,
   redacted fail-closed (omit rather than leak).

## 18. CFG-3 implementation contract — greenfield intent compiler

> **Status:** implemented (2027-01-01) on `develop` as the bounded CFG-3
> greenfield slice, off by default behind `.nod.toml [config_layer]
> enabled = true`. A1–A22 remain normative; implementation notes and
> residuals: the canonical loader lives at `nix/intent-loader/v1.nix`
> (byte-identical template copy) and accepts the optional `intentsDir`
> argument for fixture conformance; the loader emits modules in reverse
> sorted-id order so equal `add` order ties are deterministic by id (A8); the
> NixOS adapter base view disables the loader through `extendModules` only
> when the anchor exposes `nod.intents.enable` (A7); full check evaluates
> level 4 for all discovered systems while the CFG-3 write gate requires
> in-scope level 4 and I2/I3 attribution remains reported (out-of-scope I3
> never blocks the CFG-3 write gate, A17); `config_propose` reports
> `option_diff_deferred` and `cross_system_dependency_path_unavailable`
> coverage limitations rather than in-scope effect lists or dependency paths
> (A15/A18). `config_check` without `--full` preserves CFG-2 interactive
> behavior. CFG-4 extends the same model only where explicitly stated; §17
> remains the CFG-2 baseline and interactive `config_check`/`config_explain`
> behavior is preserved.

### 18.1 Scope, trigger and non-goals

CFG-3 is unblocked by CFG-2, accepted ADR-095 and the M3.1 device entrance.
It is one bounded greenfield slice:

- a built-in `device-container` template under `templates/device-container/`
  (anchor line in `flake.nix`, vendored loader v1 in `nod/loader.nix`,
  `nod/intents/`, `.nod.toml [config_layer] enabled = true`, starter host);
- canonical loader v1 at `nix/intent-loader/v1.nix` (template copy
  byte-identical; binary embeds its SHA-256);
- inventory schema v1 intents over `nod.deviceProfile` (data only; no option
  names in Rust templates/domain/application);
- new state-changing catalog operation `config_propose` (CLI
  `nod config set|add|override|retract|propose`) and `config_check --full`;
- the prerequisite discovery fix so the loader marker no longer breaks host
  discovery, and full snapshot-path intent reads for level 1.

**Greenfield** means a repository whose anchor and loader were written by nod
(`nod init --template device-container` or `nix flake init -t <nod>#device-container`);
it is recognized by evaluation and has no recorded nod state. In CFG-3 the
NixOS flake surface has fixed layout v1 (`nod/loader.nix`,
`nod/intents/<id>.json`, `nod/intents/.gitkeep`); operations are `set`, `add`,
`override`, `retract`; values are literals only; scope is explicit
`scope.systems`; writes go to the working tree plus Git index, are proved and
then kept or reverted; proof covers levels 0–4 (I1, I2, three-way I3, level 4);
preview is rendered Nix.

Everything remains off by default behind `[config_layer] enabled = true`;
hand-written `nod.deviceProfile` configurations still work unchanged and the
`device-container` base leaves `nod.deviceProfile` and `nod.deviceImage`
disabled (intents enable them).

Explicitly deferred to CFG-4+: anchors in existing repositories and overlay
mode; `exclude-module`; snapshot `override`/`freeze`; value kinds `package`,
`secret`, `block`, `template`, `default`; role/tag/all selectors;
commit/branch/PR creation; rollout; `undo`; `adopt`/`detach`/`export/freeze`;
full closure diff/dependency paths/“brings”. CFG-5+: forms, Policy v2,
approvals bound to `ProposalDigest`, audit of config operations, daemon route,
service integration, agent MCP writes. Templates stay data only under
`templates/<id>/`; `device-container` needs no parameter module because
`nod.deviceProfile` is the typed interface (ADR-097).

### 18.2 Resolutions A1–A22 (normative)

- **A1 Prerequisite:** add strict `#[serde(default)] intents: IntentsConfig
  { enable, applied, loaderVersion, system }` mirror to `NodConfig`
  (`camelCase`, `deny_unknown_fields` at the mirror; discovery projects
  `nod = x.nod`), and guard discovery projection with
  `nod = if x ? nod && x.nod ? build then x.nod else null` so a loader marker
  without the nod module still discovers hosts. Unit test deserializes nod JSON
  with `intents` with and without `build`.
- **A2:** level-1 expected intent ids are read from the evaluated snapshot
  path, never the checkout; untracked files cannot cause a false
  `marker_mismatch`.
- **A3:** per-option `highestPrio` is read into `effective_priority` (closes
  the CFG-2 priority-null residual and drives A9 refusals).
- **A4 Layout v1:** `nod/loader.nix`, `nod/intents/<id>.json`,
  `nod/intents/.gitkeep`; writes require `intents_dir == "nod/intents"` else
  `config.layout_unsupported`. Loader definitions set
  `_file = "nod/intents/<file>"` so owner classification works.
- **A5 Anchor:** `(import ./nod/loader.nix { system = "<name>"; })` in each
  `nixosSystem` module list of the template flake, one site per builder;
  system name literal (static dispatch), never from config.
- **A6 Loader v1:** pure Nix using `builtins` and module `lib`; no flake input
  on nod. Declares `nod.intents.{enable bool default true, applied list of
  strings, loaderVersion = "1" read-only, system read-only}`. Reads only
  `^[a-z0-9][a-z0-9-]{0,62}\.json$`, ignores dot entries, throws on any other
  entry or non-dot subdirectory (F9). Explicit traversal validation (not
  `tryEval`): exact key set, `schema_version == 1`, id equals file stem,
  `surface == "nixos"`, valid op, `kind == "literal"`, non-empty sorted unique
  `scope.systems`, reserved path prefix `nod.intents.*`. Builds one module per
  applicable intent with `config = mkIf cfg.enable (setAttrByPath path def)`;
  `applied = if enable then sorted applicable ids else []`. Canonical file
  `nix/intent-loader/v1.nix`; template copy byte-equal; binary embeds SHA-256;
  hand-edited loader yields `unprovable(loader_modified)`. The loader accepts
  an optional `intentsDir` argument defaulting to `./intents` for
  conformance fixtures; the template anchor passes only `system`.
- **A7 Base view:** `cfg.extendModules { modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce false; }) ]; }`
  when the option exists, otherwise `cfg`; NixOS adapter reports
  `base_view: true` and retires CFG-2
  `hand_under_override_unverified` on the real adapter.
- **A8 Op mapping:** `set` plain definition (100); `add` = `mkOrder` (default
  1500, optional `order`) on lists with ties sorted by id, or plain definition
  on `attrsOf`; `override` = `mkForce` (50); `retract` deletes the file (never
  stored). `set` on a list or attrs collection is refused `config.op_mismatch`
  ("use add or override") because Nix merges; submodule options count as
  records so `set` is allowed. `add` on scalar or record is refused
  `config.op_mismatch`.
- **A9 Pre-write refusals on pre-write evaluation:** base `highestPrio ≤ 50`
  → `config.locked_by_hand{files}` for set/override; `< 100` →
  `config.shadowed_by_hand` for set; undeclared path →
  `config.option_not_found`; failed `type.check` →
  `config.value_type_mismatch`; reserved path → `config.reserved_path`. When
  highest priority is unavailable, fall back honestly to post-write level-2
  states (shadowed/conflicting).
- **A10 Scope:** `{ systems: [...] }` only: required, non-empty, sorted,
  unique, each discovered at write time. Missing scope fails schema (loader
  rejects); the CFG-2 scan's missing-scope-means-all is a distinct path and is
  not used for CFG-3 writes.
- **A11 Intent schema v1 exact fields:** `schema_version`, `id`, `surface`,
  `scope`, `path`, `op`, `value{kind:"literal",data}`, `reason` (1–500
  bytes), `actor`, optional `order` (add on lists only, 0..10000), optional
  `provenance{template}`. Everything else fails closed. CFG-4 fields arrive
  through schema v2 migration (D7). Canonical JSON has sorted keys, 2-space
  indent, LF, trailing newline, mode 0644. Default id is deterministic
  `<op>-<slug(path)>-<8 hex sha256(op,path,scope)>`: slug is lowercase
  alphanumeric runs joined by `-` truncated to 40 chars (fallback `path`);
  hash input is canonical JSON
  `{"op":op,"path":[segments],"systems":[...]}`.
- **A12 Claim rule:** at most one `set`/`override` per (surface, path,
  system); several `add`s are allowed; violations fail level 0
  `duplicate_claim`.
- **A13 Write model:** take the flock; evaluate pre-write snapshot P; write
  atomically (temp `.<id>.json.nod-tmp-*`, fsync, chmod 0644, rename; symlinks
  and paths outside the repository refused); stage exactly touched paths with
  `git update-index --add --remove`; evaluate post-write Q; run the gate. Gate
  failure or `dry_run` restores each path's bytes and index entry (recorded
  mode/blob or force-remove). No commit. Refuse if a target path has unstaged
  edits (`config.intent_dirty`) or is gitignored (`config.intents_ignored`).
  Detect concurrent edits from the fingerprint of
  `git status --porcelain=v2 -z --untracked-files=no` minus touched paths
  (`config.concurrent_modification`). Lock is `flock` on
  `<git-common-dir>/nod-config.lock` (mode 0600). A crash leaves staged drafts
  visible in Git status; there is no journal.
- **A14 Proof baselines for writes:** base = P (pre-write working tree),
  candidate = Q (post-write working tree), control = V (Q with base view);
  P/Q differ only in nod paths, giving exact attribution.
- **A15 Level semantics:** I3 uses B(P), C(Q), V: `B == C` → unchanged;
  `C == V != B` → `source_coupling`; `C != V` with local marker `[]` →
  `cross_system_reference` (dependency path reported unavailable); eval
  failure → `closure_evaluation_failed` unprovable; “no out-of-scope systems”
  → `not_evaluated(no_out_of_scope_systems)` and does not affect the gate.
  Level 4 evaluates Q toplevel `drvPath`; failed assertions and warnings are
  listed (`assertion_failed` fails; evaluation failure is
  `closure_evaluation_failed` unprovable).
- **A16 D5 deviation:** I3 and level 4 use the new typed `SystemClosure` query
  (`drvPath` + failed assertions + warnings), not `resolve_closures` (no
  base-view handle; `ClosureDiffPort` needs realized paths). Evaluating
  `drvPath` writes `.drv` files but builds nothing. §7.7/D5 are updated.
- **A17 Write gate:** levels 0, 1, 2 proven; I2 proven or vacuous
  (`no_out_of_scope_systems`); level 4 proven on in-scope systems. I3 and
  level 4 on out-of-scope systems are reported and gated at apply later
  (CFG-4). Any failed, unprovable or timed-out required check → revert.
- **A18 No unintended diffs:** runtime proof is I2 plus I3 on out-of-scope;
  in-scope `drvPath` equality with a hand-written equivalent is proven at test
  time. Listing in-scope option diffs/effects/brings is deferred →
  `not_evaluated(option_diff_deferred)` (reported as a coverage limitation).
- **A19 Exposure:** `config_propose` is in the catalog and CLI, not on MCP
  (`mcp_exposed: false`) until CFG-7. It authorizes with an empty host list
  (Policy v1 as CFG-2); `require_approval` fails closed. No nod audit record
  is written in CFG-3; Git history plus intent `actor`/`reason` is the trail
  until CFG-5.
- **A20 Security:** intent JSON data is read by `fromJSON`; literal values are
  scanned in value mode (PEM, token prefixes, JWT, URL userinfo; not key
  names) → `config.secret_value_refused`; runtime path strings such as
  `passwordFile` are allowed. Literals land in the world-readable Nix store;
  docs say so. Evaluation is pure, IFD off, `--no-update-lock-file`; reports
  and previews are redacted. No authority/build/sign/deploy changes.
- **A21 Evidence:** compute and report
  `ProposalDigest = sha256(canonical{P digest, lock digest, intent_set_digest,
  loader_version, resolved scope (system→ids), env digest})`; no
  EvidenceStore persistence yet; the report is evidence.
- **A22 No new ADR:** this §18 is the normative CFG-3 contract; ADR-095
  status records CFG-3 implementation and the A16 deviation; the ADR-063 D7
  amendment is accepted for intent schema v1 / loader v1.

### 18.3 Domain, ports, application and infrastructure

**Domain** `crates/nod-domain/src/config_intent.rs` is pure (no I/O, no Nix
syntax, no option/package names): `IntentId`, `IntentOp{Set,Add,Override}`,
`IntentValue::Literal(Value)`, `IntentScope{systems}`, `IntentDocument`,
`IntentSet(BTreeMap<IntentId, IntentDocument>)`,
`IntentChange{Upsert,Retract(id)}`, `FileAction{Created,Updated,Deleted,Unchanged}`,
`Collection{None,List,Attrs,Record}`, `AdmissibilityObservation`,
`ClosureAttribution{Unchanged,SourceCoupling,CrossSystemReference,Unevaluated(ProofReason)}`,
`ProposeOutcome{Kept,DryRun,Reverted,NoChange}`, `GateDecision`,
`ProposalDigest`, plus pure functions `validate_document`, `parse_intent_json`,
`canonical_bytes`, `derive_id`, `apply_changes`, `check_claims`,
`expected_markers`, `intent_set_digest`, `admit`, `verify_add_preserved`,
`attribute_closure`, `write_gate`, `compute_proposal_digest`. Reserved
prefixes are supplied by the adapter.

**Ports** (`ports/config_layer.rs`, additive):
`SurfaceQuery` gains `LoaderInfo`,
`Admissibility{path,op,value}` and `SystemClosure{include_assertions}` with
matching `Observation` variants (`LoaderInfo`, `Admissibility`, `Closure`);
`SurfaceAdapterPort` implements `query_base_view`, and gains defaulted
`render(&IntentSet, system) -> String` and `reserved_prefixes()`.
`IntentRepoPort` provides `lock`, `read_intents(&SourceState)`, `preflight`,
`write(changes) -> WriteReceipt`, `restore(receipt)`, `status_fingerprint(exclude)`.
Commit methods are CFG-4.

**Application:** `use_cases/propose_config.rs` state machine
Requested → L0 static → Locked → P → Admissible → Written → Q → Gate →
Kept | Reverted (→ Refused); `check_config.rs` gains
`depth: interactive|full` (full schema at level 0/1, I3 and level 4; default
preserves CFG-2); `operations/config.rs` adds `config_propose` handler and
DTOs.

**Infrastructure** `config_layer/`: `evaluation.rs` loader-info,
admissibility and closure lambdas, base-view wrapper, `highestPrio`;
`render.rs` JSON→Nix preview reusing `quote_nix_string`; `intent_repo.rs` Git
working-tree adapter; `loader.rs` `include_str` canonical loader + digest;
`nod-node/src/local/scaffold_flake.rs` + `provision::validate_template_selector`
add the embedded `device-container` template.

**Nix:** `nix/intent-loader/v1.nix`;
`templates/device-container/{flake.nix,hosts/device.nix,nod/loader.nix,nod/intents/.gitkeep,.nod.toml,README.md}`;
flake outputs `templates.device-container` and `checks.intent-loader`. No
NodeConfig/NixOS module option change and no new `.nod.toml` key.

**Catalog:** `ConfigPropose => "config_propose"`, group Config,
`Effect::StateChanging`, scope `None`, `Idempotency::Idempotent`,
`open_world: true`, `long_running: true`, `streaming_events: false`,
`mcp_exposed: false`, `required_node_capabilities ["exec.eval"]`, feature
`config_layer`, approval unsupported. Counts: catalog 71 → 72; feature-off
advertised 69 → 69; feature-on 71 → 72; MCP tools off/on stay 67/69; MCP
read-only off/on stay 35/37.

**CLI:** `nod config set|add|override <OPTION> <JSON> --on SYS… --reason TEXT
[--id] [--order N] [--str VALUE] [--dry-run] [--flake]`;
`nod config retract <ID> --reason TEXT [--dry-run]`;
`nod config propose --file changes.json [--dry-run]`;
`nod config check … [--full]`; `nod init --template device-container`
(CLI-only like existing init). Exit codes: 0 kept/dry-run proven/no_change;
1 reverted (success envelope with report); 2 invalid input; 3 refused/policy;
4 timeout/lock/concurrency (retryable).

**DTOs:** `ConfigProposeInput {changes:[{op,path,value?,systems,id?,order?}],
reason, dry_run, surface?}` with `deny_unknown_fields`;
`ProposeReport {schema_version:1, outcome, changes:[{id,op,path,systems,file,
file_action,digest}], intent_set_digest, proposal_digest, loader{version,digest},
check: CheckReport, preview{nix, redacted}, gate{required,satisfied,blocking},
index{staged,restored}}`. `CheckReport` additions: per-system I3
`attribution` and full-system detail (`drv_path`, `failed_assertions`,
`warnings`); `EvalLimits.closure_timeout_secs` (300); propose total timeout
900 s. `ConfigCheckInput` adds `depth` (`interactive` default, `full`).

**Errors `config.*`** (with kind/exit):

| Code | Exit | Retryable | Kind |
|---|---|---|---|
| `config.anchor_missing` | 3 | no | refused |
| `config.loader_unrecognized` | 3 | no | refused |
| `config.intent_invalid` | 2 | no | invalid_input |
| `config.intent_not_found` | 2 | no | not_found |
| `config.duplicate_claim` | 2 | no | invalid_input |
| `config.op_mismatch` | 2 | no | invalid_input |
| `config.value_kind_unsupported` | 3 | no | refused |
| `config.value_type_mismatch` | 2 | no | invalid_input |
| `config.locked_by_hand` | 3 | no | refused |
| `config.shadowed_by_hand` | 3 | no | refused |
| `config.reserved_path` | 3 | no | refused |
| `config.secret_value_refused` | 3 | no | refused |
| `config.intent_dirty` | 3 | no | refused |
| `config.intents_ignored` | 2 | no | config |
| `config.layout_unsupported` | 3 | no | refused |
| `config.repository_unsupported` | 2 | no | config |
| `config.concurrent_modification` | 4 | yes | conflict |
| `config.workspace_locked` | 4 | yes | busy |
| `config.write_failed` | 1 | no | internal |
| `config.restore_failed` | 1 | no | internal (message names exact paths/blobs) |

New proof reasons: `loader_modified`, `anchor_system_mismatch`,
`add_dropped_base_elements`, `out_of_scope_intent_effect`,
`no_out_of_scope_systems`, `assertion_failed`, `closure_evaluation_failed`,
`option_diff_deferred` (plus `cross_system_reference`, `source_coupling`
failure codes and `loader_unrecognized` failure code on full check).

### 18.4 Proof and verification

Levels for `config_propose` and `config_check --full`:

- **Level 0:** Rust schema/claims validation of the intent set read from the
  evaluated snapshot path; loader detection (`loaderVersion == "1"` and
  embedded digest match; modified loader → `unprovable(loader_modified)`);
  lock preflight; admissibility on P; secret scan.
- **Level 1 (I1):** on Q the marker equals the expected ids computed from the
  snapshot-read intents and `nod.intents.system` equals the system name; on V
  the marker is `[]`. `anchor_system_mismatch` fails on mismatch.
- **Level 2:** paired P/Q/V states; `add` preserves base elements else
  `add_dropped_base_elements`; apply-transformed values report definition and
  effective value.
- **I2:** target paths unchanged P→Q on out-of-scope systems;
  `no_out_of_scope_systems` when none.
- **I3:** three-way B(P)/C(Q)/V `drvPath` classification per A15, recorded as
  per-system `attribution`; dependency paths are unavailable in CFG-3
  (reported as a limitation); cross-system/source-coupling are failures of
  the isolation proof level but are reported and not blocking the CFG-3 write
  gate.
- **Level 4:** Q toplevel `drvPath` evaluates; failed assertions and warnings
  are listed; in-scope failures block the write gate.

Tests required for this slice: domain unit/property tests (schema table,
canonical-bytes round trip/stability, id determinism, claims, admissibility
truth table, attribution truth table, gate monotonicity, digest sensitivity);
pure Nix `checks.intent-loader` fixtures (`lib.evalModules` bool/int/listOf/
attrsOf/submodule/apply options; set/add order/override/marker/per-system
dispatch/enable=false/`_file`/each fail-closed throw/equal-priority
conflict/override vs base mkForce/R2 case 09; template device system with
intents drvPath equals hand-written equivalent; loader byte equality);
application fake tests (`tests/config_propose_service.rs`: kept, dry-run,
gate-fail revert, unprovable, timeout, restore_failed, concurrency, lock busy,
no-change, policy deny + approval before any write, feature off, every
refusal code); infrastructure real-Git write→stage→restore byte/index exactness
(absent/tracked/staged), symlinks, ignored paths, unstaged edits, partial write
failure, preview goldens, ignored real-Nix fixture tests (levels 0–4,
source_coupling, cross_system_reference, overrules_hand/shadowed_hand,
untracked intent no false mismatch, flake.lock unchanged, <120 s warm); CLI/
MCP/schema contracts; VM `vm-config-intents` (one node, no registry, no nod
package; hand base holds `image.archive`; intents set enable, ports,
environment, volumes, health; checks container serves, port binds, env from
intent, volume persists, health unit required, nod package absent, drvPath
equals hand equivalent; budget ≤180 s).

Honest limits: in-scope effects/brings are not listed (`option_diff_deferred`);
I3 dependency paths are not computed; selectors/HM/darwin/exclude-module are
absent; a crash mid-write leaves staged drafts (no journal); hidden hand
definitions under an override need `nod config check --full` in CI (F3).

## 19. CFG-4a implementation contract — existing-repository intent compiler

> **Status:** implemented (2027-01-01) on `develop` as the bounded CFG-4a
> slice, off by default behind `.nod.toml [config_layer] enabled = true`.
> Trigger: **maintainer direction 2027-01-01 (own operations: existing
> nixfiles fleet)**, recorded like CFG-2. This section is the normative
> contract; there is no new ADR for that slice. ADR-095 remains accepted with its status
> note recording the B12 freeze deviation. Layout v1 (`nod/loader.nix`,
> `nod/intents/`) and loader v1 bytes/digest are unchanged; no migration is
> performed by CFG-4a. CFG-4b (intent schema v2 + loader v2: exclude-module,
> snapshot override/freeze ack, role/tag/all selectors stored as written,
> package kind) is specified in §20 and implemented off by default; CFG-4c (hand
> boundary/rollout: adopt claim, release via verified patch
> path, detach, derivation-diff attribution, apply gate bound to plan hash)
> and CFG-4d (repo-own option preference/brings R9 and in-scope option diff
> A18) remain deferred. Overlay-repo mode, home-manager/darwin/non-flake/
> inputs surfaces and push/PR/forge stay parked on trigger. Implementation
> notes and residuals: layout v1 and canonical loader v1 bytes/digest are
> unchanged; `config_init` writes only `nod/loader.nix` and
> `nod/intents/.gitkeep`; coverage validity is evaluation-derived
> (`LoaderInfo`, version 1, digest, system name, base-view marker `[]`);
> evidence lives under `<git-common-dir>/nod-config/evidence/` (0600 files,
> 0700 directory, newest 64); `config_commit` uses local Git compare-and-set
> with no hooks/remote/push; frozen modules keep the anchor call interface
> (B12 deviation); `config_export` renders the same frozen bytes; source-
> coupled repositories and the other stated limits below remain honest 4a
> limits.

### 19.1 Scope, trigger and limits

CFG-4a implements the existing-repository intent compiler over the unchanged
layout v1 and loader v1, reusing CFG-2/CFG-3 proofs:

- `nod config init [--verify] [--base REV] [--dry-run]` scaffolds only nod's
  own files (`nod/loader.nix` canonical loader v1 bytes,
  `nod/intents/.gitkeep`) using the A13 write model. The person places the
  anchor line; nod never edits base files. `--verify` is read-only and proves
  anchor wiring from evaluation.
- `config_propose` keeps A1–A22 and adds anchor coverage on P, optional undo
  (`undo: {commit}`) and the evidence summary (`evidence {recorded,
  committable, reason?}`, `undo_of?`).
- `config_commit` commits a proved proposal draft or, with `--reprove`,
  re-proves the working tree first; local Git only, no hooks/remote/push.
- `nod config undo` (through `config_propose` with `undo`) inverts one
  single-parent intent-only commit.
- `config_freeze` writes the frozen standalone module into `nod/loader.nix`
  and deletes intent files after proving drvPath and assertion equality.
- `config_export` renders the frozen standalone module format read-only,
  redacted, optionally writing `--out`.
- `--commit [--branch]` shorthand on `set|add|override|retract|propose`
  performs two operations with two independent policy authorizations.

Honest limits of CFG-4a (deferred to later slices): freeze fails on
source-coupled repositories (4/9 CFG-1 evidence repositories); `--verify`
warnings do not attribute plumbing changes versus source coupling; no apply
gate, push, PR or forge integration; no nod audit record yet (CFG-5); a crash
mid-write still leaves staged drafts; `exclude-module`, snapshot
`override`/`freeze` acknowledgment, selectors, package/secret/block kinds,
adopt/release/detach and derivation-diff attribution are CFG-4b/c/d; only
the NixOS flake surface is implemented.

### 19.2 Resolutions B1–B23 (normative)

- **B1 Layout and repository root:** reuse layout v1 (`nod/loader.nix`,
  `nod/intents/`) at the flake root. The flake root must equal the Git
  toplevel (`git rev-parse --show-toplevel`), else
  `config.repository_unsupported`.
- **B2 `.nod.toml`:** nod never writes it; operations require the user-set
  gate `[config_layer] enabled = true`.
- **B3 Anchor form and guidance:** any import of the loader is accepted when
  `system` is bound outside the module fixpoint: a literal, a builder
  argument (for example a hostname passed by a shared `lib/mk-system.nix`),
  or an attribute name from `genAttrs`/`mapAttrs`. Recommended entry per
  builder: `(import <rel>/nod/loader.nix { system = <name>; })`. An
  output-level `extendModules` mapping is also allowed (limit: a sibling
  reading an unwrapped let-bound config does not see intents). nod NEVER
  inserts the anchor; `SurfaceAdapterPort::anchor_guidance(&SystemRef)`
  returns guidance text. Anchor validity comes only from evaluation:
  `LoaderInfo` present, version `"1"` or `"2"` matching the detected canonical
  loader file version (CFG-4b C5), canonical loader digest, `system` ==
  discovered system name, and base-view marker `[]`.
- **B4 Coverage:** per-system state `anchored | missing | system_mismatch |
  loader_modified | unevaluated(reason)`; repository coverage `unanchored |
  partial | complete` (no anchored system / some anchored / all anchored).
  Every write except init requires `complete`, checked before the write,
  else `config.anchor_incomplete` listing every system and state.
- **B5 `config_init`:** writes only `nod/loader.nix` and
  `nod/intents/.gitkeep` using the A13 write model (flock, atomic write,
  exact staging, restore). **CFG-4b amendment:** fresh init writes canonical
  loader v2 bytes; plain init on a canonical v1 repository reports
  `no_change` with hint `loader_upgrade_available`; `--upgrade` writes only
  v2 loader bytes after the equivalence gate (C7). Refusals: loader present
  but modified → `config.loader_unrecognized`; `nod/intents` holds non-intent
  entries → `config.layout_unsupported`; canonical loader already present (v2
  for init, or v2+ for `--upgrade`) → `no_change`; frozen loader →
  `config.layout_frozen`. Gate: level 0 and
  every discovered system evaluates toplevel at Q with no new failed
  assertions compared with P. P-vs-Q drvPath differences are reported as
  `source_coupling` (files unreferenced without an anchor) and do not block.
- **B6 `config_init --verify`:** read-only. Base is HEAD or `--base`;
  candidate is the working tree. Reports coverage and the inert proof per
  system: marker `[]` on C and V (base view), drvPath C == V. When B ≠ C,
  report the `anchor_edit_changed_closure` warning with both drvPaths (4a
  cannot distinguish source coupling from a plumbing change).
- **B7 `config_propose`:** keeps A1–A22; adds the coverage check on P before
  admissibility; accepts optional `undo: {commit}` exclusive with `changes`;
  output adds `evidence {recorded, committable, reason?}` and `undo_of?`;
  report `schema_version` stays 1.
- **B8 Clean-tree rule:** a proposal is committable only when P has no
  staged/unstaged tracked changes (`P.tree == HEAD^{tree}`); Q then equals
  HEAD plus the touched paths, exactly what gets committed. Otherwise report
  `committable: false` with reason `worktree_dirty_outside_touched` and write
  no evidence record. CFG-3 behavior is otherwise unchanged.
- **B9 Evidence record and store:** `<git-common-dir>/nod-config/evidence/
  <digest>.json` (directory 0700, file 0600, atomic write). Fields:
  `schema_version: 1`, proposal digest, operation, head commit,
  `proven_tree` (`git write-tree` after staging), touched paths, intent-set /
  loader / lock / environment digests, gate result, reverts, actor, created
  (plus the proposal reason for the commit message body). No values or
  secrets. Written only on a kept outcome; deleted after a successful commit;
  otherwise the newest 64 kept. The evidence store is a cache, not desired
  state.
- **B10 `config_commit`:** input `{proposal_digest?, branch?, message?,
  reprove}`. Steps: take the lock and load the record; HEAD must equal the
  record head else `config.head_moved` (exit 4); verify index tree ==
  `proven_tree`, touched paths have no unstaged edits and nothing outside the
  touched paths is dirty, else `config.commit_tree_mismatch`; create the
  commit with `git commit-tree <tree> -p <head>` (pass `-S` explicitly when
  `git config --bool commit.gpgSign` is true; identity comes from Git config
  else `config.git_identity_missing`; no hooks or remote); update the ref
  compare-and-set — current branch `update-ref refs/heads/<cur> <new>
  <head>`, detached HEAD `config.head_detached`; `--branch` validates with
  `check-ref-format` (rejecting names starting with `-`), defaults to
  `nod/<12 hex proposal digest>`, and creates only (`config.branch_exists`),
  then restores touched paths to HEAD so the checkout is exactly as before.
  A crash after the ref update is recognized on re-run (target branch tree ==
  `proven_tree`) and the restore is repeated. With no record, `--reprove`
  runs `check --full` (base HEAD, candidate working tree, scope from the
  intent diff) plus `write_gate` before committing (covers hand-edited intent
  JSON). Message: subject ≤72 characters, reason as body, trailers
  `Nod-Proposal-Digest`, `Nod-Intent-Set-Digest`, `Nod-Operation`,
  `Nod-Actor`, and `Nod-Reverts` for undo; message and branch are secret
  scanned.
- **B11 Undo:** the revision must have exactly one parent; `git diff-tree -r
  --no-renames -z` must touch only `nod/intents/*`, else
  `config.undo_unsupported` (this rules out undoing init/freeze commits; use
  Git revert plus check). Each touched intent id's current state must equal
  the commit's post-state, else `config.undo_conflict` naming the ids.
  Inverse: an added file becomes `Retract`; a deleted or modified file
  becomes `Upsert` of the parent document (parsed and validated again). The
  result then goes through the normal proposal pipeline. Config undo is
  separate from system-generation rollback.
- **B12 Frozen module format (recorded ADR-095 deviation):** the frozen
  module keeps the loader call interface so anchors stay unchanged:

  ```nix
  # nod frozen module v1 (generated by nod config freeze; hand-owned after freeze)
  { system, ... }:
  { lib, ... }:
  let
    bySystem = {
      "<name>" = [
        ({ lib, ... }: { config = { <definition> }; })
      ];
    };
  in
  { imports = bySystem.${system} or [ ]; }
  ```

  One module per intent in reverse sorted-id order (as loader v1), definitions
  rendered through `render.rs`, no `mkIf enable`, no `nod.intents` options.
  The anchor stays and points at the hand-owned frozen file; nod never edits
  base files. ADR-095 §8 says freeze removes loader/anchor; this deviation is
  recorded in ADR-095's status note and here.
- **B13 `config_export`:** read-only; renders the frozen standalone module
  format from the intent set in the snapshot, redacted. With `--system` only
  that system is rendered; without it the discovered systems are rendered (the
  output equals the bytes `config_freeze` writes for the same intent set).
  `--out PATH` writes the rendered text but refuses paths under `nod/` and
  existing files without `--force`.
- **B14 `config_freeze`:** input `{reason, dry_run}`. Writes `nod/loader.nix`
  ← frozen bytes and deletes every file under `nod/intents/` after the usual
  coverage check. Gate: for EVERY discovered system, toplevel drvPath and
  failed assertions at Q equal P. A mismatch reverts the write and reports
  `freeze_drv_mismatch` in the gate, plus `source_coupling_suspected` when
  systems without intents also changed. Source-coupled repositories cannot
  freeze through nod in 4a (honest limit until CFG-4c). After freeze the
  loader file is detected as `Frozen` (exact header `# nod frozen module v1`)
  and every write fails `config.layout_frozen`, including init (re-adopt by
  moving the frozen definitions into hand Nix first).
- **B15 Policy and audit:** policy v1 per capability with an empty host list;
  `require_approval` fails closed; MCP never exposes state-changing config
  operations and `config_export` is read-only MCP. No nod audit record yet
  (CFG-5); Git trailers are the trail.
- **B16 Authority, signing and rollout:** unchanged; an intent commit is an
  ordinary commit through the existing deploy/GitOps/ADR-091 flow. There is
  no apply gate in 4a; documentation recommends CI `nod config check --full
  --base <deployed-rev>`.
- **B17 Surfaces:** NixOS flake only; other surfaces remain coverage
  limitations.
- **B18 Unchanged:** no NodeConfig, NixOS module or `.nod.toml` changes;
  **CFG-4b amendment:** loader v1 bytes/digest stay unchanged and v1 intents
  stay byte-identical; the `device-container` template loader copy moves to
  loader v2 bytes (C8); v2 is opt-in through the upgrade commit (C7).
- **B19 Compatibility:** all CFG-2/CFG-3 behavior is preserved; the
  greenfield template is already a `complete` repository.
- **B20 New error codes (exit):** `config.commit_failed` (1),
  `config.signing_failed` (1); `config.branch_invalid` (2),
  `config.git_identity_missing` (2); `config.anchor_incomplete` (3),
  `config.head_detached` (3), `config.branch_exists` (3),
  `config.commit_tree_mismatch` (3), `config.evidence_missing` (3; message
  tells the user `--reprove`), `config.undo_unsupported` (3),
  `config.undo_conflict` (3), `config.layout_frozen` (3);
  `config.head_moved` (4).
- **B21 New proof reasons:** `anchor_missing_on_system`,
  `anchor_edit_changed_closure`, `freeze_drv_mismatch`,
  `source_coupling_suspected`, `worktree_dirty_outside_touched`.
- **B22 Git environment:** `GIT_TERMINAL_PROMPT=0` on every Git call; no
  pathspec injection (`--` before paths); branch names cannot start with `-`.
- **B23 No ADR-100:** this §19 is the contract; the B12 deviation is
  recorded here and in the ADR-095 status note.

### 19.3 Domain, ports, application and infrastructure

**Domain** (pure; `config_workspace.rs` plus additions to `config_layer.rs`):
`AnchorState`, `AnchorStatus`, `AnchorCoverage`, `anchor_coverage()`;
`NodPath` allowlist (`nod/loader.nix`, `nod/intents/.gitkeep`,
`nod/intents/<id>.json`); `WorkspaceWrite{path, content: Option<Vec<u8>>}`
generalizing `IntentWrite`; `BranchName::parse`, `CommitTarget
{CurrentBranch, NewBranch}`, `CommitMessage::build(subject, reason,
trailers)`; `EvidenceRecord`, `EvidenceSummary`, `CommitReceipt`;
`invert_commit(before, after, current) -> Result<Vec<IntentChange>>`,
`equivalence_gate(&[SystemEquivalence]) -> GateDecision`,
`committable(P, head_tree)`; `LoaderFileDetection` gains `Frozen{digest}`;
the new proof constants; report DTOs for init/commit/freeze/export.

**Ports:** `IntentRepoPort` adds `write_paths`, `index_tree`,
`head_ref -> {commit, branch?}`, `tracked_clean_except`, `commit(CommitSpec)`,
`restore_to_head(paths)`, `commit_intent_diff(rev)`, plus revision tree/parent
lookup for crash recovery; new `EvidenceStorePort {put, get, remove, latest}`
(newest-64 pruning); `SurfaceAdapterPort` defaulted `render_frozen(&IntentSet,
&[String])` and `anchor_guidance(&SystemRef)`.

**Application:** new `use_cases/init_config.rs`, `commit_config.rs`,
`freeze_config.rs`, `export_config.rs`; `propose_config.rs` gains anchor
coverage, evidence recording, clean-tree committability and undo;
`ConfigLayerService` gains `evidence_store`; operations/DTOs in
`operations/config.rs` (`deny_unknown_fields`); typed error mapping in
`contract.rs`; catalog entries in `catalog.rs` (single source of truth).

**Infrastructure:** `intent_repo.rs` adds `commit-tree`, CAS `update-ref`,
`write-tree`, `symbolic-ref`, `check-ref-format`, `diff-tree` (`-z`),
`restore_to_head`, `write_paths` and repo-root == toplevel validation;
new `evidence.rs`; `render.rs` adds `render_frozen_module`; `loader.rs` adds
frozen header detection; `nixos.rs` implements `render_frozen` and
`anchor_guidance`; wiring in `nod-engine/src/wiring.rs`.

**Catalog** (group Config, feature `config_layer`, approval unsupported):
`config_init` (StateChanging, MCP no), `config_commit` (StateChanging, MCP
no), `config_freeze` (StateChanging, MCP no), `config_export` (ReadOnly, MCP
yes). Counts: catalog 72 → 76; advertised feature-off stays 69; feature-on
72 → 76; MCP-exposed whole catalog 69 → 70; MCP feature-off stays 67; MCP
feature-on 69 → 70; MCP read-only feature-on 37 → 38.

**CLI** (exit codes 0/1/2/3/4 as CFG-3): `nod config init [--verify]
[--base REV] [--dry-run] [--flake PATH]`; `nod config commit [--proposal D]
[--branch N] [--message T] [--reprove] [--flake PATH]`; `nod config undo
[REV] --reason T [--dry-run] [--flake PATH]`; `nod config export [--system
N] [--out PATH] [--force] [--flake PATH]`; `nod config freeze --reason T
[--dry-run] [--flake PATH]`; `--commit [--branch NAME]` on
`set|add|override|retract|propose`.

**Schemas:** new `config_{init,commit,freeze,export}.{input,output}.json`;
additive changes to `config_propose.{input,output}.json` and
`capabilities_list.output.json`; regenerate with `UPDATE_SCHEMAS=1 cargo
test --test schema_snapshots`.

### 19.4 Proof and verification

- Domain unit/property: `invert_commit` truth table, branch grammar, trailer
  stability, equivalence-gate monotonicity, coverage derivation, `NodPath`
  allowlist, committability truth table.
- Application fakes: every new refusal code; authorization before any write;
  dry-run changes nothing; init idempotent/no-change; commit head binding,
  `head_moved`, tree mismatch, reprove and crash recovery; undo
  conflict/unsupported; freeze revert on mismatch; feature off.
- Infrastructure real Git: commit on current branch leaves a clean tree and
  unrelated staged paths untouched; branch mode restores checkout byte- and
  index-exactly; CAS race; signing attempted only when `commit.gpgSign` is
  set (stub gpg); `diff-tree` odd filenames; evidence permissions
  0600/0700 and atomicity; frozen-module golden output.
- Pure Nix `checks.intent-existing-repo`: existing-repo fixture with host
  table, shared builder with anchor at a builder argument, scanned modules
  directory and cross-system reference; markers, intent drvPath == hand
  drvPath, committed frozen-module fixture (equal Rust renderer output)
  drvPath == intent build, conflict/override-vs-mkForce/half-anchored
  failures, no nod flake input.
- Ignored real-Nix end-to-end (<300 s warm): init → scripted anchor edit →
  `--verify` → set/add/override with conflict/shadowed/locked refusals →
  commit → plain `nix eval ...toplevel.drvPath` at the committed revision
  with nod absent from PATH == hand → undo + commit → freeze → drvPath equal
  → export == frozen file → `flake.lock` unchanged.
- Existing checks stay green: `vm-config-intents`, `module-eval`,
  `checks.intent-loader`, CFG-2/CFG-3 tests.
- Optional nixfiles scratch acceptance measurement (read-only/scratch copy on
  `hom-wrk-01` or carefully locally; no `builtins.getFlake` on a checkout):
  propose and freeze <900 s for five hosts, recorded in the verification
  matrix when run.
- Honest limits to state in docs: freeze fails on source-coupled
  repositories (4/9 evidence repositories); anchor verify warning does not
  attribute source coupling versus plumbing; no apply gate/push/PR/forge; no
  nod audit record; crash mid-write leaves staged drafts.

## 20. CFG-4b implementation contract — intent schema v2 and loader v2

> **Status:** implemented on `develop` (2027-01-01), off by default behind
> `.nod.toml [config_layer] enabled = true`. Trigger:
> **maintainer direction 2027-01-01 (autonomous roadmap execution; own
> operations: existing nixfiles fleet)** — recorded as maintainer direction,
> not as verified user need (nixfiles need for tags, packages or exclusions is
> unverified). This section is the normative contract for the single CFG-4b
> slice; there is no new ADR for that slice. Resolutions C1–C24 are normative; implementation
> notes follow in §20.3. v1 intents and the v1 loader stay byte-identical and
> readable; repositories move to v2 through the reviewable upgrade commit
> proven by equal drvPaths.

### 20.1 Scope and trigger

CFG-4b is one slice with one loader bump carrying four features:

- `exclude-module` exclusions by `repo_path` or `modules_path` (C9/C10) with
  fallout confirmation (C11);
- snapshot `override` with freeze acknowledgment and `remove` (C12–C14);
- role/tag/all selectors stored as written and resolved into
  `scope.systems` (C15–C18);
- the `package` value kind resolved from the system's own `pkgs` (C19–C21).

Loader dispatch remains static per system name: selectors are resolved by nod
when the proposal is built and written into `scope.systems`. Exclusions are
switched off for the base view through the import-time `specialArgs` flag
`nodIntentsBaseView`, not through `nod.intents.enable`. v1 intents and loader
v1 stay byte-identical; `config init --upgrade` moves a repository to loader
v2 with drvPath-equivalence proof.

Deferred: exclusion by module key; package references into flake inputs or
output selection; `override`/`remove` on package lists; name-glob/group/
include-exclude selectors; secret/block/template/default kinds; Home Manager
and nix-darwin; CFG-4c/4d. No dependency on open CFG-1 evidence (R6/R7
untested and not needed).

### 20.2 Resolutions C1–C24 (normative)

- **C1 Schema v2 superset of v1; nod writes lowest version that fits:** write
  `schema_version: 2` only when the document uses `op:"exclude-module"`,
  `module`, `freeze`, `scope.selector`, or `value.kind:"package"`; otherwise
  still version 1. Canonical bytes unchanged (sorted keys, 2-space indent, LF,
  trailing newline, mode 0644). Untouched v1 files stay byte-identical (ids,
  intent_set_digest, evidence, undo undisturbed).
- **C2 v2 fields:** shared fields as A11. For `set`/`add`/`override`, `path`
  and `value` are required. For `exclude-module`, `module:{kind:"repo_path"|
  "modules_path", path}` is required and `path`, `value`, `order`, `freeze`
  are forbidden. Optional `scope.selector` (C15), `freeze` (C11), and
  `value:{kind:"package", data:{attr:[…]}|[{attr:[…]}…]}` (C19). Unknown
  keys fail closed in Rust and the loader.
- **C3 Loader v2:** `nix/intent-loader/v2.nix`, signature
  `{ system, intentsDir ? ./intents, repoRoot ? ../. }:
  args@{ lib, config, ... }:`; accepts schema 1 (exact v1 rules) and schema 2;
  option set identical to v1 (`nod.intents.{enable, applied,
  loaderVersion="2", system}`; no new `nod.intents.*` because strict
  `IntentsConfig` mirror uses `deny_unknown_fields`). Set/add/override
  dispatch as v1 by `elem system scope.systems`. Definition modules under
  `mkIf config.nod.intents.enable`. Exclusion modules
  `{ _file = "nod/intents/<f>"; disabledModules = [ … ]; }` are imported only
  when `!(args.nodIntentsBaseView or false)`. `applied` is the sorted union of
  definition ids (when enable is on) and exclusion ids (when not base view);
  if hand sets `enable=false`, the marker still shows active exclusions.
- **C4 Base view:** `cfg.extendModules { specialArgs = { nodIntentsBaseView =
  true; }; modules = [ ({ lib, ... }: { nod.intents.enable = lib.mkForce
  false; }) ]; }` for both loader versions (v1 ignores the extra argument).
  `nodIntentsBaseView` is a documented reserved `specialArgs` name.
- **C5 Detecting loader files:** `LoaderFileState::Canonical{version:"1"|"2",
  digest}` matched against both embedded digests; Modified/Frozen unchanged.
  B3 coverage accepts `LoaderInfo` version ∈ {1,2} and requires equality with
  the detected file version. Add `CANONICAL_LOADER_V2(_DIGEST)`; template
  equality test moves to v2.
- **C6 Writing v2 into v1 repository:** any change producing a v2 document
  while the loader is v1 is refused before locking with
  `config.loader_upgrade_required` (exit 3), naming
  `nod config init --upgrade`.
- **C7 Upgrade:** `config_init {upgrade:true}` / CLI
  `nod config init --upgrade [--dry-run]` (no new catalog operation) writes
  only `nod/loader.nix` v2 bytes via the A13 model. Gate B14
  `equivalence_gate`: every discovered system toplevel drvPath and failed
  assertions at Q equal P; mismatch reverts with `upgrade_drv_mismatch` plus
  `source_coupling_suspected` hint. Refusals: modified loader →
  `loader_unrecognized`; frozen → `layout_frozen`; already v2 → `no_change`.
  Fresh `init` writes v2. Plain `init` on a canonical v1 repository reports
  `no_change` with hint `loader_upgrade_available`. Undo of an upgrade commit
  fails `undo_unsupported` (like init).
- **C8 Template:** `templates/device-container/nod/loader.nix` becomes
  byte-identical to v2; existing v1 intents keep the same drvPath (pure
  check) and `vm-config-intents` stays green.
- **C9 Exclusion path grammar:** `module.path` segments
  `[A-Za-z0-9._+-]+` joined `/`, no `.`/`..`, no leading `/`, ≤255 bytes.
  `repo_path` must not start `nod/` (`config.reserved_path`) and must be a
  tracked file/dir in P. Loader fails closed if `!pathExists (repoRoot + "/" +
  p)`. Key: `repo_path` = `repoRoot + "/${p}"` (path value); `modules_path`
  key = string `p` (resolved relative to `modulesPath`). Claims: at most one
  exclusion per (surface, kind, path, system), else `duplicate_claim`. Default
  id `exclude-module-<slug(path)>-<8hex sha256 canonical{module,op,systems|
  selector}>`.
- **C10 Proving exclusion:** typed `SurfaceQuery::ModuleGraph{modules}` reads
  `cfg.graph` (`keys`, `file`, `disabled`, `imports`). Pre-write P base view:
  no graph → `config.module_graph_unavailable` (exit 3); key missing in scope
  → `config.module_not_imported` (exit 3) (a `disabledModules` miss is a
  silent no-op otherwise). Level 2: Q key `disabled=true`, V (base view)
  `false`, else `failed{exclusion_ineffective}`. I2: key status unchanged
  P→Q out of scope. Fallout report: `removed_modules` files under disabled
  nodes ≤256 plus truncated flag; `removed_options` paths present V absent Q
  from new paths-only `SurfaceQuery::OptionPaths` ≤64 plus count. Downstream
  errors through level 4 (eval failure/assertions) block the gate. If the
  excluded module imports the anchor, the loader disappears with it and I1
  fails → revert.
- **C11 Fallout confirmation:** change input `confirm_fallout` (CLI
  `--confirm-fallout`). If fallout is non-empty (`removed_options_count > 0`
  or more than one removed module) and unconfirmed → gate blocks
  `fallout_unconfirmed`, proposal reverted (exit 1), report shows fallout.
  Nothing is stored in the intent.
- **C12 `freeze` field:** `{"base_digest":"<64 lowercase hex>","removed"?:
  [JSON elements]|[keys]}`; presence is the acknowledgment; valid only with
  `op:"override"` on List/Attrs collection. `base_digest` = sha256 of
  canonical compact JSON of the base-view value at P; must be
  JSON-serializable else `config.snapshot_unrepresentable` (exit 3) and
  identical on every in-scope system else `config.snapshot_base_diverges`
  (exit 3, tell the user to split per system). Loader only validates the
  field; output still `mkForce data`, priority ladder unchanged. Docs keep it
  separate from repo-level `config_freeze`.
- **C13 New v2 writes:** override on List/Attrs requires `freeze`, else
  `config.freeze_ack_required` (exit 3; CLI `--freeze`). Existing v1
  collection overrides are grandfathered.
- **C14 `remove` change op:** `elements` (lists) or `keys` (attrsets) and
  `freeze:true`. nod computes `data = base minus removed`: lists drop every
  JSON-equal occurrence keeping order; attrsets delete keys. Missing item →
  `config.snapshot_element_absent` (exit 2). Result stored as `override` with
  `freeze{base_digest,removed}`. Drift: `check --full` and propose recompute
  the base digest; a difference yields `DriftFinding{kind:snapshot_stale, id,
  system, added[], dropped_by_base[]}` with ≤64 items. Paired eval still
  reports `overrules_hand`.
- **C15 Selector shape:** `scope={systems:[resolved,sorted,unique],
  selector?:{all:true}|{tag}|{role}|{tag,role}}`; `all` cannot combine with
  `tag`/`role`; roles via `validate_role_labels`; tags non-empty with no
  whitespace/control characters. Loader validates shape but never reads the
  selector for dispatch (static dispatch and plain builds preserved).
- **C16 Resolution one owner:** the use case receives fleet inventory via
  `operations::discover_hosts(ctx)` (flake `config.nod` labels + `.nod.toml`
  cascade), then `TargetSelection::select(inventory, None, tag, role, all,
  "")` and intersects with config-layer `SystemRef` names. Empty →
  `config.selector_empty` (exit 2); a discovered system missing from the
  inventory (degraded discovery) → `config.selector_inventory_unavailable`
  (exit 4, retryable); hosts-only inventory → coverage limitation
  `selector_inventory_only_hosts`. Resolution is recorded in
  `ProposalDigest.resolved_scope` and evidence.
- **C17 Circular writes:** adapter adds `selector_label_prefixes()`
  (`nod.tags`, `nod.roles`, `nod.node.roles`). If the resulting intent set
  contains any selector intent, any intent writing those paths is refused
  `config.selector_circular` (exit 3). When a proposal touches a selector
  intent, nod resolves again after write (checkout Q); a difference blocks
  with `selector_resolution_unstable`.
- **C18 Stable ids, refresh and drift:** ids of selector intents hash
  `{op,path|module,selector}` without systems (refresh keeps the id).
  `config_propose` gains `refresh:[ids]`, exclusive with changes/undo;
  re-resolves selectors and recomputes remove snapshots. An id with neither
  → `config.refresh_not_applicable` (exit 2). `check --full` reports
  `DriftFinding{kind:selector_drift,id,added[],removed[]}`.
- **C19 Package shape:** each attr has 1–16 segments matching
  `^[A-Za-z_][A-Za-z0-9_'+-]*$`, none starting `__`. Resolved only against
  the system's own `pkgs` module argument (repository-pinned
  nixpkgs/overlays/config); no flake inputs, fetchers or IFD, no code stored.
  The loader walks the attr with explicit `hasAttr` and requires
  `lib.isDerivation`, else throws naming the file and attr. Package intent
  modules request `pkgs`; other intents do not.
- **C20 Admission:** allowed: `set`/`override` single package and `add` list
  of packages; `override`/`remove` on package lists refused
  `config.value_kind_unsupported` (exit 3, deferred). Admission query
  resolves via `cfg._module.args.pkgs`: missing attr → `config.package_not_found`
  (exit 2); drvPath throws (unfree/insecure/broken/non-derivation) →
  `config.package_unavailable` (exit 3); then `type.check` on resolved
  derivation(s).
- **C21 Level 2:** new `SurfaceQuery::PackageValue{path}` returns effective
  drvPath(s) on Q and V plus expected ones on Q. Scalar equality; lists every
  expected present and V multiset contained in Q (`verify_add_preserved` over
  strings). Evaluating drvPaths writes `.drv` files, builds nothing.
  Preview/frozen render `pkgs."seg"."seg"`.
- **C22 Gate, priorities, proof and errors:** A17 gate unchanged plus
  `fallout_confirmation` and `selector_resolution_stable`. Drift findings are
  reported but do not block the write gate (touched intents are always
  fresh); `config_check --full` exits 1 when drift is non-empty. Priority
  ladder unchanged 100/50. New errors: exit 2 `snapshot_element_absent`,
  `selector_empty`, `refresh_not_applicable`, `package_not_found`; exit 3
  `loader_upgrade_required`, `freeze_ack_required`, `snapshot_base_diverges`,
  `snapshot_unrepresentable`, `selector_circular`, `module_not_imported`,
  `module_graph_unavailable`, `package_unavailable`; exit 4
  `selector_inventory_unavailable`. New proof reasons
  `exclusion_ineffective`, `module_graph_unavailable`,
  `fallout_unconfirmed`, `selector_resolution_unstable`, `snapshot_stale`,
  `selector_drift`, `package_mismatch`, `package_not_derivation`,
  `upgrade_drv_mismatch`.
- **C23 State, frozen, policy and security:** evidence/report schema_version
  stays 1; loader fields carry "2"; `ProposalDigest` formula unchanged. CFG-2
  `IntentScan` accepts v2 documents (else level 1 would degrade
  `intent_schema_deferred`). Frozen header stays `# nod frozen module v1`,
  same B12 call interface: exclusions become `disabledModules = [ (../. +
  "/<p>") ]` or `[ "<p>" ]`; package values `({ lib, pkgs, ... }: …)`;
  selector intents render stored systems (snapshot semantics, second comment
  line). Policy v1 unchanged, no audit; docs note v1 policy cannot distinguish
  exclude-module. No NodeConfig/NixOS module/`.nod.toml` changes. Reports
  redacted; evidence carries no values.
- **C24 No ADR-100:** this §20 contract. ADR-095 status note records two
  refinements: (a) selector resolution stored in `scope.systems` is stricter
  than §4; (b) the base view uses a specialArgs switch; resolution input
  comes from host inventory (flake + `.nod.toml`) per AGENTS invariants 3/4,
  not purely base evaluation. ADR-063 D7 note records v1/v2 coexistence and
  v1 readability.

### 20.3 Domain, ports, application, infrastructure and CLI

**Domain** (`config_intent.rs`, `config_workspace.rs`, pure): constants
`INTENT_SCHEMA_V2`, `LOADER_VERSION_V2`; `IntentOp::ExcludeModule`;
`ModuleRef{kind,path}` (`IntentDocument.path` becomes `Option` validated per
op); `IntentValue::Package(PackageData)`; `IntentScope.selector:
Option<Selector{all|tag|role}>`; `Freeze{base_digest,removed}`; functions
`required_schema_version`, `derive_id` v2 (v1 formula untouched),
`snapshot_remove(base, removed, Collection)`, `base_digest(&Value)`,
`validate_selector`, extended `check_claims`, `drift_findings`, `write_gate`
extra items; `LoaderFileDetection::Canonical{version}`; reports
`ExclusionFallout`, `DriftFinding`, `SelectorResolution`.

**Ports** (additive): `SurfaceQuery::{ModuleGraph,OptionPaths,PackageValue}`
plus observations; `Admissibility` carries `IntentValue` not `Value`;
`SurfaceAdapterPort::selector_label_prefixes()`; `canonical_loader_bytes()`
returns v2 and defaulted `canonical_loader_bytes_for(version)`.

**Application:** `init_config` upgrade; `propose_config` resolutions
C6/C10–C11/C14/C16–C18/C20–C21 and `refresh`; `check_config` full drift;
frozen/export use the renderer; `operations/config.rs` adds
`ProposeOp::{ExcludeModule,Remove}`, change fields `module`, `elements`/
`keys`, `selector` (exclusive with systems), `freeze: bool`,
`confirm_fallout`, input `refresh`, `ConfigInitInput.upgrade`; inventory from
`operations::discover_hosts(ctx)` only when selectors are involved. Catalog
ids/counts unchanged (69/67/35 default, 76/70/38 enabled).

**Infrastructure:** `loader.rs` v1+v2 constants/detection; `evaluation.rs`
C4 wrapper, graph/option-path/package lambdas, package admissibility via
`cfg._module.args.pkgs`; `render.rs` preview/frozen for exclusions/packages/
selectors; `nixos.rs` label prefixes/v2 bytes; `source.rs`/`IntentScan`
accept v2.

**Nix:** `nix/intent-loader/v2.nix`; template copy; `tests/intent-loader-check.nix`
keeps v1 fixtures against v1.nix and compares template to v2; new
`tests/intent-loader-v2-check.nix`, `tests/intent-existing-repo-v2-check.nix`
wired in flake checks.

**CLI:** `nod config exclude-module <PATH> [--modules-path] (--on SYS…|--all|
--tag T|--role R) --reason T [--confirm-fallout] [--dry-run] [--commit
[--branch]]`; `nod config remove <OPTION> <JSON>… <selector> --freeze
--reason T`; `--freeze`, `--package ATTR`, selector flags on
set/add/override; `nod config refresh <ID>… --reason T`; `nod config init
--upgrade`. Exit 0–4; cli_policy maps to existing catalog ids.

**Schemas:** regenerate `config_propose.{input,output}`,
`config_init.{input,output}`, `config_check.output` (drift), and
`capabilities_list` only if descriptions change.

### 20.4 Proof and verification

- Domain: every v1/v2 field combination accepted/refused; golden v1-shaped
  documents serialize byte-identically to CFG-4a; v1 ids unchanged; selector
  ids independent of systems; snapshot truth tables (duplicates, order, keys,
  absent) and digest stability; exclusion claims, selector validation and
  package grammar; drift derivation, refresh applicability and gate
  monotonicity; property `parse(canonical(doc)) == doc`.
- Application fakes: C6 refusal before lock/write; upgrade kept/no_change/
  modified/frozen/revert mismatch; every new error code; unconfirmed fallout
  reverted; empty/circular/unstable selectors; refresh; package not
  found/unavailable; drift non-blocking; authorization before writes; feature
  off.
- Infrastructure: v1/v2/modified/frozen detection; lambda strings
  (specialArgs present, quoting); preview/frozen goldens per feature; ignored
  real-Nix e2e (<300 s warm): v1 fixture → init --upgrade equal drvPath →
  exclude with fallout+confirm → snapshot remove → tag selector + refresh
  after `.nod.toml` tag change → package add equals hand → commit → plain
  `nix eval` drvPath nodless PATH equals hand → freeze → export == frozen →
  flake.lock unchanged.
- Pure Nix `intent-loader-v2`: v1 intents under v2 same config/marker;
  repo_path exclusion top-level and nested (option gone, graph.disabled, base
  view specialArgs restores, marker); modules_path exclusion via fixture
  modulesPath; nonexistent/`nod/` paths throw; freeze only override/bad digest
  throws; selector does not affect dispatch; package fixture
  `_module.args.pkgs` (missing/non-derivation throws, equal hand); unknown
  kind/schema 3 throw; v2 bytes equal template copy; template device system
  with v1 intents same drvPath under v1/v2.
- `intent-existing-repo-v2`: real `nixosSystem` fixture path identity in flake
  sources, stored selector systems, frozen v2 fixture equals intent build, no
  nod flake input.
- No new VM (no module/runtime change); re-run `vm-config-intents` because
  the template changed; budget 180 s. Keep `intent-loader`,
  `intent-existing-repo`, `module-eval`, CFG-2/3/4a tests green.
- Verified before implementation: `graph` available on pinned nixpkgs;
  `specialArgs` flag reaches module argument in pure eval; path-key identity
  in fixture; `cfg._module.args.pkgs` reachable; host inventory applies
  `.nod.toml`; `IntentsConfig.loaderVersion` accepts `"2"`;
  `nod.node.roles` option path. Honest limits: upgrade refuses source-coupled
  repositories; exclusion requires `evalModules.graph`; lazy-trees path
  identity untested; snapshots/package-list overrides of non-serializable
  values deferred; selector intents do not follow label changes until refresh
  but CI `check --full` shows drift.

## 21. CFG-4c implementation contract — hand boundary and rollout

> **Status:** implemented 2027-01-01 on `develop`, off by default (see §21.3
> implementation notes, deviations and limits). Trigger: **maintainer direction 2027-01-01 (autonomous
> roadmap execution; own operations: existing nixfiles fleet)** — recorded as
> maintainer direction, not as a verified need; nixfiles use of
> adopt/release/detach or an apply gate is unverified. This section is the
> normative contract; there is no new ADR for that slice. The lead accepts under ADR-095
> D5/D6: (a) optional `GitOpsPlan.config_gate` field and `.nod.toml` key
> `[config_layer] apply_gate`; (b) the D5 deviation recorded in E8/E20
> (derivation-diff attribution before building; no second build pipeline);
> (c) the §7.6 deviation recorded in E16 (apply gate bound to the plan hash
> and refusal of bypass paths). ADR-076 records the optional plan field and
> ADR-095 status records this slice.

### 21.1 Scope, trigger and resolutions E1–E30

- **E1 Scope.** In: derivation-diff attribution in `check --full`, propose,
  and freeze/upgrade/handover equivalence gates; new `config_gate` operation
  and apply gate in `fleet_plan` and `deploy_apply`; adopt claim; release
  via verified patch path; detach; per-intent filter on `config_export`.
  Out: CFG-4d (repo-own option preference, "brings", in-scope option diff A18
  stays `option_diff_deferred`); Policy v2/approvals bound to
  `ProposalDigest`/audit/daemon routes (CFG-5); MCP writes (CFG-7);
  push/PR/forge/overlay-repo mode/HM/darwin; intent schema v3 or loader v3;
  building anything. No new CFG-1 evidence needed.
- **E2 Trigger record.** The trigger sentence above is recorded in this
  section, the roadmap row/record and ADR-095 status before first code
  commit; no new ADR; ADR-076 records the optional plan field.
- **E3 Definitions.** Build on §7.5/§7.6 and ADR-095 §1: *Nod-owned* =
  definition whose file is `nod/intents/<id>.json`; *Hand-owned* = every
  other definition; ownership is always derived from evaluated
  definitions/priorities, never stored; `NodPath` stays the only path set
  nod writes by itself; hand files change only through an explicit patch
  (E5).
- **E4 Adopt.** `config_propose` accepts `ProposeOp::Adopt{path,
  systems|selector}` (no new catalog op). nod reads the effective value at P
  on in-scope systems. Admission requires: option declared; collection
  `None` or `Record` (lists/attrsets refused
  `config.adopt_collection_unsupported` (3), per ADR §8 "not lists");
  `highestPrio == 100`, else `config.locked_by_hand` (≤50) or
  `config.adopt_priority_unsupported` (>100); at least one hand-owned
  definition and no intent on the path else `config.adopt_not_hand_owned`
  (3); value serializes to JSON else `config.adopt_value_unrepresentable`
  (3); identical on every in-scope system else `config.adopt_value_diverges`
  (3, split per system); passes secret scan (`config.secret_value_refused`).
  Output is an ordinary `set` intent in v1 format (v2 only with selector);
  id from `derive_id`. Extra gate item `adopt_equivalent`: on in-scope
  systems value at Q equals P, and on every discovered system toplevel
  drvPath plus assertions are `Equal` or `SourceCouplingOnly` (E9). Failure
  reverts the write (exit 1, reason `adopt_not_equivalent`); evaluation
  decides merge-equality (concatenating `lines` refused).
- **E5 Verified patch path.** Input is a `git diff`-style unified patch,
  UTF-8, ≤1 MiB, ≤64 files; may only modify files; refused if it creates,
  deletes, renames or copies, changes modes, has binary parts or submodule
  entries. Every path must be a tracked regular file at HEAD
  (`path_tracked`). Paths under `nod/`, `.nod.toml`, `flake.lock`, `.git*`
  are refused `config.patch_path_refused` (3). Malformed input is
  `config.patch_invalid` (2). Added lines are secret-scanned. `patch_digest`
  = SHA-256 of the exact input bytes. Apply uses the A13 model: take the
  flock; require clean tree (B8) and P==HEAD; `git apply --check --index -p1
  --whitespace=nowarn -- <0600 temp file under git-common-dir>` (failure
  `config.patch_does_not_apply` (3)); on gate failure or dry-run restore
  each path byte- and index-exactly.
- **E6 Release.** `config_handover{kind:"release", intents:[ids], patch,
  reason, dry_run, commit?}`. Precondition at P: each named intent
  exists/effective and at least one hand definition of its path exists, else
  `config.release_no_hand_definition` (3). Gate: levels 0 and 1 at Q;
  equivalence on every discovered system is `Equal` or `SourceCouplingOnly`;
  ownership has moved: on in-scope systems Q definitions at priority ≤100 of
  each path come only from the intent file and the effective value equals
  the intent value. If definition files are unavailable →
  `unprovable(origin_unavailable)` and the patch is reverted. A shared module
  hand literal reaching unclaimed systems changes those systems →
  equivalence fails and the report says `release_affects_unclaimed_systems`;
  reach is decided by evaluation.
- **E7 Detach.** `config_handover{kind:"detach", intents:[ids], patch?,
  reason, dry_run, commit?}`. Without a patch, a hand definition must
  already exist at P with the same value, else `config.detach_no_hand_definition`
  (3); error details carry a rendered plain-Nix snippet (existing renderer)
  to paste. With a patch, the patch adds the hand definition and the intents
  are deleted in the same Q. Gate: equivalence on all systems; ownership
  moved: path has hand definitions, no intent-file definition, same effective
  value. No frozen/reprove state is needed; whole-repo exit stays
  `config_freeze`.
- **E8 Interactions.** Commit B10 stays plus trailers
  `Nod-Operation: adopt|release|detach` and `Nod-Patch-Digest`;
  `EvidenceRecord` gains optional `patch_digest` (additive; evidence
  `schema_version` stays 1); undo: adopt and detach-without-patch commits
  touch only intents and stay undoable; commits carrying a patch fail
  `config.undo_unsupported` (use `git revert` + `check --full`); freeze and
  upgrade equivalence gates accept `SourceCouplingOnly` (removes the
  freeze/upgrade source-coupled limit); no change to v1/v2 intent bytes, ids,
  `intent_set_digest`, loader, or `ProposalDigest` formula; anchor removal
  fails I1 and reverts; coverage must be `complete`; status fingerprints
  catch concurrent edits (exit 4).
- **E9/E20 Derivation-diff attribution (D5 deviation).** `ClosureDiffPort`
  stays the human realized-closure diff in `fleet_diff`; attribution uses
  derivation graphs before anything is built; reuse with `resolve_closures`
  is binding: the gate proves the exact `drv_path` that `resolve_closures`
  puts in the plan (no second build pipeline). New port
  `DerivationGraphPort::read(drv_paths, bounds) -> DerivationGraph`; the
  infrastructure adapter parses ATerm `Derive(...)` files from the local
  store (avoiding version-dependent `nix derivation show` JSON); unreadable
  store → `unprovable(derivation_unavailable)`. Pure domain module
  `config_drv_diff` pairs derivations top-down by `(name, input name, output
  set)`. At each differing pair, normalize the base under the map
  {already-paired base→candidate drv/output paths}; pairs that become equal
  are *propagated*; remaining are *root causes*. A root cause equal after
  also substituting the base source path with the candidate source path
  (from `SourceState`) is `source_path`, all others `content`. Per-system
  result: `Equal`; `SourceCouplingOnly`;
  `Changed{root_causes, dependency_paths}`;
  `Unprovable(derivation_diff_bound_exceeded | derivation_unavailable)`.
  Bounds: 50,000 derivations visited per system, 8 MiB per `.drv`, ≤64 root
  causes, 16 dependency paths of depth ≤64, all inside
  `closure_timeout_secs`; truncation is flagged. Redaction: derivation names,
  drv paths, changed field names (env *keys*, inputSrcs, builder, args,
  system, outputs); never env values; source path shown as `<source>`.
- **E10 I3 classification.** The A15 three-way rule stays for propose;
  `SourceCoupling` counts as a proven I3 pass only when
  `SourceCouplingOnly` is proved. `ClosureAttribution` gains additive serde
  variants `HandChange` and `UnintendedEffect`. Per-system report gains
  `derivation_diff` (changes `config_check.output` schema). `check --full`
  computes derivation diffs only for out-of-scope systems whose drvPath
  changed. `init --verify` (B6) says whether a closure change is plumbing or
  source coupling.
- **E11 `config_gate`.** New operation (StateChanging, MCP no, long-running,
  feature `config_layer`): input `{base, revision?=HEAD,
  accept_cross_system:[systems], accept_drift:bool}`; both revisions are
  committed snapshots (`source_at_revision`); `base` must be an ancestor of
  `revision` else `config.gate_base_not_ancestor` (3); invalid revision
  `config.gate_base_invalid` (2).
- **E12 Proof.** S = union of scopes of every intent added/removed/modified
  between base and revision (before and after documents). Levels 0 and 1 on
  all systems; Level 2 changed paths over S; I2; Level 4 on **all**
  discovered systems at revision; I3 for each system outside S using four
  evaluations B, C, V_B, V_C. Table: B==C → `Unchanged`, no block; V_B==V_C
  → `CrossSystemReference` with dependency path, blocks unless the system
  is in `accept_cross_system`; V_B≠V_C and V diff `SourceCouplingOnly` → no
  block; V_B≠V_C content changes → `HandChange` reported, no block; B/C root
  causes not covered by the V_B/V_C diff → mixed, blocks unless accepted
  cross-system; evaluation failure → `Unevaluated`, blocks. Drift findings
  block unless `accept_drift` (stricter than the write gate by design).
- **E13 Gate record.**
  `<git-common-dir>/nod-config/gates/<gate_digest>.json`, directory 0700,
  file 0600, atomic, newest 64 kept, written through additive default
  methods on `EvidenceStorePort` (one owner). Fields: `schema_version:1`,
  base/revision commit+tree, loader version/digest, lock digest, env digest,
  `intent_set_digest`, changed ids, S, per-system `{drv_path, in_scope,
  attribution}`, accepts, `GateDecision`, created, actor. `gate_digest` =
  SHA-256 of the canonical record without digest/created/actor
  (deterministic, idempotent). Exit codes: 0 satisfied+recorded; 1 not
  satisfied (report, no record); 2/3/4 as other config operations.
- **E14 Enablement.** `.nod.toml [config_layer] apply_gate = "off"|"required"`,
  default `off`; never written by nod; no CLI flag bypass.
- **E15 Binding.** When `required`, `GitOpsPlan` gets
  `#[serde(default, skip_serializing_if = "Option::is_none")] config_gate:
  Option<{gate_digest, base_revision, revision}>` (digest only; the record
  owns facts). `GITOPS_PLAN_SCHEMA_VERSION` stays 2; with the gate off, plans
  and hashes stay byte-identical (same pattern as `distributed_build`).
  `plan_hash`, approvals and customer-held release authorizations cover the
  gate digest transitively.
- **E16 Check.** In `GeneratePlanUseCase::plan_with_progress_inventory` after
  `resolve_closures` and before any build/transfer/activation, also in
  `fleet_plan`; in `deploy_apply`, `needs_plan` becomes true too
  (`operations/fleet.rs:738-741`). Refusals (all exit 3):
  `config.apply_gate_dirty_checkout`; `config.apply_gate_missing` (message:
  run `nod config gate --base <deployed>`); `config.apply_gate_stale`
  (env/loader/lock digest changed); `config.apply_gate_drv_mismatch`;
  `config.apply_gate_target_unknown`; `config.apply_gate_base_mismatch`
  (record base ≠ last rollout revision when the rollout store exists; without
  one report `base_unverified`). On resume, look the record up again by
  digest; if pruned, re-running `config_gate` reproduces the same digest.
  The sync reconciler builds its own plan; when the gate is required it must
  refuse `config.apply_gate_path_unsupported` and not bypass.
- **E17 Not included.** No building/realizing, no network/remote build from
  config operations, no push/PR/forge, no approval-store changes, no audit
  record. Policy v1 authorizes per capability with an empty host list and
  cannot distinguish release from detach (documented).
- **E18 Catalog.** Add `config_gate` and `config_handover`, both
  StateChanging, MCP no, approval unsupported. Counts: enabled 76→78; default
  stays 69; MCP stays 70/67/38.
- **E19 CLI.** `nod config adopt <OPTION> (--on…|--all|--tag|--role)
  --reason T [--dry-run] [--commit [--branch]]`; `nod config release <ID>…
  --patch FILE --reason T [--dry-run] [--commit]`; `nod config detach <ID>…
  [--patch FILE] --reason T [--dry-run] [--commit]`; `nod config gate
  --base REV [--revision REV] [--accept-cross-system SYS…] [--accept-drift]`;
  `nod config export --intent ID…`. Exit codes 0–4 as CFG-3.
- **E20 Schemas.** New `config_gate.{input,output}`,
  `config_handover.{input,output}`; additive changes to `config_propose`,
  `config_check.output`, `config_export.input`, `capabilities_list`;
  `GitOpsPlan` optional field (regenerate fleet_plan schema if the snapshot
  changes) with `UPDATE_SCHEMAS=1 cargo test --test schema_snapshots`.
- **E21 New proof reasons.** `derivation_unavailable`,
  `derivation_diff_bound_exceeded`, `source_coupling_attributed`,
  `hand_change`, `unintended_effect`, `cross_system_unaccepted`,
  `drift_unaccepted`, `adopt_not_equivalent`, `release_not_equivalent`,
  `release_ownership_not_moved`, `release_affects_unclaimed_systems`,
  `detach_not_equivalent`, `detach_ownership_not_moved`, `base_unverified`.
- **E22.** No NodeConfig/NixOS module change; the only `.nod.toml` addition
  is E14; no state-version change; the agent guide gains the gate and
  hand-boundary operations.

### 21.2 Proof and verification

Domain property/unit tests for derivation diff (pairing, propagation, source
substitution, determinism, bounds/truncation), the E12 truth table,
`gate_digest` determinism/sensitivity, the E16 truth table, patch grammar,
adopt admission, handover gate monotonicity and golden GitOpsPlan hash
(unchanged when `None`, changed when `Some`). Application fakes cover every
`config_gate` path; `fleet_plan`/`deploy_apply` with gate required (each
refusal before any deployer/builder/transfer call); resume; gate off plan
hash byte-identical; adopt/release/detach kept/dry-run/revert/refusals;
authorization before writes; feature off; sync reconciler refusal.
Infrastructure covers ATerm parser goldens (malformed/oversized), `git apply`
restore exactness (odd filenames, CRLF), gate store permissions/atomicity/
pruning and the updated `config_layer_integration` source-coupling
expectation. Ignored real-Nix e2e covers init, adopt+commit, release
patch+commit, detach with patch+commit, freeze on a source-coupled fixture,
`config gate`, `fleet_plan` with required carrying the digest, ungated hand
commit refused at deploy, drvPath without nod on PATH equals hand and
unchanged `flake.lock`. Pure Nix checks `intent-loader`, `intent-loader-v2`,
`intent-existing-repo`, `intent-existing-repo-v2`, `module-eval`,
`state_compat` stay green; no module change adds no VM. Honest limit: no real
deploy-refusal VM.

### 21.3 Implementation notes

Implemented on `develop` (2027-01-01) on the approved CFG-4c contract:
- Derivation attribution: `config_drv_diff` pure module and
  `DerivationGraphPort`/`AtermDerivationGraph` (ATerm `Derive(...)` parser;
  verified on Lix 2.95.4 and CppNix 2.35.6, both emit `Derive([`); bounds
  50k derivations, 8 MiB per `.drv`, 64 root causes, 16 paths depth 64,
  truncation flags, env values never returned, source paths redacted to
  `<source>`). `check --full` now computes diffs only for out-of-scope systems
  whose drvPath changed; `SourceCoupling` is a proven I3 pass only for
  `SourceCouplingOnly`; `HandChange`/`UnintendedEffect` are additive; freeze
  and upgrade equivalence gates accept `SourceCouplingOnly`; `init --verify`
  reports source coupling versus plumbing (`source_coupling_attributed` /
  `hand_change`). Derivation-diff planning and gate reuse resolve_closures'
  exact `drv_path`; the plan/gate drvPath probe passed on clean and
  source-coupled fixtures in `/tmp/opencode`.
- `config_gate` (new StateChanging catalog operation, MCP no): committed
  `source_at_revision` snapshots, ancestry check, levels 0/1 all systems,
  level 2 changed paths over S, I2, level 4 all systems, four-evaluation I3
  (B, C, V_B, V_C) with the E12 truth table, drift blocking unless accepted.
  Gate records live under `<git-common-dir>/nod-config/gates/<digest>.json`
  (0700/0600, atomic, newest 64) through additive `EvidenceStorePort`
  methods; `gate_digest` hashes the canonical record excluding
  digest/created/actor. Record field names used:
  `in_scope_systems` (S), `changed_ids`, `systems[{system,drv_path,in_scope,
  attribution}]`, `accepts`, `decision`, `base_commit/base_tree`,
  `revision_commit/revision_tree`, `loader_version/loader_digest`,
  `lock_digest`, `environment_digest`, `intent_set_digest`, `created`,
  `actor`.
- Apply gate: `[config_layer] apply_gate = "off"|"required"` (default `off`,
  strict mirror; never written by nod), optional `GitOpsPlan.config_gate`
  omitted when off so existing plan hashes are byte-identical; when required
  `plan_hash`/approvals cover `{gate_digest, base_revision, revision}`.
  `GeneratePlanUseCase` checks after `resolve_closures` (covers `fleet_plan`
  and `deploy_apply`; `deploy_apply` also computes plans when required),
  verifies clean checkout, missing/stale/dirty/target/drv/base refusals,
  re-verifies resumed plans by digest, and the sync reconciler refuses
  `config.apply_gate_path_unsupported`. Deviation/clarification: the plan
  binding carries an additive optional `base_unverified: true` field
  (`skip_serializing_if false`) when no rollout baseline exists, so the
  E16 `base_unverified` report is observable in the plan/schema. The
  derIVER check uses `loader_file_detection` + `eval_environment` digests.
- Adopt: `ProposeOp::Adopt` rejects collection lists/attrsets, non-100
  priority (≤50 `locked_by_hand`, other non-100 including 51..99 and
  unavailable `adopt_priority_unsupported`), non-hand/no-intent paths,
  unserializable/secret values and divergent values; writes an ordinary
  set intent (v1 unless selector), `derive_id` v2 formula; gate item
  `adopt_equivalent` verifies in-scope values and all-system drvPath+assertion
  equality/source-coupling; operation/evidence/trailer is `adopt`.
- Verified patch path and handover: domain `config_patch` parses UTF-8
  unified diffs ≤1 MiB/≤64 files, only modifications, rejects
  create/delete/rename/copy/mode/binary/submodule and reserved paths
  (`nod/`, `.nod.toml`, `flake.lock`, `.git*`), scans added lines for
  secrets, SHA-256 exact bytes; Git adapter checks tracked regular files at
  HEAD via `ls-tree`, applies via `git apply --check --index -p1
  --whitespace=nowarn --` with a 0600 temp file under git-common-dir, captures
  byte/index receipts and restores exactly (CRLF and quoted odd names tested).
  `config_handover` (new StateChanging catalog operation) implements release
  and detach with levels 0/1, all-system equivalence (Equal or
  SourceCouplingOnly, assertions equal), release ownership at priority ≤100
  restricted to the intent file with equal effective value, detach ownership
  all hand definitions/no intent definition/same value,
  `origin_unavailable` when definition metadata is unavailable,
  `release_affects_unclaimed_systems` for unclaimed systems, detach-without-
  patch refusal with rendered snippet details, combined patch+intent write
  with exact rollback, clean-tree/P==HEAD requirement, fingerprint
  concurrency checks, dry-run revert and evidence with optional
  `patch_digest`. Compose trailers add `Nod-Patch-Digest`; undo refuses
  commits with a patch trailer or non-intent diff (`config.undo_unsupported`)
  while adopt and detach-without-patch stay undoable. `config_export` gains
  `--intent`/`intents` filter (`config.intent_not_found` on unknown ids).
- Catalog counts: enabled 78 (default 69, MCP 70/67/38); new schema snapshots
  `config_gate.*` and `config_handover.*`; additive updates to
  `config_propose.input` (`adopt` enum), `config_export.input` (`intents`),
  `config_check.output`/`config_propose.output` (`derivation_diff`),
  `capabilities_list.output` and GitOps plan-bearing schemas
  (`config_gate` optional field). No NodeConfig/NixOS module/state-version
  change; only `.nod.toml` addition is `apply_gate`; agent guide documents
  gate and hand-boundary commands.

Verification and deliberate limits: domain tests (520 lib plus property
suites), application tests (537 lib; `config_existing_repo_service` 13,
`config_propose_service` 5), infrastructure config_layer tests
(37 including ATerm parser goldens/bounds, gate store permissions/atomicity/
pruning, patch apply/restore exactness), real-Nix ignored e2e
`config_cfg4c_e2e` (adopt+commit, deterministic gate record, release
patch+commit, undo patch refusal, detach patch+commit, nodless plain eval,
source-coupled freeze; 16.63 s warm), existing CFG-4a/4b e2e (16.55 s/33.41 s),
CFG-3 full attribution real test (7.63 s), `config_cli` 6/6, `mcp_server`
11/11, `cli_contract` 22/22, `state_compat` 13/13, schema snapshots 2/2
(CLI/MCP/contract/state tests run under a private user/mount namespace
masking host `/etc/nod` and `/var/lib/nod`, whose identity pin otherwise
fails without `/var/lib/nod/private/node.key`). `cargo fmt --all -- --check`
passed; `cargo clippy -p nod-domain -p nod-application -p nod-infrastructure
-p nod-engine --all-targets -- -D warnings` and `cargo clippy -p nod
--all-targets -- -D warnings` passed. Nix checks on the clean committed tree
`846ea73` (Lix 2.95.4, run locally on `mob-nb-01`):
`nix build --no-link 'git+file://'$PWD'#checks.x86_64-linux.intent-existing-repo-v2'`,
`...intent-loader-v2` and `...module-eval` all exited 0 (`module-eval`
finished the release `nod` build phase in 9m28s and evaluated the module
output). The planned `--offline` invocation initially failed because pinned
nixpkgs bootstrap outputs (`stdenv-linux-no-cc`) were absent from the local
store; the passing runs used the configured substituters to fetch that path.
The fixture/git e2e above also ran via the Rust test with real Nix.
Limits: `config_gate` proof implementation is direct rather than sharing
`check_config` report structures; entry point is `config_propose` adopt only
(no package adopt since derivations do not serialize to JSON); `apply_gate`
is checked in `fleet_plan`/`deploy_apply` and refused in sync reconciler, with
no real deploy-refusal VM; policy v1 still cannot distinguish release from
detach and no audit record/daemon route/MCP writes (CFG-5/7).

## 22. CFG-4d implementation contract — repo-own option preference and in-scope brings

> **Status:** implemented off by default on `develop` (2027-01-02): F1–F18
> with the approved F19–F30 definition-index/batched-values fallback and
> F26 measurement gate passed (see §22.3 implementation notes, deviations and
> limits). Trigger: **maintainer direction 2027-01-01 (autonomous roadmap execution; own operations: existing nixfiles fleet)** — recorded as maintainer direction, not as a verified need; CFG-1 R9 evidence (spec §11.3) shows the repo-feature bypass pattern in nixfiles; nixfiles use of brings/preference output is unverified. This section is the normative contract; there is no new ADR for that slice.
> ADR-095 status records that "prefer" is implemented as reporting. No new
> stored state, catalog operation, schema version, loader change or
> NodeConfig/NixOS module/`.nod.toml` key is added by this slice.

### 22.1 Scope, trigger and contract F1–F18

- **F1 Scope.** In: (a) declaration provenance on option descriptors;
  (b) in-scope brings: option diff plus in-scope derivation root causes via
  `config_check --full --brings` and `config_propose --brings`; (c)
  repo-alternative ("bypass") findings: on by default in propose and explain,
  in `check --full` only with `--brings`; (d) opt-in counterfactual comparison
  `--compare-alternatives`. Out: natural-language resolver/ranking/`nod add`
  and Policy v2 enforcement (CFG-5/7); blocking gate on bypass; brings in
  `config_gate`/apply gate/export/handover; out-of-scope brings beyond CFG-4c
  I3 attribution; whole-inventory option diff for hand-only changes;
  HM/darwin; stored preference data; brings on by default.
- **F2 Trigger record.** The trigger sentence above is recorded in this
  section status, the roadmap row/record and ADR-095 status before the first
  code commit; no new ADR; ADR-095 status records that "prefer" is implemented
  as reporting. No new stored state.
- **F3/F4 Declaration provenance (derived per system).** `option_lambda` and
  the admissibility lambda also return `declarations` (no extra evaluation).
  Infrastructure normalizes each declaration file like definition owners
  (`evaluation.rs` `normalize_origin_file`/`classify_owner`): inside the
  source root becomes a repository-relative path; otherwise
  `<external>/…` with the `/nix/store/<hash>-<name>` prefix stripped; a
  missing file is unknown. Pure domain function
  `declaration_origin(files) -> repo | external | mixed | nod | unknown`;
  `nod` = every repository-side file is on the existing `NodPath` allowlist
  (`nod/loader.nix`). No option names or conventions live in
  domain/application. Across systems an option counts as `repo` only when it
  is `repo` on every evaluated system. `OptionDescriptor` gains
  `#[serde(default)] declared_in: Option<DeclarationOrigin>` and
  `declaration_files: Vec<String>` (at most 8, sorted). Additive.
- **F5 Flags.** `ConfigCheckInput.brings` requires `depth: full`, else
  `config.brings_requires_full` (exit 2). `ConfigProposeInput.brings` and
  `compare_alternatives`; `compare_alternatives` requires `brings`, else
  `config.compare_requires_brings` (exit 2). CLI: `--brings` and
  `--compare-alternatives` on `nod config check --full` and on every write
  command that goes through propose.
- **F6 Evaluations compared.** Propose compares P versus Q on resolved
  in-scope systems (P/Q differ only in nod paths, so non-source-coupling diff
  is caused by the change). `check --full` compares base versus candidate on
  S = union of scopes of intents differing between base and candidate intent
  sets, plus the `--on` system when given; if S is empty the brings result is
  `not_evaluated(no_intent_change)`. The gate's changed-intent logic moves to
  a shared pure `intent_set_delta(before, after) -> {ids, systems, paths}`
  (from `gate_config.rs`); the gate is refactored to use it with tests
  unchanged.
- **F7 New query.** `SurfaceQuery::OptionSnapshot { bounds, counterfactual:
  Vec<IntentDocument> }` returns `Observation::OptionSnapshot { entries,
  scanned, truncated, failed_namespaces }`.
  - Entry: `{path, highest_prio, files (≤8, owner-classified), value:
    ValueRepr, value_truncated, declared_in}`.
  - Selection: non-internal options with at least one definition.
  - Bounded serializer written in Nix: depth ≤4; ≤64 items per level; strings
    longer than 1 KiB replaced by a hash; derivation shown as a name-only
    marker (no `outPath`/instantiation); functions and truncated parts become
    markers. Each option value is wrapped in `tryEval`.
  - Errors `tryEval` cannot catch (R7): retry once per top-level option
    namespace and list failing namespaces → `unprovable(
    option_snapshot_incomplete)`.
  - Limits: 25,000 options, 32 MiB output, `closure_timeout_secs`.
  - Values are redacted by the existing redactor before `ValueRepr` is built.
  - Base view uses `with_base_view`; counterfactual uses `extendModules` with
    frozen renderer output.
- **F8 Pure diff.** `nod-domain/src/config_brings.rs` `diff_snapshots`:
  entries matched by path; changes `added`/`removed`/`modified` (bounded value
  differs). Source coupling: strings compared after substituting the base
  source path with the candidate source path (same as CFG-4c); entries that
  become equal are counted as `source_coupled`, not listed. Definition-only
  changes (files/priority change, value equal) are counted, not listed.
  Attribution first match wins: `direct` (path is the target of a changed
  intent applied on that system); `intent` (winning definition comes from
  another nod file); `repo` (winning definition in a hand-owned repository
  file; for removals use base); `external` (all winning definitions outside
  the repository); `unknown`. Each entry carries `declared_in`. Listing sorted
  by path segments, at most 256 per system, exact `options_total`, `truncated`
  flag. Per-system result: `proven` when both snapshots complete;
  `unprovable` on scan truncation/failed namespaces; `not_evaluated(timeout |
  …)`.
- **F9 Closure brings.** `derivation_diff_for(P drv, Q drv)` on in-scope
  systems reusing the CFG-4c diff bounds/redaction. Q `drvPath` is reused from
  level 4; P costs one extra `drvPath` evaluation per in-scope system. Only
  with `--brings`.
- **F10 Repo-alternative preference (R9).** Trigger: set/add/override/
  remove/adopt change whose target T is `external` or `mixed` on in-scope
  systems. An option declared in the repository never produces a finding.
  Steps: query T on the P base view of up to 16 other discovered systems
  sorted by name; keep winning definitions that are hand-owned,
  repository-relative, outside the intents directory and not on `NodPath`; if
  any remain, run one new `SurfaceQuery::RepoOptionIndex` on the first
  reference system (options declared in the repository with files/types);
  candidates must be declared in the reference file, declared in the
  repository on both reference and target systems, `bool` or serializable
  scalar, different on reference than target in P, at most 4.
  - Finding: `RepoAlternative { target_path, reference_systems,
    reference_files, candidates[{path, type_name, value_on_reference,
    value_on_target}], basis: same_file_declaration | repo_definition_only,
    comparison? }`. `same_file_declaration` is labelled a heuristic, not
    proof. If the repo module is already active on the target, the existing
    `overrules_hand`/`shadowed` states cover it, so no finding is emitted.
  - Appears (never blocking; status/write gate/`config_gate`/exit codes
    unchanged): `ProposeReport.preference`; `ExplainReport.preference` from
    existing reach data plus at most one index query; `check --full --brings`.
- **F11 Comparison (`--compare-alternatives`, opt-in).** For at most 2
  candidates, run admissibility of transient `set R = value_on_reference` on
  the P base view plus secret scan; refusal drops the candidate with
  `alternative_not_admissible`. OptionSnapshot of P plus the counterfactual
  (never written, no lock) is diffed against P. Result
  `AlternativeComparison { verified, common, bypassed (≤64), extra (≤64),
  result }`; `verified` means T appears in the alternative's brings with the
  same value. Method label `rendered_extension`. Out-of-scope effects are not
  computed (limitation `alternative_out_of_scope_not_evaluated`).
- **F12 Outputs.** `CheckReport.brings: Option<BringsReport>` skipped when
  `None`; `OptionDescriptor` provenance fields; `ExplainReport.preference`;
  `ProposeReport.preference` skipped when empty; report `schema_version` stays
  1. Limitations: `option_diff_deferred` is replaced by
  `option_diff_not_requested` when `--brings` is not set; with brings add
  `brings_definition_bearing_only`.
- **F13 New proof reasons.** `option_snapshot_incomplete`,
  `option_snapshot_bound_exceeded`, `option_snapshot_unavailable`,
  `no_intent_change`, `alternative_not_admissible`,
  `alternative_value_unrepresentable`.
- **F14 Budget.** Existing total timeouts (propose 900 s); timeout becomes a
  per-system `not_evaluated(timeout)`, never a check failure.
- **F15 Catalog/interfaces.** No new operation and no new CLI command;
  `cli_policy` unchanged; counts stay 69 default (MCP 67 / 35 read-only) and
  78 enabled (MCP 70 / 38). `config_check`/`config_explain` stay read-only MCP
  tools with the new fields; `config_propose` stays off MCP. Regenerate
  schemas: `config_check.{input,output}`, `config_propose.{input,output}`,
  `config_explain.output`, and any other snapshot embedding
  `OptionDescriptor`.
- **F16 State/policy.** No change to stored artifacts, evidence/gate records,
  `ProposalDigest`, v1/v2 intent bytes/ids/loader, NodeConfig/NixOS module/
  `.nod.toml`, Policy v1 (same capabilities; `require_approval` fails closed),
  no audit record.
- **F17 Security.** Evaluation pure, IFD off, `--no-update-lock-file`;
  evaluating drvPaths writes `.drv` only and builds nothing; values are
  redacted and bounded, no descriptions; counterfactual intents are never
  written; secret-like alternative values drop the candidate.
- **F18 R9 case.** Synthetic fixture without nixfiles names: repo feature
  module declares a repo-own bool and defines upstream options under `mkIf`;
  reference system has the feature on. An intent on the upstream path gives
  `same_file_declaration`; comparison `bypassed` includes backup/contract
  (monitoring) options. An intent on the repo option lists those options as
  brings attributed `repo` or `external`. Monitoring on another host stays
  CFG-4c `cross_system_reference` with a dependency path.

### 22.2 Proof and verification

Domain property/unit tests for `declaration_origin` truth table,
`diff_snapshots` matching/source substitution/definition-only/attribution
order/bounds/truncation/determinism, `intent_set_delta` (gate refactor with
existing tests unchanged), candidate guards and comparison set algebra.
Application fake-adapter tests for brings on/off plus the two exit-2 errors,
`no_intent_change`/timeout/incomplete snapshot, preference finding each
basis/none/reference truncation/non-blocking status and gate, comparison
verified/not verified/not admissible, feature off, policy deny before
evaluation and no writes during comparison. Infrastructure goldens for
snapshot/index/declarations lambdas, serializer bounds/markers, namespace
retry and rendered-extension quoting. Ignored real-Nix e2e
`config_cfg4d_e2e`: synthetic fixture with repo feature module, two hosts
(reference on, target off) and aggregator host; upstream-path proposal gives
the finding and comparison `bypassed` includes backup+contract; repo-option
proposal lists expected brings; `flake.lock` unchanged; budget <120 s warm.
No new Nix check and no VM. Existing `intent-loader`, `intent-loader-v2`,
`intent-existing-repo`, `intent-existing-repo-v2`, `module-eval`,
`state_compat`, `config_cli`, `mcp_server`, `cli_contract`, schema snapshots
and CFG-2/3/4a/4b/4c e2e tests stay green.
**Measurement gate:** warm snapshot time, RSS and entry count on the fixture
plus a nixfiles scratch copy (read-only, no getFlake on the checkout,
preferably hom-wrk-01). If >60 s warm per system or >2 GB RSS: stop at the
measurement commit and report measurement plus fallback (definition index
files/priority without values + one batched value query for ≤256 changed
paths); do not silently redesign.

### 22.3 Implementation notes

Stopped at the measurement gate on `develop` (2027-01-02, `mob-nb-01`,
Lix 2.95.4).

Implemented:
- **Domain (commit 1):** `DeclarationOrigin` and pure
  `declaration_origin(files)` / `declaration_origin_across_systems` (truth
  table: repo/external/mixed/nod/unknown; `nod` checks the existing
  `NodPath` allowlist); additive `OptionDescriptor.declared_in` /
  `declaration_files` (≤8 sorted) and `AdmissibilityObservation` provenance;
  new `SurfaceQuery::{OptionSnapshot{ bounds, counterfactual },
  RepoOptionIndex}` and `Observation::{OptionSnapshot, RepoOptionIndex}`
  DTOs; pure `config_brings` (`diff_snapshots` matching, source-path
  substitution, source-coupled/definition-only counters, first-match
  attribution direct/intent/repo/external/unknown, 256-entry listing bound
  with exact `options_total`, candidate guards, comparison set algebra,
  `alternative_verified`); shared `intent_set_delta` in `config_intent.rs`
  with `config_gate` refactored onto it (existing gate test unchanged);
  unit/property tests (domain lib 532 passed; `config_layer_properties` 5,
  `config_intent_properties` 7).
- **Infrastructure (commit 2):** `option_lambda`, admissibility lambda and
  `descriptorFor` return option `declarations` with no extra evaluation;
  normalized repo-relative / `<external>/…` declaration files with
  `/nix/store/<hash>-<name>` prefix stripped and owner classification;
  bounded snapshot Nix serializer (depth 4, 64 items/level, strings >1 KiB
  hash markers, derivation name-only markers, function/unserializable/depth/
  items markers, `tryEval` + `seq`/`toJSON` around each option value,
  redactor before `ValueRepr`); `OptionSnapshot` uses `with_base_view` and
  `extendModules` with frozen renderer output for counterfactuals, closure
  timeout, 25k options/32 MiB output bounds, namespace listing and one
  retry per top-level namespace on evaluator failure with
  `failed_namespaces`; `RepoOptionIndex` walks non-internal repo-declared
  options with files/types; golden and parser tests for lambdas, bounds,
  normalization, owner/declaration/redaction parsing, namespace retry,
  `rendered_extension` quoting and index parsing.
  **Selection deviation/interpretation:** NixOS represents option defaults
  as priority-1500 definitions; forcing default-only options forces their
  default expressions (including broken ones) and caused R7 failures. The
  snapshot therefore selects definition-bearing options with
  `highestPrio < 1500` (explicit definitions), omitting default-only
  options. Intent add/remove still surfaces as added/removed because the
  other side is explicit; definition-only and source-coupled counters cover
  the rest. This is recorded as a deviation for review.
  **Observed R7 limit:** on the synthetic fixture `services` failed even in
  the per-namespace retry because Nixpkgs' obsolete-option abort
  (`services.grafana-image-renderer.settings.rendering.args` renamed to
  `browser.flag`) is not catchable by `tryEval`; the result carries
  `failed_namespaces=["services"]`, which F8 maps to
  `unprovable(option_snapshot_incomplete)`.

**Measurement gate (original F7 snapshot; exceeded and superseded):**
- The first `OptionSnapshot` implementation measured warm 62.867 s per system
  on the synthetic fixture (cold 63.188 s, 152 entries, failed namespaces
  `["services"]` due to the uncatchable Nixpkgs renamed-option abort; test
  process VmHWM 10,760 kB) and the nixfiles scratch copy aborted under
  IFD-disabled evaluation (no complete warm snapshot). Under §22.2 this
  stopped CFG-4d at commit `d379637`. The approved fallback is recorded in
  §22.4 and replaces F7/F8 value/selection parts.

**F26 fallback measurement (accepted, continuing; `mob-nb-01`, Lix 2.95.4,
working tree after `d379637`, scratch copy `/tmp/opencode/nixfiles-cfg4d-scratch`,
`hom-wrk-01` not reachable/not used):**
- Synthetic fixture `alpha`: `DefinitionIndex` cold 3.307 s, warm **2.173 s**
  per system, entries **486**, scanned **486**, skipped_internal **1830**,
  truncated false, failed **[]** (required functional check passed; the
  `abortDefault` leaf was not forced), observation bytes 168,349 (parsed JSON
  size proxy; raw Nix stdout not captured), child max RSS **577,040 kB**
  (VmHWM test process 8,112 kB). `OptionValues` 256 bench paths: **0.673 s**,
  entries 256, evaluations 1 (no bisection), observation bytes 25,761.
  Both within accept budgets (§22.4 F26: ≤15 s/≤1.5 GB/≤8 MiB; ≤10 s).
- nixfiles scratch `cld-edge-01` (R9 PostgreSQL host): `DefinitionIndex` cold
  5.135 s, warm **3.114 s**, entries 399, scanned 399, skipped_internal 1988,
  truncated false, failed **[]**, observation bytes 167,787, child max RSS
  **744,072 kB** (~727 MiB). Within accept (≤30 s, ≤2 GB).
- nixfiles scratch `mob-nb-01` (IFD-using host): `DefinitionIndex` cold
  8.149 s, warm **3.821 s**, entries 414, scanned 414, skipped_internal 1987,
  truncated false, failed **[]**, observation bytes 173,144, child max RSS
  795,392 kB (~777 MiB). The metadata-only index avoided forcing values and
  did not hit the earlier IFD failure; no `not_evaluated` was needed here.
- Gate result: accepted, continue from commit 2b. No hard stop.

**Final implementation (2027-01-02; commits `eb0bf42`, `72ac7f9`, `663b8c5`):**
- **Check/explain/propose/comparison:** `ConfigCheckInput { brings,
  compare_alternatives }` and `ConfigProposeInput { brings,
  compare_alternatives }` enforce `config.brings_requires_full` and
  `config.compare_requires_brings` (exit 2) before evaluation; CLI `--brings`
  and `--compare-alternatives` exist on `config check --full` and every write
  command through propose (set/add/override/exclude-module/remove/refresh/
  retract/adopt/undo/propose `--file`). `check --full --brings` computes S
  from shared `intent_set_delta` plus `--on`, compares the two sides with
  `DefinitionIndex` + `OptionValues`, adds per-system `derivation_diff`
  (P drvPath extra evaluation; Q reused from level 4), maps index/value
  timeouts to per-system `not_evaluated(timeout)` and failures to the F23
  reasons, emits `BringsReport` (`option_diff` with `candidates_total`,
  `unclassified`, `coverage = "explicit_definition_changes"`, `source_coupled`,
  `definition_only`), and computes preference findings only with `--brings`.
  Limitations replace `option_diff_deferred` with `option_diff_not_requested`
  when brings is off, and add `brings_definition_bearing_only`,
  `brings_value_only_changes_not_listed` and
  `brings_source_coupling_fetched_only` when on; `--compare-alternatives` adds
  `alternative_out_of_scope_not_evaluated`.
- **Preference (F10/F24):** on by default in propose and explain; in
  `check --full` only with `--brings`. Trigger requires a descriptor
  `declared_in` external/mixed on in-scope systems (repo/nod-owned options
  never produce findings); active hand repo definitions on target suppress it.
  Reference search queries T on P base view for target systems and up to 16
  other discovered systems sorted; winning hand repo definitions are collected;
  one `RepoOptionIndex` query on the first reference system feeds candidates
  (reference file match → `same_file_declaration`, fallback repo-declared →
  `repo_definition_only`); two `OptionValues` calls (reference candidate view,
  target P base view, ≤4 candidates) guard scalar/bool values, different
  values and secret patterns. Explain reuses existing reach observations plus
  at most one index query. Findings are reporting-only (status, gate,
  `config_gate` and exit codes unchanged).
- **Comparison (F11/F25):** `--compare-alternatives` tries at most 2
  candidates: secret scan and admissibility of transient `set R =
  value_on_reference` on P base view, one `DefinitionIndex` with
  counterfactual frozen-renderer output, one `OptionValues` with
  counterfactual (plus P base values), `index_candidates`/`classify_brings`,
  set algebra against the proposal's brings (`common`, `bypassed ≤64`,
  `extra ≤64`), `verified` from T's alternative candidate value, method
  `rendered_extension`, limitation `alternative_out_of_scope_not_evaluated`;
  refused candidates are dropped with `alternative_not_admissible` (or
  unrepresentable) and never written/staged/locked. `view_eval_lambda`
  composes `with_base_view` and `extendModules` over the frozen renderer.
- **Outputs/reasons:** `CheckReport.brings` (`skip_serializing_if None`),
  `ExplainReport.preference`, `ProposeReport.preference` (skip empty),
  `OptionDiff` fields above, additive `OptionDescriptor` provenance; schemas
  regenerated for `config_check.{input,output}`,
  `config_propose.{input,output}`, `config_explain.output` (no other schema
  embeds the old snapshot types). No new catalog operation, no count change
  (69 default / 78 enabled / MCP 70/67 / read-only 38), no loader/schema
  version/stored state/NodeConfig/NixOS module/`.nod.toml` change, no audit
  record; policy v1 unchanged (`require_approval` fails closed).
- **Deviations/interpretations recorded:** (a) F23 domain functions landed in
  `eb0bf42` with the fallback types (commit plan item 3 folded into fallback
  commit; app surface landed in `72ac7f9`); (b) selection uses
  `highestPrio < 1500` (explicit definitions; default-only options omitted;
  direct intent targets always fetched), as allowed in F20; (c) preference
  target repo-declaration is established from the shared repo reference index
  plus target `OptionValues` presence/difference (no second target
  `RepoOptionIndex`, keeping one metadata index call per F24); (d) comparison
  computes one P base `DefinitionIndex` per finding and reuses it across
  candidates; a second candidate is tried only when the first is refused or
  not verified (at most 2); P base values are fetched per candidate batch
  rather than reused from proposal normal-view brings; (e) explain preference
  uses existing reach (candidate-view) observations as F24 permits;
  (f) `existing` preference dropped reasons use the F28 reason constants
  internally without adding a new output field.
- **Proof (local `mob-nb-01`, Lix 2.95.4):** measurement accepted (fixture
  `DefinitionIndex` warm 2.173 s, 486 entries, `failed: []`, 577,040 kB child
  RSS; `OptionValues` 256 paths 0.673 s, evaluations 1; nixfiles scratch
  `cld-edge-01` warm 3.114 s, `failed: []`, 744,072 kB; `mob-nb-01` warm
  3.821 s, `failed: []`, 795,392 kB). Domain 530 lib tests (5
  `config_layer_properties`, 7 `config_intent_properties`); application lib
  540 tests (including F22 bring/budget/error and preference basis/guard
  fakes, exit-2 contract tests); infrastructure config_layer 43 lib tests and
  9 non-ignored integration tests (goldens, parser/redaction, bisection, cap,
  output bound, index retry, repo index, files digest/quoting); schema
  snapshots 2/2; ignored `config_cfg4d_e2e` 1/1 (8.25 s warm: upstream intent
  finding `same_file_declaration`, verified comparison bypassing
  `upstream.backup`/`upstream.contract`, repo-option brings with
  repo/external attribution, empty preference, unchanged `flake.lock`).
  Limits: F27 coverage tokens apply (metadata-identical value-only changes
  and source coupling of unfetched paths are not listed; closure brings F9 is
  the backstop); comparison out-of-scope effects not computed; default-only
  options omitted; IFD/error hosts surface `not_evaluated(
  definition_index_unavailable)` or `unprovable(definition_index_incomplete)`;
  no full `cargo test --workspace`; Nix checks rerun on the clean docs tree.

### 22.4 CFG-4d fallback amendment — definition index and batched option values (F19–F30)

This amendment supersedes F7 and the value/selection parts of F8; it amends
F11/F12/F13/§22.2/§22.3. Core stays derived-only: no stored state, no new
catalog operation, no loader change, no schema v3, preference non-blocking,
brings/compare opt-in.

- **F19 What replaces what.** Remove `SurfaceQuery::OptionSnapshot`,
  `Observation::OptionSnapshot`, `OptionSnapshotEntry`,
  `OptionSnapshotObservation`, `option_snapshot_lambda`, the old
  namespace-listing/retry loop and old snapshot tests/integration cases (not
  ignored). Keep/rename the bounded Nix serializer `ser` and string helper
  for `OptionValues`; `OptionSnapshotBounds` becomes `OptionValueBounds
  { max_depth: 4, max_items_per_level: 64, max_string_bytes: 1024,
  max_output_bytes: 8 MiB }` (no `max_options`).
- **F20 `SurfaceQuery::DefinitionIndex { counterfactual }` →
  `Observation::DefinitionIndex(DefinitionIndexObservation { entries, scanned,
  skipped_internal, truncated, failed: Vec<IndexFailure{namespace}> })`.**
  Entry: `{path, highest_prio (<1500), definition_count, files (≤8 sorted,
  normalized + owner-classified), files_total, files_digest (Rust SHA-256
  over full sorted normalized file list), declared_in, declaration_files
  (≤8)}`. Selection: options neither internal nor invisible with
  `highestPrio < 1500` (defaults are priority-1500 definitions; `<1500` is an
  explicit module definition including `mkDefault` 1000); default-only
  options never listed. `skipped_internal` counts skipped internal/invisible
  options. One evaluation walks `cfg.options`, skips `_` names and stops at
  option nodes; per option metadata is wrapped in
  `tryEval (deepSeq [...] ...)` emitting `{path, failed=true}` on caught
  failure, counted in `failed` under namespace `<path[0]>`. Never forces
  `opt.value`, apply, descriptions or defaults. Files are normalized per side
  against that side's source root; digest equality survives store-root
  differences. Uncatchable failure (abort/missing attr/IFD): one retry via a
  metadata-only namespace listing and one index evaluation per namespace;
  failing namespaces go to `failed`; if listing fails the query errors
  `config.evaluation_failed` and the system result is
  `not_evaluated(definition_index_unavailable)`; IFD-classified failures do
  not yield partial results (query errors, `not_evaluated`). Bounds: 25,000
  options; output >32 MiB returns `config.invalid_result` mapped to
  `unprovable(definition_index_bound_exceeded)`; `closure_timeout_secs`.
- **F21 Sides/views.** Unchanged F6: propose P vs Q; `check --full` base vs
  candidate on S; comparison P vs P+counterfactual. Two index evals per
  in-scope system plus one per compared candidate; P index is computed once
  per system and reused in application memory for proposal brings and
  comparison (no cache port change).
- **F22 `SurfaceQuery::OptionValues { paths (1..=256 sorted unique), bounds,
  counterfactual }` → `Observation::OptionValues(OptionValuesObservation {
  entries (one per requested path, request order), evaluations (≤24) })`;
  entry `{path, present, value: ValueRepr, value_truncated}`.** Empty/>256/
  unsorted paths are programming errors `config.invalid_result` before
  evaluation. Per path explicit traversal in `cfg.config` (`lookup`);
  missing option → `present:false`, `Unavailable{option_not_declared}`; else
  `tryEval (seq (toJSON (ser 0 v).value) ...)` with bounds (depth 4, 64
  items/level, >1 KiB strings hash marker, derivation name-only markers,
  function/unserializable markers); caught failure → `Unavailable{
  evaluation_failed}`; existing redactor before `ValueRepr`. Uncatchable
  failure bisects recursively; singleton failure →
  `Unavailable{value_query_aborted}`; evaluator-call cap 24, unresolved paths
  also `value_query_aborted`; query still `Ok`. Output cap 8 MiB → every
  entry `Unavailable{value_output_bound}` →
  `unprovable(option_values_bound_exceeded)`.
- **F23 Pure diff.** `index_candidates(a, b, direct)` matches by path:
  added/removed/definition_changed (`highest_prio`, `definition_count`,
  `files_digest`, `files_total` differ); identical metadata excluded unless
  direct. Direct intent target paths are always candidates (including
  internal/default-only). Sort direct first then path segments; first 256
  listed; `candidates_total` exact; if more, `unclassified =
  candidates_total - 256` and result `unprovable(brings_value_budget_exceeded)`
  with no extra query. Fetch at most one `OptionValues` per side: A for
  removed/definition_changed/direct, B for added/definition_changed/direct.
  `classify_brings(candidates, a_values, b_values, source_a, source_b)`:
  added/removed stay listed; definition_changed equal raw values counted
  `definition_only` not listed; equal after source-path substitution counted
  `source_coupled` (fetched only); otherwise modified; direct equal values
  listed modified only if metadata changed else definition_only; unavailable/
  aborted values kept in modified with that `ValueRepr` and result
  `unprovable(option_values_incomplete)`. Attribution first-match
  (`direct`,`intent`,`repo`,`external`,`unknown`) from index files on B, or A
  for removals. Per-system result: proven requires both index complete, no
  failed/truncated/unclassified, every listed value fetched; else unprovable
  with first applicable `definition_index_incomplete`,
  `definition_index_bound_exceeded`, `brings_value_budget_exceeded`,
  `option_values_incomplete`, `option_values_bound_exceeded`; or
  not_evaluated(`definition_index_unavailable | timeout`). `OptionDiff` gains
  `candidates_total`, `unclassified`, `coverage = "explicit_definition_changes"`;
  `options_total` keeps exact classified added+removed+modified count.
- **F24 Preference after change.** F10 needs no index: reference search
  stays per-path `Option` queries ≤16 systems needing winning files;
  `RepoOptionIndex` unchanged metadata-only one eval. `value_on_reference` /
  `value_on_target` come from one `OptionValues` call per system (≤4
  reference candidates, ≤4 target P base view; two calls total). Unavailable/
  aborted candidate values dropped with `alternative_value_unavailable`;
  non-serializable keeps `alternative_value_unrepresentable`.
- **F25 Comparison after change.** Per candidate R (≤2): admissibility +
  secret scan; `DefinitionIndex{counterfactual:[set R=v]}` on P base view;
  `index_candidates(P_index, alt_index, direct={T,R})`; one
  `OptionValues{counterfactual}` for selected paths (P side reuses fetched
  A-values; missing fetched in same single batch); `classify_brings` →
  OptionDiff; `comparison_sets`/`alternative_verified` same semantics
  (`verified` = T in alternative listed entries with B-value equal to
  proposal T value after source substitution; T forced direct so always
  fetched; T unavailable → `verified:false` + `unprovable(
  option_values_incomplete)`); method label `rendered_extension`; rename
  `snapshot_eval_lambda` → `view_eval_lambda`; cost 1 index + 1 value eval
  per candidate, no write/lock.
- **F26 Budget and measurement gate (replaces §22.2 gate).** Warm per
  system/side; child RSS via `libc::getrusage(RUSAGE_CHILDREN).ru_maxrss`.
  Accept: DefinitionIndex fixture ≤15 s, ≤1.5 GB, output ≤8 MiB, no failed
  namespaces (hard stop >60 s or >2 GB); nixfiles scratch non-IFD R9 host
  ≤30 s/≤2 GB (hard stop >60 s or non-IFD failure); OptionValues 256 paths
  fixture no bisection ≤10 s (hard stop >30 s). Required functional check:
  fixture index completes with `failed: []`. nixfiles IFD hosts recorded as
  `not_evaluated(definition_index_unavailable)` with error class, not a
  failure. Measurement numbers recorded in §22.3 (accepted, continued).
- **F27 Honest coverage limits.** Keep `brings_definition_bearing_only`,
  `option_diff_not_requested`, `alternative_out_of_scope_not_evaluated`; add
  `brings_value_only_changes_not_listed` and
  `brings_source_coupling_fetched_only`.
- **F28 Contract surface.** Queries `DefinitionIndex` + `OptionValues` added;
  `OptionSnapshot` removed; `RepoOptionIndex` unchanged. Reasons: remove
  `option_snapshot_incomplete`/`option_snapshot_bound_exceeded`/
  `option_snapshot_unavailable`; add `definition_index_incomplete`,
  `definition_index_bound_exceeded`, `definition_index_unavailable`,
  `brings_value_budget_exceeded`, `option_values_incomplete`,
  `option_values_bound_exceeded`, `alternative_value_unavailable`; keep
  `no_intent_change`, `alternative_not_admissible`,
  `alternative_value_unrepresentable`. No new `config.*` error codes; F5
  exit-2 input errors stay. Output DTOs: `OptionDiff` gains
  `candidates_total`, `unclassified`, `coverage`; otherwise F12 unchanged.
- **F29 Proof plan.** Domain `index_candidates` truth table/cut/counts and
  `classify_brings` rules; property proven implies no unclassified/aborted
  listed value; infrastructure metadata-only golden string check and fixture
  with abort leaf; bisection/cap/output-bound tests; digest equality across
  roots; existing declaration/intent_set_delta/guard tests retained.
- **F30 Commit plan from `d379637`.** 2b fallback implementation and
  measurement; 3 index-based diff; 4 check/explain; 5 propose/preference;
  6 compare alternatives; 7 ignored real-Nix e2e; 8 docs and Nix checks.

## 23. CFG-5 implementation contract — Policy v2, commit approvals and audit

### 23.0 CFG-5a trigger record

CFG-5a is the first bounded CFG-5 slice (Policy v2 for config write
operations, `config_commit` approvals bound to `ProposalDigest`, and one
signed config-commit audit entry). Trigger: **maintainer direction 2027-01-01
(autonomous roadmap execution; own operations: existing nixfiles fleet)** —
recorded as maintainer direction, not as a verified need; nixfiles use of
Policy v2/approvals is unverified. Honest caveat: ADR-051 refuses
self-approval, so a single-maintainer fleet can only use `require_approval`
with a second local identity, weakening the own-operations claim more than
CFG-4 did. CFG-5b (apply-side Policy v2 and structured audit fields),
CFG-5c (forms/descriptor metadata and read-only catalog op/MCP), CFG-5d
(`secret` value kind) and CFG-5e (service tenant integration) stay deferred;
no new ADR is created for this slice.

### 23.1 CFG-5a resolutions G1–G9 and A1–A6

**Slicing.** CFG-5a only: Policy v2 for config write operations, commit
approvals bound to `ProposalDigest`, and one signed config-commit audit entry.
Deferred: CFG-5b (apply-side Policy v2, plan/gate digest binding, ADR-091
bound to gate digest, structured audit entry v6, agents never approve any
capability globally); CFG-5c (forms/descriptor metadata and read-only catalog
operation/MCP); CFG-5d (`secret` value kind); CFG-5e (service tenant
integration, service repo). No new ADR. ADR-051's header flips to an accepted
amendment (CFG-5a, 2027-01-02, maintainer direction) linking this section;
ADR-095 gets a status paragraph; ADR-060 (approvals v3) and ADR-061 (audit v5)
stay unchanged because their formats stay unchanged.

**Policy v2 (G1–G9).**

- **G1 Document.** `PolicyDocument.version` accepts 1 and 2; rules gain
  optional `surfaces` (open ids/globs, each 1..=64 bytes) and `option_paths`
  (patterns, G3), both `serde(default, skip_serializing_if = "Vec::is_empty")`.
  Version 1 rules with either field fail validation ("requires policy version
  2"); older binaries reject version 2, so downgrade fails closed.
- **G2 Fail-closed validation.** Present-but-empty `surfaces`/`option_paths`
  lists are rejected; at most 64 patterns per rule; an option-path pattern has
  1..=32 segments and at most 256 bytes; a rule with `surfaces`/`option_paths`
  is rejected unless at least one capability glob matches a subject-bearing
  capability (`CONFIG_SUBJECT_CAPABILITIES = [config_propose, config_commit,
  config_handover, config_freeze]`).
- **G3 Pattern syntax.** New pure `OptionPathPattern::parse` in domain
  (`policy_paths.rs`, not a CLI parser): dotted string with the quoting of
  `OptionPath::display_dotted` (`config_layer.rs`), so `nod config explain`
  output pastes in. JSON-quoted segments are literal; unquoted segments allow
  `*` matched with the existing policy glob semantics (only `*` is a
  wildcard; `?` is rejected unquoted and literal when quoted); `**` is
  rejected; empty/whitespace segments, malformed quoting and over-bounds fail.
  `within` is segment-wise prefix of the path; `overlaps` means either is a
  prefix of the other. A parity test covers non-glob paths.
- **G4 Subject.** `ConfigPolicySubject { surface: String, systems:
  Vec<PolicyHost>, paths: BTreeSet<OptionPath> }`; `PolicyRequest.config:
  Option<ConfigPolicySubject>` (`serde(default, skip_serializing_if)`).
  Paths/systems come from compiled intent documents and resolved
  `scope.systems` — never from typed words. Systems carry inventory tags/roles
  via `PolicyHost::from_host`. Bounds are 1,024 paths and 256 systems; larger
  subjects refuse `config.policy_subject_too_large` and never truncate.
- **G5 Matching.** Version 1 documents ignore `config` entirely and keep
  byte-identical decisions (config operations evaluate v1 rules with an empty
  host list as before). Version 2 without a subject behaves exactly like v1;
  a rule with `option_paths`/`surfaces` is a restricted dimension and never
  matches an absent subject. Version 2 with a subject: `surfaces` matches when
  the subject surface glob-matches any entry; `scope` uses `subject.systems`
  instead of `request.hosts`; `max_hosts` counts `subject.systems`.
  Path/system matching is effect-dependent: `allow` matches only when every
  subject path lies `within` some pattern (an empty path set does not satisfy
  a path-restricted allow) and every system matches scope (v1 rule);
  `deny`/`require_approval` matches when any subject path `overlaps` a
  pattern or any system matches a restricted scope. First-match order,
  windows, default effect, system/local/platform conjunction and the explicit
  peer-grant rule are unchanged. Rationale: uniform "every" lets a
  `require_approval` on `boot` be bypassed by adding a harmless path.
- **G6 Privileged/destructive categories.** Expressed only as policy
  `option_paths` (an example pack may live in docs); descriptor
  `privileged`/`destructive` flags are never emitted by evaluation and are
  untrusted, so they can never relax policy. Descriptor-driven categories
  defer to CFG-6.
- **G7 Signature stability.** `SignedPolicyLayer::signing_bytes` and
  `policy_digest` serialize the whole `PolicyDocument`; new fields skip
  serializing when empty. Golden tests assert v1 signing bytes and
  `policy_digest` are unchanged.
- **G8 Subjects and timing.** `config_propose`: change paths plus resolved
  systems, authorized after input validation and selector resolution
  (existing `discover_hosts` read) and before lock/write/proof evaluation;
  explicit-system proposals authorize before any evaluation. `config_handover`:
  named intents' paths/systems before patch apply. `config_freeze`: all
  intents' paths/systems before write. `config_commit`: derived from touched
  intents (A2), after existing head/tree/clean checks and before commit.
  `config_check`/`explain`/`export`/`gate`/`init` carry no subject
  (capability-only as today; path rules do not apply — stated limit). V1-style
  authorization stays step 1 for every op; v1 behavior is unchanged.
- **G9 Refusals.** Existing codes (`ApiError` kind `refused`, exit 3):
  `policy.denied` (a matched rule's reason includes its rule id),
  `policy.window_closed`, `policy.max_hosts`, `policy.approval_required`,
  `policy.approval_invalid {reason}`, `plan.required`, `plan.mismatch`; new
  config codes `config.policy_subject_too_large`,
  `config.policy_subject_unavailable` (intents unreadable → fail closed) and
  `config.evidence_mismatch`, with no new `ApiError` detail fields. Existing
  `authorize_config` silently ignores `require_plan` for non-commit config
  operations; that is kept and documented.

**Approvals and audit (A1–A6).**

- **A1 Binding.** The `config_commit` catalog entry uses
  `ApprovalTargetPolicy::plan_required()`. Its "plan hash" is the bare 64-hex
  `ProposalDigest` (validated as 64 lowercase hex), stored unchanged in
  `Approval.plan_hash`/`ApprovalRequest.plan_hash`. `validate_approval` does
  exact-string matching plus capability/approver/self checks. Approval store
  v3, daemon protocol, TTL (1 s–7 d, default 15 min), pending limits,
  single-use, expiry, not-approver and self-approval checks are unchanged.
- **A2 Commit flow.** In order: (1) look up the evidence record; (2) existing
  head/branch/`index_tree == proven_tree`/`tracked_clean_except` checks;
  (3) derive the subject from touched ids in `record.touched_paths` (before
  documents at `head_commit`, after documents from the working tree equal to
  the index, union of paths and `scope.systems`, inventory tags/roles via
  `discover_hosts`); (4) recompute `intent_set_digest` of the after set and
  compare `record.intent_set_digest` → mismatch is `config.evidence_mismatch`;
  (5) evaluate Policy v2 on the subject; (6) anchor coverage (existing);
  (7) `enforce_destructive` with `computed = record.proposal_digest`,
  `provided = input.proposal_digest`, `plan_supported = true` — a
  `require_plan` with omitted digest refuses `plan.required` with no
  latest-evidence digest fallback — consuming an approval immediately before
  commit; (8) commit.
- **A3 Reprove.** `execute_reprove` computes a fresh digest; a supplied
  digest and the approval must match that computed digest.
  `config_handover --commit` under `require_approval` refuses
  `policy.approval_required` with a hint to run `nod config commit
  --approval`; `ConfigHandoverInput` has no `approval_id`.
- **A4 Who approves.** Only CLI-only `nod approve` (not catalog/MCP) and the
  daemon pending-request flow create approvals. An approver actor whose
  `agent` is set is refused for `config_*` capabilities with reason
  `agent_not_allowed`. Platform-signed `ApprovalAssertion` continues through
  existing `enforce_destructive`; ADR-091 customer-held release authority is
  untouched in CFG-5a.
- **A5 Behavior.** Under a v1 `require_approval` rule, `config_commit`
  changes from always refused to satisfiable with a matching approval
  (ADR-095 §6.3; applies behind `[config_layer]`); a missing approval returns
  the same `policy.approval_required` code as before.
- **A6 Audit.** Recorded only when a version-2 document is loaded (behavior
  unchanged when v2 is unused): one entry after commit through the existing
  `AuditStorePort` with `operation` = `config` token, `outcome` = `committed`
  or `failed` when an approval was consumed but the commit failed,
  `capability` = `config_commit` plus `approval_id` when consumed, `revision`
  = commit id (success), and `detail` = bounded ≤4 KiB redacted canonical
  JSON `{proposal_digest, intent_set_digest, lock_digest, loader_digest,
  environment_digest, surface, systems[≤64], paths[≤64], truncated}`. The
  signed audit format (`CanonicalAuditEntry`, version check) stays v5. If the
  audit write fails the commit is not rolled back and the receipt carries the
  additive warning `config.audit_unavailable`. Structured audit fields,
  rotation and retention defer to CFG-5b.

**Contract by layer.** Domain: `governance.rs` and `policy_paths.rs` (no port
changes). Application: `authorize_config_subject(ctx, capability, subject)`
next to `OperationsContext::authorize`; subject builders in
`use_cases/config_support.rs`; A2 commit flow; catalog approval metadata;
`ConfigCommitInput.approval_id` and `CommitReceipt.warnings` (additive); the
agent-approver guard in `approval.rs`/`approval_store.rs`. Infrastructure:
no adapter change required (policy TOML loader inherits domain parsing).
CLI: `nod config commit --approval <id>` and `nod approve
--proposal-digest <hex>` as a `conflicts_with = "plan_hash"` alias writing the
same field. Catalog counts stay 69/67/35 default and 78/69/70/67/38 enabled;
MCP is unchanged and `config_commit` remains unexposed. No `.nod.toml`,
NixOS module, NodeConfig or state-layout change. Schema snapshots updated for
`ConfigCommitInput`, `CommitReceipt` warnings, protocol `PolicyDocument`
(policy update) and `config_handover.output`.

**Implementation and proof status.** Implemented off by default on `develop`
(2027-01-02); proof and residual detail is recorded in
[`docs/verification-matrix.md`](../../verification-matrix.md) and
[`docs/architecture/implementation-roadmap.md`](../../architecture/implementation-roadmap.md).

### 23.2 CFG-5b-1 trigger record and apply contract (F1–F6)

CFG-5b-1 is the first bounded CFG-5b slice: apply-side Policy v2 for
`deploy_apply`, one deploy approval bound to `GitOpsPlan.plan_hash`, the
global agent-approver ban for all capabilities, one signed apply audit entry in
the existing v5 format and three CFG-5a gap fixes. Trigger: **maintainer
direction 2027-01-01 (autonomous roadmap execution; own operations: existing
nixfiles fleet)** — recorded as maintainer direction, not as a verified need;
nixfiles use of Policy v2/approvals/apply gate unverified. The maintainer
continued autonomous execution on 2027-01-02. The ADR-051 self-approval caveat
still applies (a single-maintainer fleet can only use `require_approval` with
a second local identity). Deferred: CFG-5b-2 (structured audit entry v6 and
the ADR-061 amendment; the ADR-091 gate-digest wire field), CFG-5c (forms and
descriptor metadata), CFG-5d (`secret` value kind) and CFG-5e (service tenant
integration). ADR-060 (approvals v3) and ADR-061 (audit v5) stay unchanged;
no new ADR is created for this slice. No catalog operation, machine DTO, CLI
flag, MCP tool, NixOS module, `.nod.toml`, NodeConfig, stored state or schema
snapshot changes.

**F1 Apply-side Policy v2 subject (`deploy_apply`).**

- `CONFIG_SUBJECT_CAPABILITIES` adds `deploy_apply`, so a version-2 rule with
  `surfaces`/`option_paths` may be validated for and matched against
  `deploy_apply`. Step 1 authorization stays
  `ctx.authorize(deploy_apply, policy_hosts)` unchanged.
- Step 2 runs only when a version-2 document is loaded and the plan carries
  `GitOpsPlan.config_gate`: after the existing gate existence/resume checks
  and before `preflight_audit`. It loads the gate record by `gate_digest`
  (`EvidenceStorePort::get_gate`), requires `GateRecord::verify_digest()`, and
  reads the base intent set at `record.base_commit` and the revision intent set
  at `record.revision_commit` (same source/intent read pattern as
  `use_cases/gate_config.rs`). The revision intent-set digest must equal
  `record.intent_set_digest` and the `intent_set_delta` ids must equal
  `record.changed_ids`; either mismatch refuses `config.evidence_mismatch`.
- The subject surface is the selected surface id; systems are the plan target
  hosts with inventory tags/roles (`PolicyHost::from_host`); paths are the
  changed-intent paths. When the gate record or a verified base is unavailable,
  all revision intent paths are used with `subject_basis = "revision_full"`;
  otherwise the changed paths are used with `"delta"`.
- The subject is evaluated through the config-subject authorization API and
  its permit is merged with step 1: approval OR (`requires_approval`),
  `plan_required` OR, `max_hosts` min, `canary_hold_secs` max and
  `require_canary_healthy` OR. A denial uses the existing policy/plan codes.
- A restricted rule matching `deploy_apply` (including
  `capabilities = ["*"]` or combined globs, and matching actor) with no
  subject available refuses `config.policy_subject_unavailable`. `sync_apply`
  never derives a subject (the sync reconciler keeps its gate-required
  `config.apply_gate_path_unsupported` refusal), so a restricted rule matching
  `sync_apply` fails closed with `config.policy_subject_unavailable`.
- Rollback paths (`rollback_apply`, `sync_rollback`, ADR-089 rollback and
  ADR-091 local rollback) are exempt. CLI and daemon use the same operation.

**F2 One deploy approval bound to `GitOpsPlan.plan_hash`.** No new approval
field, store format, TTL or protocol is added. The existing plan hash covers
`config_gate { gate_digest, base_revision, revision, base_unverified }` through
canonical `GitOpsPlan` serialization (each field change changes the hash), so
one `deploy_apply` approval remains bound to the reviewed plan. A
`require_approval` result from either step is enforced by `enforce_destructive`
with the computed plan hash; single-use consumption and platform-signed
`ApprovalAssertion` plan matching are unchanged. The earlier "the plan records
its proposal digest" wording is dropped: the plan binds the gate digest through
`plan_hash`, and ADR-091's gate-digest binding is documented as the convention
`{name: "config_gate", status: "passed", detail: <gate_digest>}` (plus the
plan binding); the ADR-091 wire field is deferred to CFG-5b-2.

**F3 Global agent-approver ban.** Any actor whose `agent` is set is refused
as approver for every capability with reason `agent_not_allowed` in
`ApprovalService::create` (direct approval and approving a pending request),
`validate_approval` and `validate_request_approval`; stored approvals created
by an agent before this change are refused when used. A signed
`ApprovalAssertion` whose `approver.kind` is `PrincipalKind::LocalAgent` is
refused with `policy.approval_invalid` reason `agent_not_allowed`. Agents may
still request and consume approvals. The OS-user limitation is documented:
processes sharing the same uid/user identity are the same approver identity,
and cross-user approval relies on the daemon-mediated authenticated peer
identity.

**F4 Apply audit entry.** Under a loaded version-2 document and a governed
apply (the F1 subject step, non-dry-run), one extra audit entry is written
through the existing `AuditStorePort` in the existing signed v5 format:
`operation = "config"`, `outcome = "applied"` when every executed host
completed (or resumed with no failure) and `"failed"` otherwise, host `local`,
`capability = "deploy_apply"`, `revision` = the gate revision commit,
`approval_id` when supplied or consumed, and `run_id` = the deploy run id (the
correlation field existing deploy entries use). `detail` is bounded ≤4 KiB
redacted canonical JSON with keys `{gate_digest, plan_hash, base_revision,
revision, intent_set_digest, changed_ids[≤64], surface, systems[≤64],
paths[≤64], subject_basis, truncated}`. `preflight_audit` runs before the
mutation and the entry is appended with `record_strict` like the deploy
entries; an append failure merges into the completion error without rolling
back a completed deployment. Version-1 documents and applies without the F1
subject write no extra entry.

**F5 CFG-5a gap fixes.** (1) `policy_subject_with_inventory` fails closed with
`config.policy_subject_unavailable` under version 2 when any subject system is
missing from the inventory; it never invents empty tags/roles. Version-1
behavior is unchanged and every subject builder is checked. (2) The saved
rollout revision is treated as a verified base only when the saved phase is
`Completed` and the revision is non-empty; `Failed`, `Aborted` and incomplete
phases leave `config_gate.base_unverified = true` even when a revision string
is present. (3) `PolicySet::config_subject_required(actor, capability)` reports
whether any version-2 rule with `surfaces`/`option_paths` has matching actor
and capability globs; apply-side checks use it so restricted rules cannot be
bypassed, including `capabilities = ["*"]` and combined globs.

**F6 Refusals and stability.** Only existing refusal codes are used
(`policy.*`, `plan.*`, `config.policy_subject_unavailable`,
`config.policy_subject_too_large`, `config.evidence_mismatch`, etc.) with exit
code 3 for refused operations and no new `ApiError` detail fields. Policy v1
decisions, signing bytes and `policy_digest`, gate-off plan bytes/hashes and
the v5 audit format stay byte-identical when v2/apply gate are unused.

**Implementation and proof status (CFG-5b-1).** Implemented off by default on
`develop` (2027-01-02) with the trigger recorded above; proof and residual
detail is recorded in
[`docs/verification-matrix.md`](../../verification-matrix.md) and
[`docs/architecture/implementation-roadmap.md`](../../architecture/implementation-roadmap.md).
CFG-5b-2, CFG-5c, CFG-5d and CFG-5e remain deferred; ADR-060 (approvals v3),
ADR-061 (audit v5), catalog counts/MCP, `.nod.toml`, NixOS module, NodeConfig,
state layout and schema snapshots are unchanged.
